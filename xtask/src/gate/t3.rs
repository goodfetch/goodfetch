//! Event-driven `T3` full-workspace safety net merge-debt tracking and
//! Level 1 + Level 2 resumable deterministic phase orchestration (ADR 0135,
//! spec `#4188` / `#4213`, `D1`; spec `#4371` / `#4377`, MR6).
//!
//! Tracks merges landed since the last green `T3` run in persistent local gate
//! state (`<records>/t3-state.json` on the 500 GB volume beside
//! `goodfetch-gate-runs/`), and plans/records deterministic `just t3-run`
//! phases (`nextest-t3`, `ts-python`, `journeys`, `visual`, `lint-docs`,
//! `docker-sinks`, `conformance`, `heavy-stress`) through the shared Level 1
//! `SubblockStore` (`subblocks.tsv`) and Level 2 `JournalStore`
//! (`journals/`, `resume-audit.tsv`), restoring `target/t3-junit/<phase>/` for
//! `junit-scan` and `triage-from-junit`.
//!
//! Size: single cohesive concern — `xtask gate t3` merge-debt state and
//! deterministic `T3` phase L1/L2 planning and recording.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous and reads host env/fs directly; blocking-fs and env bans target async/product crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result, ensure};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::evidence;
use super::journal::{
    AttemptOutcomeSource, AttemptSideFragments, JournalKey, JournalLoad, JournalRunner,
    JournalStore, MergeEvidenceInput, RecordAttemptInput, TestOutcome, format_nextest_exact_clause,
};
use super::plan::Layer;
use super::runs::Key;
use super::store_fs::{collect_regular_files_checked, current_unix_secs, ensure_real_dir};
use super::subblock_cache::{
    LookupOutcome, MaterializeTarget, RecordInput, SideFragments, SubblockCachePolicy,
    SubblockStore, clamp_reused_at,
};
use super::subblock_exec;
use super::subblock_key::{
    GitTreeIndex, PrecomputedKeyData, StressTier, SubblockKeyContext, SubblockKind, SubblockSpec,
    SubblockSuite, compute_subblock_key_detailed, crate_split_binaries,
};
use super::t3_common::{
    T3Mode, ensure_clean_worktree_at_commit, no_resume_enabled, resolve_clean_head_and_tree,
    resolve_host_fingerprint,
};
use crate::affected::{self, WorkspaceMembers};
use crate::environment::Environment;
use crate::junit::{self, Ending, manifest as junit_manifest};
use crate::runners::Runner;
use crate::{git, output};

/// Default merge-debt threshold (`K = 10` merges since the last green `T3`,
/// ADR 0135 / `D1`).
pub(crate) const DEFAULT_MERGE_THRESHOLD: u64 = 10;

/// State filename stored under the shared gate records folder.
pub(crate) const STATE_FILE_NAME: &str = "t3-state.json";

/// Fuzzing tier recorded on a green `T3` fuzzing pass (`quick` or `deep`).
///
/// Per ADR 0067, `deep` is required before `x.y.0` release promotions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum FuzzTier {
    Quick,
    Deep,
}

impl FuzzTier {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Quick => "quick",
            Self::Deep => "deep",
        }
    }
}

/// Fuzzing mode passed to `just t3-run --fuzz`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum FuzzMode {
    Off,
    Replay,
    Quick,
    Deep,
}

impl FuzzMode {
    /// Returns the recorded [`FuzzTier`] when this mode counts as a green fuzz
    /// run (`quick` or `deep`). `off` and `replay` never reset fuzz debt.
    pub(crate) const fn green_tier(self) -> Option<FuzzTier> {
        match self {
            Self::Off | Self::Replay => None,
            Self::Quick => Some(FuzzTier::Quick),
            Self::Deep => Some(FuzzTier::Deep),
        }
    }
}

/// Persistent `T3` merge-debt state stored beside `goodfetch-gate-runs/`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct T3State {
    /// Commit SHA of the latest green `T3` run, if any.
    #[serde(default)]
    pub(crate) last_green_commit: Option<String>,
    /// UTC timestamp of the latest green `T3` run, if any.
    #[serde(default)]
    pub(crate) last_green_at: Option<String>,
    /// Number of merges landed since `last_green_commit` (reset to 0 on green `T3`).
    #[serde(default)]
    pub(crate) merges_since_last_green: u64,
    /// Execution mode of the latest green `T3` run (`quiet-window` or `disjoint-cores`).
    #[serde(default)]
    pub(crate) last_mode: Option<String>,
    /// Commit SHA of the latest green `T3` fuzzing pass (`quick` or `deep`), if any.
    #[serde(default)]
    pub(crate) last_green_fuzz_commit: Option<String>,
    /// UTC timestamp of the latest green `T3` fuzzing pass (`quick` or `deep`), if any.
    #[serde(default)]
    pub(crate) last_green_fuzz_at: Option<String>,
    /// Tier of the latest green `T3` fuzzing pass (`"quick"` or `"deep"`), if any.
    #[serde(default)]
    pub(crate) last_green_fuzz_tier: Option<FuzzTier>,
    /// Number of merges landed since `last_green_fuzz_commit` (reset to 0 only
    /// when `fuzz-32` passes in `quick` or `deep` mode).
    #[serde(default)]
    pub(crate) merges_since_last_green_fuzz: u64,
}

/// Evaluated merge-debt report printed on every `just merge`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DebtReport {
    pub(crate) merges: u64,
    pub(crate) threshold: u64,
    pub(crate) alert: bool,
    pub(crate) last_green_commit: Option<String>,
    pub(crate) fuzz_merges: u64,
    pub(crate) last_green_fuzz_commit: Option<String>,
    pub(crate) last_green_fuzz_tier: Option<FuzzTier>,
}

impl DebtReport {
    /// Human-readable status line matching `#4213`'s contract plus honest fuzz
    /// debt tracking:
    /// `N/10 merges since last green T3 (fuzz: M merges since last green fuzz, tier=...)`,
    /// with an `ALERT:` suffix once `N >= 10`.
    pub(crate) fn summary_line(&self) -> String {
        let fuzz_tier = self.last_green_fuzz_tier.map_or("none", FuzzTier::as_str);
        if self.alert {
            format!(
                "{}/{} merges since last green T3 (fuzz: {} merges since last green fuzz, tier={}) — ALERT: T3 safety net due (run `just t3-run`)",
                self.merges, self.threshold, self.fuzz_merges, fuzz_tier
            )
        } else {
            format!(
                "{}/{} merges since last green T3 (fuzz: {} merges since last green fuzz, tier={})",
                self.merges, self.threshold, self.fuzz_merges, fuzz_tier
            )
        }
    }

    pub(crate) fn render_kv(&self) -> String {
        format!(
            "merges={}\nthreshold={}\nalert={}\nlast_green_commit={}\nfuzz_merges={}\nlast_green_fuzz_commit={}\nlast_green_fuzz_tier={}\nsummary={}",
            self.merges,
            self.threshold,
            self.alert,
            self.last_green_commit.as_deref().unwrap_or(""),
            self.fuzz_merges,
            self.last_green_fuzz_commit.as_deref().unwrap_or(""),
            self.last_green_fuzz_tier.map_or("", FuzzTier::as_str),
            self.summary_line(),
        )
    }
}

/// Canonical gate step label for Level 1/2 `T3` sub-blocks.
pub(crate) const T3_STEP_NAME: &str = "t3-run";

/// Deterministic functional `T3` phase eligible for Level 1 cross-commit
/// sub-block caching and Level 2 per-test journal resumption (`#4371` / `#4377`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum)]
pub(crate) enum DeterministicPhase {
    NextestT3,
    TsPython,
    Journeys,
    Visual,
    LintDocs,
    DockerSinks,
    Conformance,
    HeavyStress,
}

impl DeterministicPhase {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::NextestT3 => "nextest-t3",
            Self::TsPython => "ts-python",
            Self::Journeys => "journeys",
            Self::Visual => "visual",
            Self::LintDocs => "lint-docs",
            Self::DockerSinks => "docker-sinks",
            Self::Conformance => "conformance",
            Self::HeavyStress => "heavy-stress",
        }
    }

    const fn is_crate_nextest(self) -> bool {
        matches!(self, Self::NextestT3 | Self::DockerSinks)
    }

    /// Whether this phase computes any Rust sub-block key requiring Cargo
    /// dep-info (`evidence::rust_inputs`). Non-Rust phases (`TsPython`,
    /// `Visual`, `LintDocs`) hash git blobs only and skip dep-info scanning.
    const fn needs_rust_inputs(self) -> bool {
        matches!(
            self,
            Self::NextestT3
                | Self::DockerSinks
                | Self::Journeys
                | Self::Conformance
                | Self::HeavyStress
        )
    }
}

/// CLI arguments for `xtask gate t3 phase-plan`.
#[derive(clap::Args)]
pub(crate) struct PhasePlanArguments {
    /// Shared gate records directory holding `subblocks.tsv` and `journals/`.
    #[arg(long)]
    records: PathBuf,
    /// Host gate key; defaults to the host's key outside every worktree.
    #[arg(long)]
    key: Option<PathBuf>,
    /// Commit SHA (`HEAD`); defaults to live `git rev-parse --verify HEAD`.
    #[arg(long)]
    head: Option<String>,
    /// Deterministic `T3` phase to plan.
    #[arg(long, value_enum)]
    phase: DeterministicPhase,
    /// Explicit full 64-hex host fingerprint (computed from host when omitted).
    #[arg(long)]
    host: Option<String>,
    /// Step environment variables (`NAME=value` lines) used when `--host` is omitted.
    #[arg(long, default_value = "")]
    environment: String,
    /// Cargo target directory for dep-info reads (`target` by default).
    #[arg(long)]
    target_dir: Option<PathBuf>,
    /// Optional `GOODFETCH_ORDER_SEED` (defaults to env or tree-derived when set).
    #[arg(long)]
    order_seed: Option<String>,
    /// Base commit SHA for `heavy-stress` (`GOODFETCH_STRESS_TIER=t3`).
    #[arg(long)]
    stress_base: Option<String>,
    /// Optional Unix timestamp in seconds (defaults to current wall clock).
    #[arg(long)]
    now: Option<u64>,
    /// Bypass Level 1 cache and Level 2 journal (`--no-resume` / `GOODFETCH_GATE_NO_RESUME=1`).
    #[arg(long)]
    no_resume: bool,
    /// Destination directory (`target/t3-junit/<phase>/`) into which reused or
    /// journal-merged JUnit XMLs are restored.
    #[arg(long)]
    restore_junit: Option<PathBuf>,
}

/// CLI arguments for `xtask gate t3 phase-record`.
#[derive(clap::Args)]
pub(crate) struct PhaseRecordArguments {
    /// Shared gate records directory holding `subblocks.tsv` and `journals/`.
    #[arg(long)]
    records: PathBuf,
    /// Host gate key; defaults to the host's key outside every worktree.
    #[arg(long)]
    key: Option<PathBuf>,
    /// Commit SHA (`HEAD`); defaults to live `git rev-parse --verify HEAD`.
    #[arg(long)]
    head: Option<String>,
    /// Deterministic `T3` phase that executed.
    #[arg(long, value_enum)]
    phase: DeterministicPhase,
    /// Exit status of the executed phase command.
    #[arg(long)]
    exit_status: i32,
    /// Set when the phase terminated due to `SIGTERM`/`SIGINT`.
    #[arg(long)]
    interrupted: bool,
    /// Explicit full 64-hex host fingerprint (computed from host when omitted).
    #[arg(long)]
    host: Option<String>,
    /// Step environment variables (`NAME=value` lines) used when `--host` is omitted.
    #[arg(long, default_value = "")]
    environment: String,
    /// Cargo target directory for dep-info reads (`target` by default).
    #[arg(long)]
    target_dir: Option<PathBuf>,
    /// Optional `GOODFETCH_ORDER_SEED`.
    #[arg(long)]
    order_seed: Option<String>,
    /// Base commit SHA for `heavy-stress`.
    #[arg(long)]
    stress_base: Option<String>,
    /// Space-separated list of crates executed in a partial `nextest-t3` /
    /// `docker-sinks` run (when omitted, covers all workspace crates).
    #[arg(long)]
    crates: Option<String>,
    /// Space-separated list of crate or `<crate>::<binary>` targets executed in
    /// a partial `nextest-t3` / `docker-sinks` run (takes precedence over
    /// `--crates` when non-empty).
    #[arg(long)]
    targets: Option<String>,
    /// Optional Unix timestamp in seconds (defaults to current wall clock).
    #[arg(long)]
    now: Option<u64>,
    /// Bypass L1/L2 recording (`--no-resume` / `GOODFETCH_GATE_NO_RESUME=1`).
    #[arg(long)]
    no_resume: bool,
    /// Phase JUnit directory (`target/t3-junit/<phase>/`) holding fresh runner
    /// JUnit XML files.
    #[arg(long)]
    junit_dir: Option<PathBuf>,
}

/// Parses a `<phase>=<exit_status>` CLI argument for `write-junit-manifest` (`X-07`).
fn parse_phase_exit_arg(raw: &str) -> std::result::Result<(String, i32), String> {
    let Some((phase, code)) = raw.split_once('=') else {
        return Err(format!(
            "expected `<phase>=<exit_status>` for --phase-exit, got `{raw}`"
        ));
    };
    let phase = phase.trim();
    if phase.is_empty() {
        return Err(format!("empty phase name in --phase-exit `{raw}`"));
    }
    let exit_status = code
        .trim()
        .parse::<i32>()
        .map_err(|err| format!("invalid exit status in --phase-exit `{raw}`: {err}"))?;
    Ok((phase.to_owned(), exit_status))
}

/// `xtask gate t3` subcommands.
#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Prints current merge debt since the last green `T3` run.
    Debt {
        /// Shared gate records directory (holds `t3-state.json`).
        #[arg(long)]
        records: PathBuf,
        /// Optional git ref (e.g. `origin/main`) used to count first-parent
        /// merges when `last_green_commit` is an ancestor.
        #[arg(long = "ref")]
        git_ref: Option<String>,
        /// Alert threshold (`K`, default 10).
        #[arg(long, default_value_t = DEFAULT_MERGE_THRESHOLD)]
        threshold: u64,
        /// Print machine-readable `key=value` lines instead of the summary line.
        #[arg(long)]
        kv: bool,
    },
    /// Increments the merge-debt counter after a merge lands and prints the
    /// updated `N/10 merges since last green T3` line.
    RecordMerge {
        /// Shared gate records directory (holds `t3-state.json`).
        #[arg(long)]
        records: PathBuf,
        /// Alert threshold (`K`, default 10).
        #[arg(long, default_value_t = DEFAULT_MERGE_THRESHOLD)]
        threshold: u64,
    },
    /// Records a green `T3` run at `--commit` and resets merge debt to `0/10`.
    /// Resets fuzz debt only when `--fuzz-mode` is `quick` or `deep`.
    RecordGreen {
        /// Shared gate records directory (holds `t3-state.json`).
        #[arg(long)]
        records: PathBuf,
        /// Full commit SHA that passed `T3`.
        #[arg(long)]
        commit: String,
        /// Mode under which `T3` ran (`quiet-window` or `disjoint-cores`).
        #[arg(long, value_enum, default_value = "quiet-window")]
        mode: T3Mode,
        /// Fuzzing mode that ran during this `T3` run (`off`, `replay`,
        /// `quick`, or `deep`). Only `quick` and `deep` reset fuzz debt.
        #[arg(long, value_enum)]
        fuzz_mode: Option<FuzzMode>,
        /// UTC timestamp of completion (defaults to current UTC second).
        #[arg(long)]
        now: Option<String>,
        /// Alert threshold (`K`, default 10).
        #[arg(long, default_value_t = DEFAULT_MERGE_THRESHOLD)]
        threshold: u64,
    },
    /// Records a green `T3` fuzzing pass (`last_green_fuzz_*` and
    /// `merges_since_last_green_fuzz = 0`) at `--commit` without modifying
    /// overall `T3` `last_green_commit` or `merges_since_last_green` (`#4493`).
    RecordFuzzGreen {
        /// Shared gate records directory (holds `t3-state.json`).
        #[arg(long)]
        records: PathBuf,
        /// Full commit SHA whose fuzzing pass succeeded.
        #[arg(long)]
        commit: String,
        /// Fuzzing mode that passed (`quick` or `deep`; `off` and `replay` are rejected).
        #[arg(long, value_enum)]
        fuzz_mode: FuzzMode,
        /// UTC timestamp of completion (defaults to current UTC second).
        #[arg(long)]
        now: Option<String>,
        /// Alert threshold (`K`, default 10).
        #[arg(long, default_value_t = DEFAULT_MERGE_THRESHOLD)]
        threshold: u64,
    },
    /// Prints the last green `T3` commit SHA (empty if none recorded yet).
    LastGreen {
        /// Shared gate records directory (holds `t3-state.json`).
        #[arg(long)]
        records: PathBuf,
    },
    /// Plans a deterministic `T3` phase against Level 1 (`subblocks.tsv`) and
    /// Level 2 (`journals/`), restoring verified JUnit XMLs into
    /// `target/t3-junit/<phase>/`.
    PhasePlan(PhasePlanArguments),
    /// Records a deterministic `T3` phase attempt into Level 2 (`journals/` and
    /// ADR 0064 `resume-audit.tsv`) and promotes clean passes into Level 1
    /// (`subblocks.tsv`).
    PhaseRecord(PhaseRecordArguments),
    /// Verifies that every active automated Journey variant ran and passed in
    /// Phases 1–2 JUnit XMLs and validates Journey result documents.
    VerifyJourneys(super::t3_verify::VerifyJourneysArguments),
    /// Verifies that every Rust, TypeScript, and Python conformance suite ran
    /// and passed in Phases 1–2 JUnit XMLs and validates Client conformance
    /// case logs.
    VerifyConformance(super::t3_verify::VerifyConformanceArguments),
    /// Plans or executes the `T3` phase DAG (`serial`, `lanes`, or `lanes-fold`
    /// with `PR-E` `fuzz-run` fold; ADR 0135 / ADR 0067, spec W2-D).
    Schedule(super::t3_sched::ScheduleArguments),
    /// Emits a canonical `manifest.json` in `target/t3-junit/` listing merged
    /// runner XMLs while excluding `raw-attempts/` (`F-06`, `X-07`).
    WriteJunitManifest {
        /// JUnit root directory (`target/t3-junit`).
        #[arg(long)]
        junit_dir: PathBuf,
        /// Overall exit status recorded in the manifest.
        #[arg(long, default_value_t = 0)]
        exit_status: i32,
        /// Optional per-phase exit status (`<phase>=<exit_code>`), repeatable (`X-07`).
        #[arg(long = "phase-exit", value_parser = parse_phase_exit_arg)]
        phase_exits: Vec<(String, i32)>,
    },
    /// Prints canonical T3 phase lists, timeout/kill-after budgets, and
    /// realized fuzz target count/seconds as `key=value` lines for
    /// `ci/t3-run.sh`.
    PhaseMeta(PhaseMetaArguments),
    /// Writes a minimal single-suite JUnit XML report for a T3 metrology phase
    /// (`counts-deep`, `perf`) via `junit::write::render_single_suite` (`#4457`).
    WriteMetrologyJunit {
        /// Metrology phase name (`counts-deep` or `perf`).
        #[arg(long)]
        phase: String,
        /// Process exit status (`0` = pass, non-zero = failure).
        #[arg(long)]
        status: i32,
        /// Destination JUnit XML file path.
        #[arg(long)]
        out: PathBuf,
    },
}

/// CLI arguments for `xtask gate t3 phase-meta`.
#[derive(clap::Args)]
pub(crate) struct PhaseMetaArguments {
    /// Execution mode (`quiet-window` or `disjoint-cores`).
    #[arg(long, value_enum, default_value = "quiet-window")]
    mode: T3Mode,
    /// Fuzzing mode (`off`, `replay`, `quick`, or `deep`).
    #[arg(long, value_enum, default_value = "deep")]
    fuzz_mode: super::t3_sched::FuzzScope,
    /// Granted CPU count used for deep-mode fuzz budget calculation.
    #[arg(long)]
    cpus: Option<usize>,
    /// Optional explicit per-target fuzz duration (`GOODFETCH_FUZZ_TARGET_SECONDS`).
    #[arg(long)]
    fuzz_target_seconds: Option<u64>,
    /// Optional total deep-mode fuzz budget (`GOODFETCH_FUZZ_SECONDS`).
    #[arg(long)]
    fuzz_seconds: Option<u64>,
}

/// Companion advisory lock filename for `t3-state.json` RMW serialization (`N-09`).
fn state_lock_path(state_path: &Path) -> PathBuf {
    let mut lock_os = state_path.as_os_str().to_os_string();
    lock_os.push(".lock");
    PathBuf::from(lock_os)
}

/// Runs `op` while holding an exclusive advisory `flock` on `<state_path>.lock` (`N-09`).
fn with_state_lock<T>(state_path: &Path, op: impl FnOnce() -> Result<T>) -> Result<T> {
    if let Some(parent) = state_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating T3 state folder `{}`", parent.display()))?;
    }
    let lock_path = state_lock_path(state_path);
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("opening T3 state lock `{}`", lock_path.display()))?;
    lock_file
        .lock()
        .with_context(|| format!("acquiring T3 state lock `{}`", lock_path.display()))?;
    let outcome = op();
    let _ = lock_file.unlock();
    outcome
}

/// Loads `T3State` from `path`, returning an empty default state when absent.
pub(crate) fn load_state(path: &Path) -> Result<T3State> {
    if !path.exists() {
        return Ok(T3State::default());
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading T3 state `{}`", path.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("parsing T3 state `{}`", path.display()))
}

/// Atomically persists `T3State` to `path` with `sync_all` before rename.
pub(crate) fn save_state(path: &Path, state: &T3State) -> Result<()> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("creating T3 state folder `{}`", parent.display()))?;
    let encoded = serde_json::to_string_pretty(state).context("encoding T3 state JSON")?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("creating temporary T3 state in `{}`", parent.display()))?;
    std::io::Write::write_all(tmp.as_file_mut(), format!("{encoded}\n").as_bytes())
        .with_context(|| format!("writing temporary T3 state in `{}`", parent.display()))?;
    tmp.as_file()
        .sync_all()
        .with_context(|| format!("syncing temporary T3 state for `{}`", path.display()))?;
    tmp.persist(path)
        .map_err(|err| err.error)
        .with_context(|| format!("replacing T3 state `{}`", path.display()))?;
    Ok(())
}

/// Computes the merge-debt report from persisted state and optional git
/// first-parent commit counts since `last_green_commit` and `last_green_fuzz_commit`.
pub(crate) fn debt_report(
    state: &T3State,
    git_merges: Option<u64>,
    git_fuzz_merges: Option<u64>,
    threshold: u64,
) -> DebtReport {
    let threshold = threshold.max(1);
    let merges = git_merges.unwrap_or(state.merges_since_last_green);
    let fuzz_merges = git_fuzz_merges.unwrap_or(state.merges_since_last_green_fuzz);
    DebtReport {
        merges,
        threshold,
        alert: merges >= threshold,
        last_green_commit: state.last_green_commit.clone(),
        fuzz_merges,
        last_green_fuzz_commit: state.last_green_fuzz_commit.clone(),
        last_green_fuzz_tier: state.last_green_fuzz_tier,
    }
}

/// Increments persisted merge debt (and fuzz merge debt) by 1 and returns the updated report.
pub(crate) fn record_merge(state_path: &Path, threshold: u64) -> Result<DebtReport> {
    with_state_lock(state_path, || {
        let mut state = load_state(state_path)?;
        state.merges_since_last_green = state.merges_since_last_green.saturating_add(1);
        state.merges_since_last_green_fuzz = state.merges_since_last_green_fuzz.saturating_add(1);
        save_state(state_path, &state)?;
        Ok(debt_report(&state, None, None, threshold))
    })
}

/// Records a green `T3` run at `commit` and resets merge debt to `0` when
/// `mode == T3Mode::QuietWindow`.
///
/// `T3Mode::DisjointCores` skips metrology (`counts-deep`, `perf`), so it must
/// NOT reset `quiet-window` `last_green_commit` or `merges_since_last_green`
/// (#4457). Fuzz debt (`last_green_fuzz_*` and `merges_since_last_green_fuzz`)
/// is ONLY updated/reset when `fuzz_tier` is `Some(FuzzTier::Quick | FuzzTier::Deep)`.
pub(crate) fn record_green(
    state_path: &Path,
    commit: &str,
    mode: T3Mode,
    fuzz_tier: Option<FuzzTier>,
    now: &str,
    threshold: u64,
) -> Result<DebtReport> {
    with_state_lock(state_path, || {
        let mut state = load_state(state_path)?;
        if mode == T3Mode::QuietWindow {
            state.last_green_commit = Some(commit.to_owned());
            state.last_green_at = Some(now.to_owned());
            state.merges_since_last_green = 0;
            state.last_mode = Some(mode.as_str().to_owned());
        }
        if let Some(tier) = fuzz_tier {
            state.last_green_fuzz_commit = Some(commit.to_owned());
            state.last_green_fuzz_at = Some(now.to_owned());
            state.last_green_fuzz_tier = Some(tier);
            state.merges_since_last_green_fuzz = 0;
        }
        save_state(state_path, &state)?;
        Ok(debt_report(&state, None, None, threshold))
    })
}

/// Records a green `T3` fuzzing pass (`quick` or `deep`) at `commit` under the
/// shared `t3-state.json` advisory lock (`#4493`), resetting
/// `merges_since_last_green_fuzz = 0` and updating `last_green_fuzz_*` without
/// touching `last_green_commit`, `last_green_at`, `merges_since_last_green`, or
/// `last_mode`.
pub(crate) fn record_fuzz_green(
    state_path: &Path,
    commit: &str,
    fuzz_tier: FuzzTier,
    now: &str,
    threshold: u64,
) -> Result<DebtReport> {
    with_state_lock(state_path, || {
        let mut state = load_state(state_path)?;
        state.last_green_fuzz_commit = Some(commit.to_owned());
        state.last_green_fuzz_at = Some(now.to_owned());
        state.last_green_fuzz_tier = Some(fuzz_tier);
        state.merges_since_last_green_fuzz = 0;
        save_state(state_path, &state)?;
        Ok(debt_report(&state, None, None, threshold))
    })
}

fn git_first_parent_merges(root: &Path, since_commit: &str, git_ref: &str) -> Option<u64> {
    if !git::succeeds(
        root,
        &["merge-base", "--is-ancestor", since_commit, git_ref],
    )
    .unwrap_or(false)
    {
        return None;
    }
    let range = format!("{since_commit}..{git_ref}");
    git::line(root, &["rev-list", "--count", "--first-parent", &range])
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

fn state_path_in(records: &Path) -> PathBuf {
    records.join(STATE_FILE_NAME)
}

fn utc_now_iso() -> String {
    Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn run_debt_command(
    root: &Path,
    records: &Path,
    git_ref: Option<&str>,
    threshold: u64,
    kv: bool,
    environment: &Environment,
) -> Result<()> {
    let state_path = state_path_in(&environment.path(records));
    let state = load_state(&state_path)?;
    let git_count = state
        .last_green_commit
        .as_deref()
        .zip(git_ref)
        .and_then(|(commit, reference)| git_first_parent_merges(root, commit, reference));
    let git_fuzz_count = state
        .last_green_fuzz_commit
        .as_deref()
        .zip(git_ref)
        .and_then(|(commit, reference)| git_first_parent_merges(root, commit, reference));
    let report = debt_report(&state, git_count, git_fuzz_count, threshold);
    if kv {
        output::line(&report.render_kv());
    } else {
        output::line(&report.summary_line());
        if report.last_green_commit.is_none() {
            output::line(&format!(
                "note: last_green_commit is null in {} — automated bisect reports BisectUnavailable until a canonical green `quiet-window` `just t3-run` anchors it (or pass `--good <sha>` to `just t3-triage`)",
                state_path.display()
            ));
        }
    }
    Ok(())
}

pub(crate) fn run(command: Command, environment: &Environment) -> Result<ExitCode> {
    let root = environment.root.as_path();
    match command {
        Command::Debt {
            records,
            git_ref,
            threshold,
            kv,
        } => run_debt_command(
            root,
            &records,
            git_ref.as_deref(),
            threshold,
            kv,
            environment,
        )?,
        Command::RecordMerge { records, threshold } => {
            let state_path = state_path_in(&environment.path(&records));
            let report = record_merge(&state_path, threshold)?;
            output::line(&report.summary_line());
        }
        Command::RecordGreen {
            records,
            commit,
            mode,
            fuzz_mode,
            now,
            threshold,
        } => {
            ensure_clean_worktree_at_commit(root, &commit, "t3 record-green")?;
            let state_path = state_path_in(&environment.path(&records));
            let timestamp = now.unwrap_or_else(utc_now_iso);
            let fuzz_tier = fuzz_mode.and_then(FuzzMode::green_tier);
            let report =
                record_green(&state_path, &commit, mode, fuzz_tier, &timestamp, threshold)?;
            output::line(&report.summary_line());
        }
        Command::RecordFuzzGreen {
            records,
            commit,
            fuzz_mode,
            now,
            threshold,
        } => run_record_fuzz_green(
            root,
            &records,
            &commit,
            fuzz_mode,
            now.as_deref(),
            threshold,
            environment,
        )?,
        Command::LastGreen { records } => {
            let state_path = state_path_in(&environment.path(&records));
            let state = load_state(&state_path)?;
            if let Some(commit) = state.last_green_commit {
                output::line(&commit);
            }
        }
        Command::PhasePlan(args) => return run_phase_plan(&args, environment),
        Command::PhaseRecord(args) => return run_phase_record(&args, environment),
        Command::VerifyJourneys(args) => {
            return super::t3_verify::run_verify_journeys(&args, environment);
        }
        Command::VerifyConformance(args) => {
            return super::t3_verify::run_verify_conformance(&args, environment);
        }
        Command::Schedule(args) => {
            return super::t3_sched::run_schedule(&args, environment);
        }
        Command::WriteJunitManifest {
            junit_dir,
            exit_status,
            phase_exits,
        } => {
            let resolved = environment.path(&junit_dir);
            let phase_map: BTreeMap<String, i32> = phase_exits.into_iter().collect();
            crate::junit::manifest::write_canonical_t3_manifest_with_phases(
                &resolved,
                exit_status,
                &phase_map,
            )?;
        }
        Command::PhaseMeta(args) => run_phase_meta(root, &args),
        Command::WriteMetrologyJunit { phase, status, out } => {
            let resolved = environment.path(&out);
            write_metrology_junit(&phase, status, &resolved)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn run_record_fuzz_green(
    root: &Path,
    records: &Path,
    commit: &str,
    fuzz_mode: FuzzMode,
    now: Option<&str>,
    threshold: u64,
    environment: &Environment,
) -> Result<()> {
    let Some(tier) = fuzz_mode.green_tier() else {
        anyhow::bail!(
            "record-fuzz-green requires --fuzz-mode `quick` or `deep` (got `{}`)",
            match fuzz_mode {
                FuzzMode::Off => "off",
                FuzzMode::Replay => "replay",
                FuzzMode::Quick => "quick",
                FuzzMode::Deep => "deep",
            }
        );
    };
    ensure_clean_worktree_at_commit(root, commit, "t3 record-fuzz-green")?;
    let state_path = state_path_in(&environment.path(records));
    let timestamp = now.map_or_else(utc_now_iso, str::to_owned);
    let report = record_fuzz_green(&state_path, commit, tier, &timestamp, threshold)?;
    output::line(&report.summary_line());
    Ok(())
}

fn run_phase_meta(root: &Path, args: &PhaseMetaArguments) {
    let query = super::t3_sched::PhaseMetaQuery {
        mode: args.mode,
        fuzz_mode: args.fuzz_mode,
        cpus: args
            .cpus
            .unwrap_or(super::t3_sched::REFERENCE_HOST_CORES)
            .max(1),
        fuzz_target_count: super::t3_sched::discover_fuzz_target_count(root),
        caller_fuzz_target_seconds: args.fuzz_target_seconds,
        caller_fuzz_seconds: args.fuzz_seconds,
    };
    output::line(&super::t3_sched::render_phase_meta_kv(&query));
}

/// Writes a minimal single-suite JUnit XML report for a T3 metrology phase.
pub(crate) fn write_metrology_junit(phase: &str, status: i32, out: &Path) -> Result<()> {
    let phase = phase.trim();
    ensure!(!phase.is_empty(), "metrology phase name must be non-empty");
    let failure_msg =
        (status != 0).then(|| format!("T3 metrology phase {phase} exited with status {status}"));
    let case = junit::write::SyntheticTestCase {
        classname: "t3.metrology",
        name: phase,
        time: Some("0"),
        failure_message: failure_msg.as_deref(),
    };
    let xml = junit::write::render_single_suite("t3.metrology", &[case])?;
    super::store_fs::atomic_write_file(out, xml.as_bytes())
}

fn resolve_order_seed(explicit: Option<&str>, environment: &Environment) -> Option<String> {
    if let Some(seed) = explicit {
        let trimmed = seed.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    environment
        .order_seed
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn resolve_stress_base_oid(root: &Path, stress_base: Option<&str>) -> Result<String> {
    let Some(raw) = stress_base.map(str::trim).filter(|s| !s.is_empty()) else {
        anyhow::bail!(
            "T3 heavy-stress requires an explicit --stress-base <ref> when last_green_commit is absent (refusing silent HEAD~1 fallback)"
        );
    };
    let spec = format!("{raw}^{{commit}}");
    let oid = git::line(root, &["rev-parse", "--verify", &spec])
        .with_context(|| format!("resolving T3 heavy-stress base `{raw}` to a commit OID"))?;
    let oid = oid.trim().to_owned();
    ensure!(
        oid.len() == 40 && oid.bytes().all(|b| b.is_ascii_hexdigit()),
        "resolved T3 heavy-stress base `{raw}` is not a 40-hex commit OID: `{oid}`"
    );
    Ok(oid)
}

fn t3_base_spec(kind: SubblockKind, nextest_profile: Option<&str>) -> SubblockSpec {
    SubblockSpec {
        step: T3_STEP_NAME.to_owned(),
        kind,
        suite: SubblockSuite::T3,
        layer: Layer::Merge,
        nextest_profile: nextest_profile.map(str::to_owned),
        cargo_profile: None,
        vitest_t2_tags_filter: None,
        pytest_t2_attached: true,
        mcp_conformance_t2: true,
        docs_samples_expected_products: None,
        docs_axe_separate: None,
        docs_links_separate: None,
        docs_site_prebuilt: None,
    }
}

fn t3_non_rust_specs(ts_packages: &[String], py_packages: &[String]) -> Vec<SubblockSpec> {
    let mut specs = Vec::new();
    for pkg in ts_packages {
        specs.push(t3_base_spec(
            SubblockKind::T3Vitest {
                package: Some(pkg.clone()),
            },
            None,
        ));
        specs.push(t3_base_spec(
            SubblockKind::T3Playwright {
                package: Some(pkg.clone()),
            },
            None,
        ));
    }
    specs.push(t3_base_spec(SubblockKind::T3Vitest { package: None }, None));
    specs.push(t3_base_spec(
        SubblockKind::T3Playwright { package: None },
        None,
    ));
    for pkg in py_packages {
        specs.push(t3_base_spec(
            SubblockKind::T3Pytest {
                package: Some(pkg.clone()),
            },
            None,
        ));
    }
    specs.push(t3_base_spec(SubblockKind::T3Pytest { package: None }, None));
    specs
}

fn t3_heavy_stress_specs(
    all_crates: Vec<String>,
    ts_packages: Vec<String>,
    py_packages: Vec<String>,
    stress_base: Option<&str>,
) -> Vec<SubblockSpec> {
    let base_oid = stress_base.unwrap_or("");
    let selected = vec![(20_u32, format!("base:{base_oid}"))];
    let mut specs: Vec<SubblockSpec> = all_crates
        .into_iter()
        .map(|member| {
            t3_base_spec(
                SubblockKind::Stress {
                    tier: StressTier::T3,
                    runner: Runner::Nextest,
                    member,
                    selected_tests: selected.clone(),
                },
                Some("ci"),
            )
        })
        .collect();
    for member in ts_packages {
        specs.push(t3_base_spec(
            SubblockKind::Stress {
                tier: StressTier::T3,
                runner: Runner::Vitest,
                member: member.clone(),
                selected_tests: selected.clone(),
            },
            None,
        ));
        specs.push(t3_base_spec(
            SubblockKind::Stress {
                tier: StressTier::T3,
                runner: Runner::Playwright,
                member,
                selected_tests: selected.clone(),
            },
            None,
        ));
    }
    for member in py_packages {
        specs.push(t3_base_spec(
            SubblockKind::Stress {
                tier: StressTier::T3,
                runner: Runner::Pytest,
                member,
                selected_tests: selected.clone(),
            },
            None,
        ));
    }
    specs
}

fn t3_nextest_specs(
    all_crates: Vec<String>,
    workspace: &WorkspaceMembers,
    crates_filter: Option<&BTreeSet<String>>,
    targets_filter: Option<&BTreeSet<String>>,
) -> Vec<SubblockSpec> {
    let mut specs = Vec::new();
    for krate in all_crates {
        if let Some(binaries) = crate_split_binaries(workspace, &krate) {
            for bin in binaries {
                let token = target_token(&krate, Some(&bin));
                let included = match (targets_filter, crates_filter) {
                    (Some(tf), _) => tf.contains(&token) || tf.contains(&krate),
                    (None, Some(cf)) => cf.contains(&krate),
                    (None, None) => true,
                };
                if included {
                    specs.push(t3_base_spec(
                        SubblockKind::T3Nextest {
                            krate: krate.clone(),
                            binary: Some(bin),
                        },
                        Some("t3"),
                    ));
                }
            }
        } else {
            let included = match (targets_filter, crates_filter) {
                (Some(tf), _) => tf.contains(&krate),
                (None, Some(cf)) => cf.contains(&krate),
                (None, None) => true,
            };
            if included {
                specs.push(t3_base_spec(
                    SubblockKind::T3Nextest {
                        krate,
                        binary: None,
                    },
                    Some("t3"),
                ));
            }
        }
    }
    specs
}

fn t3_subblock_specs(
    phase: DeterministicPhase,
    workspace: &WorkspaceMembers,
    stress_base: Option<&str>,
    crates_filter: Option<&BTreeSet<String>>,
    targets_filter: Option<&BTreeSet<String>>,
) -> Vec<SubblockSpec> {
    let all_crates: Vec<String> = workspace
        .all()
        .filter(|(_, kind)| *kind == affected::Kind::Crate)
        .map(|(name, _)| name)
        .collect();
    let ts_packages: Vec<String> = workspace
        .all()
        .filter(|(_, kind)| *kind == affected::Kind::TypeScript)
        .map(|(name, _)| name)
        .collect();
    let py_packages: Vec<String> = workspace
        .all()
        .filter(|(_, kind)| *kind == affected::Kind::Python)
        .map(|(name, _)| name)
        .collect();

    match phase {
        DeterministicPhase::NextestT3 => {
            t3_nextest_specs(all_crates, workspace, crates_filter, targets_filter)
        }
        DeterministicPhase::DockerSinks => all_crates
            .into_iter()
            .filter(|k| match (targets_filter, crates_filter) {
                (Some(tf), _) => tf.contains(k),
                (None, Some(cf)) => cf.contains(k),
                (None, None) => true,
            })
            .map(|krate| t3_base_spec(SubblockKind::T3Docker { krate }, Some("container")))
            .collect(),
        DeterministicPhase::TsPython => t3_non_rust_specs(&ts_packages, &py_packages),
        DeterministicPhase::Journeys => {
            let rust_set: BTreeSet<String> = all_crates.into_iter().collect();
            let ts_set: BTreeSet<String> = ts_packages.into_iter().collect();
            let py_set: BTreeSet<String> = py_packages.into_iter().collect();
            vec![
                t3_base_spec(
                    SubblockKind::T3Journeys {
                        runner: Runner::Nextest,
                        owning_members: rust_set,
                    },
                    Some("ci"),
                ),
                t3_base_spec(
                    SubblockKind::T3Journeys {
                        runner: Runner::Vitest,
                        owning_members: ts_set.clone(),
                    },
                    None,
                ),
                t3_base_spec(
                    SubblockKind::T3Journeys {
                        runner: Runner::Playwright,
                        owning_members: ts_set,
                    },
                    None,
                ),
                t3_base_spec(
                    SubblockKind::T3Journeys {
                        runner: Runner::Pytest,
                        owning_members: py_set,
                    },
                    None,
                ),
            ]
        }
        DeterministicPhase::Visual => vec![t3_base_spec(SubblockKind::T3Visual, None)],
        DeterministicPhase::LintDocs => vec![t3_base_spec(SubblockKind::T3LintDocs, None)],
        DeterministicPhase::Conformance => {
            let rust_set: BTreeSet<String> = all_crates.into_iter().collect();
            let ts_set: BTreeSet<String> = ts_packages.into_iter().collect();
            let py_set: BTreeSet<String> = py_packages.into_iter().collect();
            vec![
                t3_base_spec(
                    SubblockKind::T3Conformance {
                        runner: Runner::Nextest,
                        owning_members: rust_set,
                    },
                    Some("ci"),
                ),
                t3_base_spec(
                    SubblockKind::T3Conformance {
                        runner: Runner::Vitest,
                        owning_members: ts_set,
                    },
                    None,
                ),
                t3_base_spec(
                    SubblockKind::T3Conformance {
                        runner: Runner::Pytest,
                        owning_members: py_set,
                    },
                    None,
                ),
            ]
        }
        DeterministicPhase::HeavyStress => {
            t3_heavy_stress_specs(all_crates, ts_packages, py_packages, stress_base)
        }
    }
}

fn nextest_target_of(spec: &SubblockSpec) -> Option<(&str, Option<&str>)> {
    match &spec.kind {
        SubblockKind::T3Nextest { krate, binary } => Some((krate.as_str(), binary.as_deref())),
        SubblockKind::T3Docker { krate } => Some((krate.as_str(), None)),
        _ => None,
    }
}

fn target_token(krate: &str, binary: Option<&str>) -> String {
    match binary {
        Some(bin) => format!("{krate}::{bin}"),
        None => krate.to_owned(),
    }
}

fn journal_runner_of(spec: &SubblockSpec) -> Option<JournalRunner> {
    match spec.kind.runner_name() {
        "nextest" => Some(JournalRunner::Nextest),
        "vitest" => Some(JournalRunner::Vitest),
        "playwright" => Some(JournalRunner::Playwright),
        "pytest" => Some(JournalRunner::Pytest),
        _ => None,
    }
}

fn copy_xml_files_into_subdir(src_dir: &Path, dest_dir: &Path, subdir: &str) -> Result<usize> {
    let canonical_src = ensure_real_dir(src_dir)?;
    let mut files = Vec::new();
    collect_regular_files_checked(&canonical_src, &canonical_src, &mut files)?;
    files.retain(|(rel, _)| {
        Path::new(rel)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("xml"))
    });
    if files.is_empty() {
        return Ok(0);
    }
    let target_root = dest_dir.join("reused").join(subdir);
    std::fs::create_dir_all(&target_root)
        .with_context(|| format!("creating {}", target_root.display()))?;
    files.sort_by(|(a, _), (b, _)| a.cmp(b));
    let mut copied = 0_usize;
    for (rel, full) in &files {
        let dst = target_root.join(rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::copy(full, &dst)
            .with_context(|| format!("restoring {} -> {}", full.display(), dst.display()))?;
        copied += 1;
    }
    Ok(copied)
}

fn build_nextest_exclude_expr(passed_test_ids: &BTreeSet<String>) -> Option<String> {
    const MAX_EXPR_BYTES: usize = 32 * 1024;
    if passed_test_ids.is_empty() {
        return None;
    }
    let mut clauses = Vec::with_capacity(passed_test_ids.len());
    for raw in passed_test_ids {
        clauses.push(format_nextest_exact_clause(raw).ok()?);
    }
    let expr = format!("not ({})", clauses.join(" | "));
    (expr.len() <= MAX_EXPR_BYTES).then_some(expr)
}

fn runner_of_junit_filename(rel: &str) -> Option<JournalRunner> {
    let normalized = rel.replace('\\', "/");
    if normalized.starts_with("raw-attempts/")
        || normalized.starts_with("reused/")
        || normalized.starts_with("merged/")
    {
        return None;
    }
    let base = Path::new(&normalized)
        .file_name()
        .and_then(|n| n.to_str())?
        .to_ascii_lowercase();
    if base.starts_with("reused-") || base.starts_with("audit-") || base.starts_with("merged-") {
        return None;
    }
    if base.starts_with("nextest") {
        Some(JournalRunner::Nextest)
    } else if base.starts_with("vitest") {
        Some(JournalRunner::Vitest)
    } else if base.starts_with("playwright") {
        Some(JournalRunner::Playwright)
    } else if base.starts_with("pytest") {
        Some(JournalRunner::Pytest)
    } else {
        None
    }
}

struct SubblockContextInputs {
    tree_index: GitTreeIndex,
    workspace: WorkspaceMembers,
    rust_inputs: Option<evidence::RustInputs>,
    tests_read_elsewhere: BTreeSet<String>,
    precomputed: PrecomputedKeyData,
}

impl SubblockContextInputs {
    fn as_context<'a>(
        &'a self,
        root: &'a Path,
        head: &'a str,
        tree: &'a str,
        host_fingerprint: &'a str,
        order_seed: Option<&'a str>,
    ) -> SubblockKeyContext<'a> {
        SubblockKeyContext {
            root,
            head,
            tree,
            tree_index: &self.tree_index,
            host_fingerprint,
            workspace: &self.workspace,
            rust_inputs: self.rust_inputs.as_ref(),
            tests_read_elsewhere: &self.tests_read_elsewhere,
            order_seed,
            skipped_txt_digest: None,
            docs_samples_manifest_digest: None,
            docs_site_build_digest: None,
            precomputed: Some(&self.precomputed),
        }
    }
}

fn build_subblock_context_inputs(
    root: &Path,
    cargo: &std::ffi::OsStr,
    records: &Path,
    tree: &str,
    phase: DeterministicPhase,
    target_dir: Option<&Path>,
) -> Result<SubblockContextInputs> {
    let tree_index = GitTreeIndex::from_git(root, tree)?;
    let workspace = WorkspaceMembers::read(cargo, root)?;
    let rust_inputs = if phase.needs_rust_inputs() {
        let target = target_dir.map_or_else(|| root.join("target"), Path::to_path_buf);
        if target.is_dir() {
            evidence::rust_inputs(root, cargo, &target, &workspace).ok()
        } else {
            None
        }
    } else {
        None
    };
    let (tests_read_elsewhere, precomputed) = PrecomputedKeyData::load_or_build_for_tree(
        records,
        root,
        tree,
        &workspace,
        &tree_index,
        rust_inputs.as_ref(),
    )?;
    Ok(SubblockContextInputs {
        tree_index,
        workspace,
        rust_inputs,
        tests_read_elsewhere,
        precomputed,
    })
}

#[derive(Default)]
struct PhasePlanTotals {
    reused: usize,
    missing: usize,
    restored_junit_files: usize,
    missing_crates: BTreeSet<String>,
    missing_targets: Vec<String>,
    passed_in_partial_journals: BTreeSet<String>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "evaluates one deterministic sub-block against L1 cache and L2 journal"
)]
fn plan_single_subblock(
    spec: &SubblockSpec,
    phase: DeterministicPhase,
    ctx: &SubblockKeyContext<'_>,
    key: &Key,
    l1_store: &SubblockStore,
    l2_store: &JournalStore,
    policy: SubblockCachePolicy,
    head: &str,
    host_fp: &str,
    order_seed: Option<&str>,
    now: u64,
    restore_dir: Option<&Path>,
    totals: &mut PhasePlanTotals,
) -> Result<()> {
    let computed = compute_subblock_key_detailed(ctx, spec)?;
    if let LookupOutcome::Hit(entry) = l1_store.lookup(
        key,
        T3_STEP_NAME,
        &computed.subblock_id,
        &computed.content_key,
        host_fp,
        now,
        policy,
    )? {
        if let Some(dest) = restore_dir {
            let stage = tempfile::tempdir().context("creating L1 materialize staging dir")?;
            let _ = l1_store.materialize(
                &entry,
                host_fp,
                now,
                &MaterializeTarget {
                    evidence_dir: stage.path(),
                    insta_refs_dest: None,
                    test_records_dest: None,
                    docs_samples_counts_dest: None,
                    docs_samples_run_id: None,
                },
            )?;
            let slug = computed.subblock_id.slug();
            totals.restored_junit_files += copy_xml_files_into_subdir(stage.path(), dest, &slug)?;
        }
        totals.reused += 1;
        return Ok(());
    }

    if let Some(runner) = journal_runner_of(spec) {
        let jkey = JournalKey::new(head, host_fp, T3_STEP_NAME, computed.subblock_id.clone())?;
        if let JournalLoad::Valid(journal) =
            l2_store.load_for_content_key(key, &jkey, &computed.content_key, order_seed, now)
        {
            let latest = journal.latest_outcomes();
            let last_clean = journal
                .attempts
                .last()
                .is_some_and(|a| a.exit_status == 0 && !a.interrupted);
            let any_fail = latest.values().any(|o| *o == TestOutcome::Fail);
            if last_clean && !any_fail && !latest.is_empty() {
                if let Some(dest) = restore_dir {
                    let stage = tempfile::tempdir().context("creating L2 merge staging dir")?;
                    let report = l2_store.merge_junit_into_evidence(
                        key,
                        &MergeEvidenceInput {
                            id: &jkey,
                            content_key: &computed.content_key,
                            runner,
                            out_dir: stage.path(),
                            invocation_id: Some("t3-resumed"),
                            chunk: None,
                            insta_refs_out: None,
                            test_records_out: None,
                            docs_samples_counts_out: None,
                        },
                    )?;
                    let subdir = format!("l2-{}", computed.subblock_id.slug());
                    totals.restored_junit_files +=
                        copy_xml_files_into_subdir(stage.path(), dest, &subdir)?;
                    if !report.l1_promotion_allowed {
                        totals.restored_junit_files += copy_raw_audit_junits(
                            &report.raw_attempt_junits,
                            dest,
                            &computed.subblock_id.slug(),
                            runner,
                        )?;
                    }
                }
                totals.reused += 1;
                return Ok(());
            }
            if phase.is_crate_nextest() {
                for (test_id, outcome) in latest {
                    if outcome == TestOutcome::Pass {
                        totals.passed_in_partial_journals.insert(test_id.to_owned());
                    }
                }
            }
        }
    }

    totals.missing += 1;
    if let Some((krate, binary)) = nextest_target_of(spec) {
        totals.missing_crates.insert(krate.to_owned());
        totals.missing_targets.push(target_token(krate, binary));
    }
    Ok(())
}

fn plan_phase_subblocks_with<F>(
    specs: &[SubblockSpec],
    phase: DeterministicPhase,
    restore_dir: Option<&Path>,
    mut eval: F,
) -> Result<(&'static str, PhasePlanTotals)>
where
    F: FnMut(&SubblockSpec, Option<&Path>, &mut PhasePlanTotals) -> Result<()>,
{
    let mut totals = PhasePlanTotals::default();
    for spec in specs {
        let effective_restore = if phase.is_crate_nextest() || totals.missing == 0 {
            restore_dir
        } else {
            None
        };
        eval(spec, effective_restore, &mut totals)?;
    }

    let action = if totals.missing == 0 && !specs.is_empty() {
        "reuse"
    } else {
        "run"
    };
    if !phase.is_crate_nextest() && action == "run" {
        if let Some(dest) = restore_dir {
            let reused_dir = dest.join("reused");
            if reused_dir.exists() {
                std::fs::remove_dir_all(&reused_dir).with_context(|| {
                    format!("removing stale reused JUnit dir {}", reused_dir.display())
                })?;
            }
        }
        totals.restored_junit_files = 0;
    }
    Ok((action, totals))
}

#[expect(
    clippy::too_many_arguments,
    reason = "evaluates all deterministic sub-blocks for one T3 phase against L1 cache and L2 journal"
)]
fn plan_phase_subblocks(
    specs: &[SubblockSpec],
    phase: DeterministicPhase,
    ctx: &SubblockKeyContext<'_>,
    key: &Key,
    l1_store: &SubblockStore,
    l2_store: &JournalStore,
    policy: SubblockCachePolicy,
    head: &str,
    host_fp: &str,
    order_seed: Option<&str>,
    now: u64,
    restore_dir: Option<&Path>,
) -> Result<(&'static str, PhasePlanTotals)> {
    plan_phase_subblocks_with(
        specs,
        phase,
        restore_dir,
        |spec, effective_restore, totals| {
            plan_single_subblock(
                spec,
                phase,
                ctx,
                key,
                l1_store,
                l2_store,
                policy,
                head,
                host_fp,
                order_seed,
                now,
                effective_restore,
                totals,
            )
        },
    )
}

fn run_phase_plan(args: &PhasePlanArguments, environment: &Environment) -> Result<ExitCode> {
    let root = environment.root.as_path();
    let no_resume = no_resume_enabled(args.no_resume, environment);
    if no_resume {
        output::line(
            "action=run\nreused=0\nmissing=1\nrestored_junit_files=0\nmissing_crates=\nmissing_targets=\nresume_exclude_expr=\nreason=--no-resume / GOODFETCH_GATE_NO_RESUME bypasses T3 L1+L2 resume",
        );
        return Ok(ExitCode::SUCCESS);
    }
    let Some((head, tree)) = resolve_clean_head_and_tree(root, args.head.as_deref())? else {
        output::line(
            "action=run\nreused=0\nmissing=1\nrestored_junit_files=0\nmissing_crates=\nmissing_targets=\nresume_exclude_expr=\nreason=working tree has uncommitted changes",
        );
        return Ok(ExitCode::SUCCESS);
    };

    let records = environment.path(&args.records);
    let key = super::resolve_key(environment, args.key.as_deref(), true)?;
    let host_fp = resolve_host_fingerprint(environment, args.host.as_deref(), &args.environment)?;
    let now = args.now.unwrap_or_else(current_unix_secs);
    let order_seed = resolve_order_seed(args.order_seed.as_deref(), environment);
    let target_dir = args.target_dir.as_deref().map(|p| environment.path(p));
    let restore_dir = args.restore_junit.as_deref().map(|p| environment.path(p));

    let inputs = build_subblock_context_inputs(
        root,
        &environment.cargo,
        &records,
        &tree,
        args.phase,
        target_dir.as_deref(),
    )?;
    let ctx = inputs.as_context(root, &head, &tree, &host_fp, order_seed.as_deref());

    let stress_base_oid = (args.phase == DeterministicPhase::HeavyStress)
        .then(|| resolve_stress_base_oid(root, args.stress_base.as_deref()))
        .transpose()?;
    let specs = t3_subblock_specs(
        args.phase,
        &inputs.workspace,
        stress_base_oid.as_deref(),
        None,
        None,
    );
    let l1_store = SubblockStore::new(records.clone());
    let l2_store = JournalStore::new(records);
    let policy = SubblockCachePolicy::from_flags(Layer::Merge, (false, no_resume), (false, false));

    let (action, totals) = plan_phase_subblocks(
        &specs,
        args.phase,
        &ctx,
        &key,
        &l1_store,
        &l2_store,
        policy,
        &head,
        &host_fp,
        order_seed.as_deref(),
        now,
        restore_dir.as_deref(),
    )?;
    let exclude_expr = if args.phase.is_crate_nextest() && action == "run" {
        build_nextest_exclude_expr(&totals.passed_in_partial_journals).unwrap_or_default()
    } else {
        String::new()
    };
    let reason = if action == "reuse" {
        format!(
            "all {} sub-block(s) of T3 phase `{}` satisfied from signed L1/L2 cache",
            totals.reused,
            args.phase.as_str()
        )
    } else {
        format!(
            "T3 phase `{}` has {} uncached sub-block(s) ({} reused)",
            args.phase.as_str(),
            totals.missing,
            totals.reused
        )
    };
    let missing_crates: Vec<&str> = totals.missing_crates.iter().map(String::as_str).collect();
    output::line(&format!(
        "action={action}\nreused={}\nmissing={}\nrestored_junit_files={}\nmissing_crates={}\nmissing_targets={}\nresume_exclude_expr={exclude_expr}\nreason={reason}",
        totals.reused,
        totals.missing,
        totals.restored_junit_files,
        missing_crates.join(" "),
        totals.missing_targets.join(" ")
    ));
    Ok(ExitCode::SUCCESS)
}

fn copy_raw_audit_junits(
    raw_paths: &[PathBuf],
    dest_dir: &Path,
    slug: &str,
    runner: JournalRunner,
) -> Result<usize> {
    if raw_paths.is_empty() {
        return Ok(0);
    }
    let target_dir = dest_dir.join("raw-attempts").join(slug);
    std::fs::create_dir_all(&target_dir)
        .with_context(|| format!("creating {}", target_dir.display()))?;
    let mut copied = 0_usize;
    for path in raw_paths {
        if !path.is_file() {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("attempt.xml");
        let dst = target_dir.join(format!("{}-{name}", runner.as_str()));
        std::fs::copy(path, &dst).with_context(|| {
            format!(
                "copying audit JUnit {} -> {}",
                path.display(),
                dst.display()
            )
        })?;
        copied += 1;
    }
    Ok(copied)
}

fn write_manifest_evidence_dir(
    dir: &Path,
    invocation_id: &str,
    runner_files: &[(String, Vec<PathBuf>)],
) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut runners = Vec::new();
    for (runner_name, paths) in runner_files {
        let mut rel_paths = Vec::new();
        for (idx, src) in paths.iter().enumerate() {
            let base = src
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("junit.xml");
            let file_name = if idx == 0 {
                format!("{runner_name}-{base}")
            } else {
                format!("{runner_name}-{idx}-{base}")
            };
            std::fs::copy(src, dir.join(&file_name)).with_context(|| {
                format!("staging JUnit {} into {}", src.display(), dir.display())
            })?;
            rel_paths.push(file_name);
        }
        runners.push(junit_manifest::RunnerEvidence {
            runner: runner_name.clone(),
            exit_status: 0,
            junit_paths: rel_paths,
        });
    }
    let manifest = junit_manifest::EvidenceManifest {
        schema_version: junit_manifest::MANIFEST_SCHEMA_VERSION,
        invocation_id: invocation_id.to_owned(),
        step: T3_STEP_NAME.to_owned(),
        chunk: None,
        exit_status: 0,
        runners,
        phases: Vec::new(),
        non_test_failures: Vec::new(),
    };
    let encoded = serde_json::to_string_pretty(&manifest).context("encoding evidence manifest")?;
    std::fs::write(
        dir.join(junit_manifest::MANIFEST_FILE),
        format!("{encoded}\n"),
    )
    .with_context(|| format!("writing manifest in {}", dir.display()))?;
    Ok(())
}

fn collect_fresh_junits_by_runner(
    junit_dir: &Path,
) -> Result<BTreeMap<JournalRunner, Vec<PathBuf>>> {
    let mut by_runner: BTreeMap<JournalRunner, Vec<PathBuf>> = BTreeMap::new();
    if !junit_dir.is_dir() {
        return Ok(by_runner);
    }
    let canonical = ensure_real_dir(junit_dir)?;
    let mut files = Vec::new();
    collect_regular_files_checked(&canonical, &canonical, &mut files)?;
    files.sort_by(|(a, _), (b, _)| a.cmp(b));
    for (rel, full) in files {
        if !Path::new(&rel)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("xml"))
        {
            continue;
        }
        if let Some(runner) = runner_of_junit_filename(&rel) {
            by_runner.entry(runner).or_default().push(full);
        }
    }
    Ok(by_runner)
}

fn copy_attempts_for_audit(
    l2_store: &JournalStore,
    jkey: &JournalKey,
    dest_dir: &Path,
    slug: &str,
    runner: JournalRunner,
) -> Result<()> {
    let attempts_dir = l2_store.attempts_dir(jkey);
    if !attempts_dir.is_dir() {
        return Ok(());
    }
    let mut raw_xmls = Vec::new();
    for entry in std::fs::read_dir(&attempts_dir)? {
        let p = entry?.path();
        if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("xml")) {
            raw_xmls.push(p);
        }
    }
    raw_xmls.sort();
    let _ = copy_raw_audit_junits(&raw_xmls, dest_dir, slug, runner)?;
    Ok(())
}

fn nextest_crate_exit(crate_failed: bool, phase_exit: i32, interrupted: bool) -> i32 {
    if crate_failed {
        100
    } else if interrupted {
        143
    } else if phase_exit == 0 || phase_exit == 100 {
        0
    } else {
        phase_exit
    }
}

/// Per-runner failure accounting across split non-crate packages (`X-02`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RunnerExitAccounting {
    exit_one_explained: bool,
    runner_has_unowned_failure: bool,
    runner_has_any_failure: bool,
}

fn non_crate_package_exit(
    pkg_failed: bool,
    phase: DeterministicPhase,
    phase_exit: i32,
    interrupted: bool,
    accounting: RunnerExitAccounting,
) -> i32 {
    if pkg_failed {
        1
    } else if interrupted {
        143
    } else if accounting.runner_has_unowned_failure {
        if phase_exit != 0 { phase_exit } else { 1 }
    } else if phase_exit == 0
        || (phase != DeterministicPhase::HeavyStress
            && phase_exit == 1
            && accounting.exit_one_explained)
    {
        0
    } else {
        phase_exit
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "records one crate nextest L2 journal attempt and eligible L1 entry"
)]
fn record_one_crate_nextest(
    krate: &str,
    crate_xml: &str,
    computed: &super::subblock_key::ComputedSubblockKey,
    key: &Key,
    l1_store: &SubblockStore,
    l2_store: &JournalStore,
    audit_entries: &[super::journal::ResumeAuditEntry],
    policy: SubblockCachePolicy,
    args: &PhaseRecordArguments,
    head: &str,
    tree: &str,
    host_fp: &str,
    order_seed: Option<&str>,
    now: u64,
    junit_dir: Option<&Path>,
) -> Result<(usize, usize, usize)> {
    let cases = junit::test_case_outcomes("nextest", crate_xml)?;
    let suite_failed = junit::has_suite_level_failure(crate_xml)?;
    let crate_failed = suite_failed || cases.iter().any(|c| c.ending == Ending::Failed);
    let crate_exit = nextest_crate_exit(crate_failed, args.exit_status, args.interrupted);

    let stage_xml =
        tempfile::NamedTempFile::new().context("creating temporary per-crate JUnit file")?;
    std::fs::write(stage_xml.path(), crate_xml)?;
    let jkey = JournalKey::new(head, host_fp, T3_STEP_NAME, computed.subblock_id.clone())?;
    let report = l2_store.record_attempt(
        key,
        &RecordAttemptInput {
            id: &jkey,
            content_key: &computed.content_key,
            tree,
            order_seed,
            runner: JournalRunner::Nextest,
            exit_status: crate_exit,
            interrupted: args.interrupted,
            source: AttemptOutcomeSource::JunitFile(stage_xml.path()),
            side_fragments: AttemptSideFragments::default(),
            at: now,
        },
    )?;

    if !report.l1_promotion_allowed
        && let Some(dir) = junit_dir
    {
        copy_attempts_for_audit(
            l2_store,
            &jkey,
            dir,
            &computed.subblock_id.slug(),
            JournalRunner::Nextest,
        )?;
    }

    let mut l1_recorded = 0_usize;
    if crate_exit == 0 && !args.interrupted {
        let merged_stage = tempfile::tempdir().context("creating merged evidence dir")?;
        let merge_report = l2_store.merge_junit_into_evidence(
            key,
            &MergeEvidenceInput {
                id: &jkey,
                content_key: &computed.content_key,
                runner: JournalRunner::Nextest,
                out_dir: merged_stage.path(),
                invocation_id: Some(&format!("t3-{krate}")),
                chunk: None,
                insta_refs_out: None,
                test_records_out: None,
                docs_samples_counts_out: None,
            },
        )?;
        if let Some(dir) = junit_dir {
            let merged_dst = dir
                .join("merged")
                .join(computed.subblock_id.slug())
                .join("nextest.xml");
            if let Some(parent) = merged_dst.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            std::fs::copy(&merge_report.merged_junit_path, &merged_dst)?;
        }
        if report.l1_promotion_allowed
            && merge_report.l1_promotion_allowed
            && !resume_audit_blocks_l1(
                audit_entries,
                head,
                &computed.subblock_id,
                &computed.content_key,
            )
        {
            let promoted_at = clamp_reused_at([merge_report.earliest_at], now);
            l1_store.record(
                key,
                &RecordInput {
                    step: T3_STEP_NAME,
                    subblock_id: &computed.subblock_id,
                    content_key: &computed.content_key,
                    host: host_fp,
                    origin: head,
                    tree,
                    at: promoted_at,
                    by: Layer::Merge,
                    policy,
                    evidence_dir: Some(merged_stage.path()),
                    side_fragments: &SideFragments::default(),
                },
            )?;
            l1_recorded = 1;
        }
    }
    Ok((l1_recorded, 1, report.fail_to_pass.len()))
}

fn resume_audit_blocks_l1(
    audit_entries: &[super::journal::ResumeAuditEntry],
    head: &str,
    subblock_id: &super::subblock_key::SubblockId,
    content_key: &super::subblock_key::ContentKey,
) -> bool {
    subblock_exec::audit_entries_block_subblock(
        audit_entries,
        head,
        T3_STEP_NAME,
        subblock_id,
        content_key,
    )
}

fn l2_journal_blocks_l1(
    l2_store: &JournalStore,
    key: &Key,
    audit_entries: &[super::journal::ResumeAuditEntry],
    jkey: &JournalKey,
    content_key: &super::subblock_key::ContentKey,
    order_seed: Option<&str>,
    now: u64,
) -> bool {
    if resume_audit_blocks_l1(audit_entries, &jkey.head, &jkey.subblock_id, content_key) {
        return true;
    }
    match l2_store.load_for_content_key(key, jkey, content_key, order_seed, now) {
        JournalLoad::Missing | JournalLoad::Stale(_) => false,
        JournalLoad::Valid(journal) => !journal.allows_l1_promotion(),
        JournalLoad::Invalid(_) => true,
    }
}

fn combine_junit_docs(runner: &str, docs: &[String]) -> Result<String> {
    if docs.len() == 1 {
        return Ok(docs[0].clone());
    }
    let attempts: Vec<junit::AttemptJunit<'_>> = docs
        .iter()
        .enumerate()
        .map(|(idx, xml)| junit::AttemptJunit {
            attempt_n: u32::try_from(idx + 1).expect("invariant: XML count fits in u32"),
            xml: xml.as_str(),
        })
        .collect();
    Ok(junit::merge_attempt_junits(runner, &attempts)?.xml)
}

struct SplitNextestPhaseJunits {
    by_crate: BTreeMap<String, Vec<String>>,
    by_binary: BTreeMap<String, Vec<String>>,
    parsed_any: bool,
    any_input_suite_failure: bool,
}

fn split_phase_nextest_xmls(
    junit_dir: Option<&Path>,
    has_crate_specs: bool,
    has_binary_specs: bool,
) -> Result<SplitNextestPhaseJunits> {
    let mut by_crate: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut by_binary: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut parsed_any = false;
    let mut any_input_suite_failure = false;
    if let Some(dir) = junit_dir {
        let by_runner = collect_fresh_junits_by_runner(dir)?;
        if let Some(nextest_files) = by_runner.get(&JournalRunner::Nextest) {
            for xml_path in nextest_files {
                let text = std::fs::read_to_string(xml_path)
                    .with_context(|| format!("reading {}", xml_path.display()))?;
                if junit::has_suite_level_failure(&text)? {
                    any_input_suite_failure = true;
                }
                if has_crate_specs {
                    for (krate, crate_xml) in junit::split_nextest_by_crate(&text)? {
                        by_crate.entry(krate).or_default().push(crate_xml);
                    }
                }
                if has_binary_specs {
                    for (binary_id, binary_xml) in junit::split_nextest_by_binary(&text)? {
                        by_binary.entry(binary_id).or_default().push(binary_xml);
                    }
                }
                parsed_any = true;
            }
        }
    }
    Ok(SplitNextestPhaseJunits {
        by_crate,
        by_binary,
        parsed_any,
        any_input_suite_failure,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "records per-crate nextest L2 journal attempts and eligible L1 cache entries"
)]
fn record_crate_nextest_phase(
    specs: &[SubblockSpec],
    ctx: &SubblockKeyContext<'_>,
    key: &Key,
    l1_store: &SubblockStore,
    l2_store: &JournalStore,
    policy: SubblockCachePolicy,
    args: &PhaseRecordArguments,
    head: &str,
    tree: &str,
    host_fp: &str,
    order_seed: Option<&str>,
    now: u64,
    junit_dir: Option<&Path>,
) -> Result<(usize, usize, usize)> {
    let mut audit_entries = super::journal::read_resume_audit(l2_store.records_dir(), key)?;
    let has_crate_specs = specs
        .iter()
        .any(|spec| matches!(nextest_target_of(spec), Some((_, None))));
    let has_binary_specs = specs
        .iter()
        .any(|spec| matches!(nextest_target_of(spec), Some((_, Some(_)))));
    let split = split_phase_nextest_xmls(junit_dir, has_crate_specs, has_binary_specs)?;

    let mut l1_recorded = 0_usize;
    let mut l2_recorded = 0_usize;
    let mut fail_to_pass = 0_usize;

    for spec in specs {
        let Some((krate, binary)) = nextest_target_of(spec) else {
            continue;
        };
        let computed = compute_subblock_key_detailed(ctx, spec)?;
        let invocation_slug = computed.subblock_id.slug();
        let matched_xmls = match binary {
            Some(bin) => {
                let binary_id = junit::nextest_binary_id(krate, bin);
                split.by_binary.get(&binary_id)
            }
            None => split.by_crate.get(krate),
        };
        if let Some(target_xmls) = matched_xmls {
            let target_xml = combine_junit_docs("nextest", target_xmls)?;
            let (l1, l2, ftp) = record_one_crate_nextest(
                &invocation_slug,
                &target_xml,
                &computed,
                key,
                l1_store,
                l2_store,
                &audit_entries,
                policy,
                args,
                head,
                tree,
                host_fp,
                order_seed,
                now,
                junit_dir,
            )?;
            if ftp > 0 {
                audit_entries = super::journal::read_resume_audit(l2_store.records_dir(), key)?;
            }
            l1_recorded += l1;
            l2_recorded += l2;
            fail_to_pass += ftp;
        } else if args.exit_status == 0
            && !args.interrupted
            && split.parsed_any
            && !split.any_input_suite_failure
        {
            let jkey = JournalKey::new(head, host_fp, T3_STEP_NAME, computed.subblock_id.clone())?;
            if l2_journal_blocks_l1(
                l2_store,
                key,
                &audit_entries,
                &jkey,
                &computed.content_key,
                order_seed,
                now,
            ) {
                continue;
            }
            let empty_stage = tempfile::tempdir().context("creating zero-test evidence dir")?;
            write_manifest_evidence_dir(empty_stage.path(), &format!("t3-{invocation_slug}"), &[])?;
            l1_store.record(
                key,
                &RecordInput {
                    step: T3_STEP_NAME,
                    subblock_id: &computed.subblock_id,
                    content_key: &computed.content_key,
                    host: host_fp,
                    origin: head,
                    tree,
                    at: now,
                    by: Layer::Merge,
                    policy,
                    evidence_dir: Some(empty_stage.path()),
                    side_fragments: &SideFragments::default(),
                },
            )?;
            l1_recorded += 1;
        }
    }

    Ok((l1_recorded, l2_recorded, fail_to_pass))
}

#[derive(Debug, PartialEq, Eq)]
enum NonCrateScope {
    WholeRunner,
    Package(Option<String>),
}

fn non_crate_scope_of(spec: &SubblockSpec) -> NonCrateScope {
    match &spec.kind {
        SubblockKind::T3Vitest { package }
        | SubblockKind::T3Playwright { package }
        | SubblockKind::T3Pytest { package } => NonCrateScope::Package(
            package
                .as_deref()
                .filter(|p| !subblock_exec::is_unowned_sentinel(p))
                .map(|p| affected::strip_runner_prefix(p).to_owned()),
        ),
        SubblockKind::Stress { member, .. } => NonCrateScope::Package(
            (!subblock_exec::is_unowned_sentinel(member))
                .then(|| affected::strip_runner_prefix(member).to_owned()),
        ),
        _ => NonCrateScope::WholeRunner,
    }
}

struct SplitRunnerJunits {
    by_runner_pkg: BTreeMap<(JournalRunner, Option<String>), Vec<String>>,
    parsed_runners: BTreeSet<JournalRunner>,
    runners_with_input_suite_failure: BTreeSet<JournalRunner>,
}

fn split_all_runner_junits(
    by_runner: &BTreeMap<JournalRunner, Vec<PathBuf>>,
    workspace: &WorkspaceMembers,
) -> Result<SplitRunnerJunits> {
    let mut by_runner_pkg: BTreeMap<(JournalRunner, Option<String>), Vec<String>> = BTreeMap::new();
    let mut parsed_runners = BTreeSet::new();
    let mut runners_with_input_suite_failure = BTreeSet::new();
    for (&jrunner, xml_paths) in by_runner {
        let Some(runner) = jrunner.to_suite_runner() else {
            continue;
        };
        for xml_path in xml_paths {
            let text = std::fs::read_to_string(xml_path)
                .with_context(|| format!("reading {}", xml_path.display()))?;
            if junit::has_suite_level_failure(&text)? {
                runners_with_input_suite_failure.insert(jrunner);
            }
            if runner == Runner::Nextest {
                for (krate, crate_xml) in junit::split_nextest_by_crate(&text)? {
                    by_runner_pkg
                        .entry((jrunner, Some(krate)))
                        .or_default()
                        .push(crate_xml);
                }
            } else {
                for (pkg, pkg_xml) in
                    subblock_exec::split_non_rust_junit_by_package(runner, &text, workspace)?
                {
                    by_runner_pkg
                        .entry((jrunner, pkg))
                        .or_default()
                        .push(pkg_xml);
                }
            }
            parsed_runners.insert(jrunner);
        }
    }
    Ok(SplitRunnerJunits {
        by_runner_pkg,
        parsed_runners,
        runners_with_input_suite_failure,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "records one staged T3 sub-block into the signed L1 SubblockStore"
)]
fn record_l1_stage_entry(
    l1_store: &SubblockStore,
    key: &Key,
    audit_entries: &[super::journal::ResumeAuditEntry],
    computed: &super::subblock_key::ComputedSubblockKey,
    host_fp: &str,
    head: &str,
    tree: &str,
    now: u64,
    policy: SubblockCachePolicy,
    runner_entries: &[(String, Vec<PathBuf>)],
) -> Result<usize> {
    if resume_audit_blocks_l1(
        audit_entries,
        head,
        &computed.subblock_id,
        &computed.content_key,
    ) {
        return Ok(0);
    }
    let stage = tempfile::tempdir().context("creating T3 phase evidence dir")?;
    write_manifest_evidence_dir(
        stage.path(),
        &format!("t3-{}", computed.subblock_id.slug()),
        runner_entries,
    )?;
    let ok = l1_store
        .record(
            key,
            &RecordInput {
                step: T3_STEP_NAME,
                subblock_id: &computed.subblock_id,
                content_key: &computed.content_key,
                host: host_fp,
                origin: head,
                tree,
                at: now,
                by: Layer::Merge,
                policy,
                evidence_dir: Some(stage.path()),
                side_fragments: &SideFragments::default(),
            },
        )
        .is_ok();
    Ok(usize::from(ok))
}

#[expect(
    clippy::too_many_arguments,
    reason = "records one non-crate deterministic T3 spec into L2 and L1 stores"
)]
fn record_non_crate_package_spec(
    runner: JournalRunner,
    pkg_xmls: Option<&Vec<String>>,
    parsed_runner: bool,
    accounting: RunnerExitAccounting,
    computed: &super::subblock_key::ComputedSubblockKey,
    key: &Key,
    l1_store: &SubblockStore,
    l2_store: &JournalStore,
    audit_entries: &[super::journal::ResumeAuditEntry],
    policy: SubblockCachePolicy,
    args: &PhaseRecordArguments,
    head: &str,
    tree: &str,
    host_fp: &str,
    order_seed: Option<&str>,
    now: u64,
    junit_dir: Option<&Path>,
) -> Result<(usize, usize, usize)> {
    let jkey = JournalKey::new(head, host_fp, T3_STEP_NAME, computed.subblock_id.clone())?;
    if let Some(docs) = pkg_xmls {
        let mut suite_level_failure = false;
        for doc in docs {
            if junit::has_suite_level_failure(doc)? {
                suite_level_failure = true;
            }
        }
        let combined_xml = combine_junit_docs(runner.as_str(), docs)?;
        let cases = junit::test_case_outcomes(runner.as_str(), &combined_xml)?;
        let pkg_failed = suite_level_failure || cases.iter().any(|c| c.ending == Ending::Failed);
        let pkg_exit = non_crate_package_exit(
            pkg_failed,
            args.phase,
            args.exit_status,
            args.interrupted,
            accounting,
        );
        let stage_dir = tempfile::tempdir().context("creating per-package JUnit stage dir")?;
        let pkg_xml_path = stage_dir.path().join(format!("{}.xml", runner.as_str()));
        std::fs::write(&pkg_xml_path, &combined_xml)?;
        let report = l2_store.record_attempt(
            key,
            &RecordAttemptInput {
                id: &jkey,
                content_key: &computed.content_key,
                tree,
                order_seed,
                runner,
                exit_status: pkg_exit,
                interrupted: args.interrupted,
                source: AttemptOutcomeSource::JunitFile(&pkg_xml_path),
                side_fragments: AttemptSideFragments::default(),
                at: now,
            },
        )?;
        let ftp = report.fail_to_pass.len();
        if !report.l1_promotion_allowed
            && let Some(dir) = junit_dir
        {
            copy_attempts_for_audit(l2_store, &jkey, dir, &computed.subblock_id.slug(), runner)?;
        }
        let l1_recorded = if pkg_exit == 0 && !args.interrupted && report.l1_promotion_allowed {
            let entries = [(runner.as_str().to_owned(), vec![pkg_xml_path])];
            let promoted_at = clamp_reused_at([report.earliest_at], now);
            record_l1_stage_entry(
                l1_store,
                key,
                audit_entries,
                computed,
                host_fp,
                head,
                tree,
                promoted_at,
                policy,
                &entries,
            )?
        } else {
            0
        };
        return Ok((l1_recorded, 1, ftp));
    }
    if args.exit_status == 0
        && !args.interrupted
        && parsed_runner
        && !accounting.runner_has_any_failure
        && !l2_journal_blocks_l1(
            l2_store,
            key,
            audit_entries,
            &jkey,
            &computed.content_key,
            order_seed,
            now,
        )
    {
        let l1 = record_l1_stage_entry(
            l1_store,
            key,
            audit_entries,
            computed,
            host_fp,
            head,
            tree,
            now,
            policy,
            &[],
        )?;
        return Ok((l1, 0, 0));
    }
    Ok((0, 0, 0))
}

fn prepare_runner_attempt_xml(
    runner: JournalRunner,
    runner_xmls: &[PathBuf],
) -> Result<(bool, PathBuf, Option<tempfile::TempDir>)> {
    let mut docs = Vec::with_capacity(runner_xmls.len());
    let mut any_xml_failure = false;
    for xml_path in runner_xmls {
        let text = std::fs::read_to_string(xml_path)
            .with_context(|| format!("reading {}", xml_path.display()))?;
        let cases = junit::test_case_outcomes(runner.as_str(), &text)?;
        if junit::has_suite_level_failure(&text)?
            || cases.iter().any(|c| c.ending == Ending::Failed)
        {
            any_xml_failure = true;
        }
        docs.push(text);
    }
    if runner_xmls.len() == 1 {
        Ok((any_xml_failure, runner_xmls[0].clone(), None))
    } else {
        let combined = combine_junit_docs(runner.as_str(), &docs)?;
        let dir = tempfile::tempdir().context("creating combined runner JUnit dir")?;
        let path = dir.path().join(format!("{}.xml", runner.as_str()));
        std::fs::write(&path, &combined)?;
        Ok((any_xml_failure, path, Some(dir)))
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "records one whole-runner deterministic T3 spec into L2 and L1 stores"
)]
fn record_whole_runner_spec(
    matching_runner: Option<JournalRunner>,
    runner_xmls: Vec<PathBuf>,
    computed: &super::subblock_key::ComputedSubblockKey,
    key: &Key,
    l1_store: &SubblockStore,
    l2_store: &JournalStore,
    audit_entries: &[super::journal::ResumeAuditEntry],
    policy: SubblockCachePolicy,
    args: &PhaseRecordArguments,
    head: &str,
    tree: &str,
    host_fp: &str,
    order_seed: Option<&str>,
    now: u64,
    junit_dir: Option<&Path>,
) -> Result<(usize, usize, usize)> {
    let mut allow_l1 = args.exit_status == 0 && !args.interrupted;
    let mut l2_count = 0_usize;
    let mut ftp_count = 0_usize;
    let mut promoted_at = now;
    if let Some(runner) = matching_runner
        && !runner_xmls.is_empty()
    {
        let jkey = JournalKey::new(head, host_fp, T3_STEP_NAME, computed.subblock_id.clone())?;
        let (any_xml_failure, attempt_xml_path, _combined_guard) =
            prepare_runner_attempt_xml(runner, &runner_xmls)?;
        if any_xml_failure {
            allow_l1 = false;
        }
        let attempt_exit = if any_xml_failure && args.exit_status == 0 {
            1
        } else {
            args.exit_status
        };
        let report = l2_store.record_attempt(
            key,
            &RecordAttemptInput {
                id: &jkey,
                content_key: &computed.content_key,
                tree,
                order_seed,
                runner,
                exit_status: attempt_exit,
                interrupted: args.interrupted,
                source: AttemptOutcomeSource::JunitFile(&attempt_xml_path),
                side_fragments: AttemptSideFragments::default(),
                at: now,
            },
        )?;
        l2_count = 1;
        ftp_count = report.fail_to_pass.len();
        promoted_at = clamp_reused_at([report.earliest_at], now);
        if !report.l1_promotion_allowed {
            allow_l1 = false;
            if let Some(dir) = junit_dir {
                copy_attempts_for_audit(
                    l2_store,
                    &jkey,
                    dir,
                    &computed.subblock_id.slug(),
                    runner,
                )?;
            }
        }
    } else if allow_l1 {
        let jkey = JournalKey::new(head, host_fp, T3_STEP_NAME, computed.subblock_id.clone())?;
        if l2_journal_blocks_l1(
            l2_store,
            key,
            audit_entries,
            &jkey,
            &computed.content_key,
            order_seed,
            now,
        ) {
            allow_l1 = false;
        }
    }
    let l1_count = if allow_l1 {
        let runner_entries: Vec<(String, Vec<PathBuf>)> = match matching_runner {
            Some(runner) if !runner_xmls.is_empty() => {
                vec![(runner.as_str().to_owned(), runner_xmls)]
            }
            _ => Vec::new(),
        };
        record_l1_stage_entry(
            l1_store,
            key,
            audit_entries,
            computed,
            host_fp,
            head,
            tree,
            promoted_at,
            policy,
            &runner_entries,
        )?
    } else {
        0
    };
    Ok((l1_count, l2_count, ftp_count))
}

/// For each runner with package-scoped specs, computes per-runner exit
/// accounting (`exit_one_explained`, `runner_has_unowned_failure`,
/// `runner_has_any_failure`) (`X-01` / `X-02`).
fn compute_runner_exit_accounting(
    specs: &[SubblockSpec],
    split: &SplitRunnerJunits,
) -> Result<BTreeMap<JournalRunner, RunnerExitAccounting>> {
    let mut listed_concrete_by_runner: BTreeMap<JournalRunner, BTreeSet<String>> = BTreeMap::new();
    for spec in specs {
        if let (NonCrateScope::Package(Some(pkg)), Some(runner)) =
            (non_crate_scope_of(spec), journal_runner_of(spec))
        {
            listed_concrete_by_runner
                .entry(runner)
                .or_default()
                .insert(pkg);
        }
    }
    let mut accounting = BTreeMap::new();
    for &runner in &split.parsed_runners {
        let mut concrete_listed_failed = false;
        let mut unowned_failed = false;
        let listed = listed_concrete_by_runner.get(&runner);
        for ((r, pkg_opt), docs) in &split.by_runner_pkg {
            if *r != runner {
                continue;
            }
            let mut doc_failed = false;
            for doc in docs {
                if junit::has_suite_level_failure(doc)?
                    || junit::test_case_outcomes(runner.as_str(), doc)?
                        .iter()
                        .any(|c| c.ending == Ending::Failed)
                {
                    doc_failed = true;
                    break;
                }
            }
            if doc_failed {
                match pkg_opt.as_deref() {
                    Some(pkg) if listed.is_some_and(|set| set.contains(pkg)) => {
                        concrete_listed_failed = true;
                    }
                    _ => {
                        unowned_failed = true;
                    }
                }
            }
        }
        let any_input_suite_failure = split.runners_with_input_suite_failure.contains(&runner);
        if any_input_suite_failure && !concrete_listed_failed {
            unowned_failed = true;
        }
        accounting.insert(
            runner,
            RunnerExitAccounting {
                exit_one_explained: concrete_listed_failed && !unowned_failed,
                runner_has_unowned_failure: unowned_failed,
                runner_has_any_failure: concrete_listed_failed
                    || unowned_failed
                    || any_input_suite_failure,
            },
        );
    }
    Ok(accounting)
}

#[expect(
    clippy::too_many_arguments,
    reason = "records non-crate deterministic T3 phase attempts into L2 and L1 stores"
)]
fn record_non_crate_phase(
    specs: &[SubblockSpec],
    ctx: &SubblockKeyContext<'_>,
    key: &Key,
    l1_store: &SubblockStore,
    l2_store: &JournalStore,
    policy: SubblockCachePolicy,
    args: &PhaseRecordArguments,
    head: &str,
    tree: &str,
    host_fp: &str,
    order_seed: Option<&str>,
    now: u64,
    junit_dir: Option<&Path>,
) -> Result<(usize, usize, usize)> {
    let mut audit_entries = super::journal::read_resume_audit(l2_store.records_dir(), key)?;
    let by_runner = match junit_dir {
        Some(dir) => collect_fresh_junits_by_runner(dir)?,
        None => BTreeMap::new(),
    };
    let needs_split = specs
        .iter()
        .any(|s| matches!(non_crate_scope_of(s), NonCrateScope::Package(_)));
    let split_junits = if needs_split {
        Some(split_all_runner_junits(&by_runner, ctx.workspace)?)
    } else {
        None
    };
    let runner_exit_accounting = match split_junits.as_ref() {
        Some(split) => compute_runner_exit_accounting(specs, split)?,
        None => BTreeMap::new(),
    };

    let mut l1_count = 0_usize;
    let mut l2_count = 0_usize;
    let mut ftp_count = 0_usize;

    for spec in specs {
        let computed = compute_subblock_key_detailed(ctx, spec)?;
        let matching_runner = journal_runner_of(spec);
        let (l1, l2, ftp) = if let (NonCrateScope::Package(package), Some(runner), Some(split)) = (
            non_crate_scope_of(spec),
            matching_runner,
            split_junits.as_ref(),
        ) {
            let pkg_xmls = split.by_runner_pkg.get(&(runner, package));
            let parsed_runner = split.parsed_runners.contains(&runner);
            let accounting = runner_exit_accounting
                .get(&runner)
                .copied()
                .unwrap_or_default();
            record_non_crate_package_spec(
                runner,
                pkg_xmls,
                parsed_runner,
                accounting,
                &computed,
                key,
                l1_store,
                l2_store,
                &audit_entries,
                policy,
                args,
                head,
                tree,
                host_fp,
                order_seed,
                now,
                junit_dir,
            )?
        } else {
            let runner_xmls = matching_runner
                .and_then(|r| by_runner.get(&r))
                .cloned()
                .unwrap_or_default();
            record_whole_runner_spec(
                matching_runner,
                runner_xmls,
                &computed,
                key,
                l1_store,
                l2_store,
                &audit_entries,
                policy,
                args,
                head,
                tree,
                host_fp,
                order_seed,
                now,
                junit_dir,
            )?
        };
        if ftp > 0 {
            audit_entries = super::journal::read_resume_audit(l2_store.records_dir(), key)?;
        }
        l1_count += l1;
        l2_count += l2;
        ftp_count += ftp;
    }
    Ok((l1_count, l2_count, ftp_count))
}

fn run_phase_record(args: &PhaseRecordArguments, environment: &Environment) -> Result<ExitCode> {
    let root = environment.root.as_path();
    let no_resume = no_resume_enabled(args.no_resume, environment);
    if no_resume {
        output::line(
            "recorded=false\nl1_recorded=0\nl2_recorded=0\nfail_to_pass=0\nreason=--no-resume / GOODFETCH_GATE_NO_RESUME disables L1+L2 recording",
        );
        return Ok(ExitCode::SUCCESS);
    }
    let Some((head, tree)) = resolve_clean_head_and_tree(root, args.head.as_deref())? else {
        output::line(
            "recorded=false\nl1_recorded=0\nl2_recorded=0\nfail_to_pass=0\nreason=working tree has uncommitted changes",
        );
        return Ok(ExitCode::SUCCESS);
    };

    let records = environment.path(&args.records);
    let key = super::resolve_key(environment, args.key.as_deref(), true)?;
    let host_fp = resolve_host_fingerprint(environment, args.host.as_deref(), &args.environment)?;
    let now = args.now.unwrap_or_else(current_unix_secs);
    let order_seed = resolve_order_seed(args.order_seed.as_deref(), environment);
    let target_dir = args.target_dir.as_deref().map(|p| environment.path(p));
    let junit_dir = args.junit_dir.as_deref().map(|p| environment.path(p));

    let inputs = build_subblock_context_inputs(
        root,
        &environment.cargo,
        &records,
        &tree,
        args.phase,
        target_dir.as_deref(),
    )?;
    let ctx = inputs.as_context(root, &head, &tree, &host_fp, order_seed.as_deref());

    let crates_filter: Option<BTreeSet<String>> = args.crates.as_deref().and_then(|raw| {
        let set: BTreeSet<String> = raw.split_whitespace().map(str::to_owned).collect();
        (!set.is_empty()).then_some(set)
    });
    let targets_filter: Option<BTreeSet<String>> = args.targets.as_deref().and_then(|raw| {
        let set: BTreeSet<String> = raw.split_whitespace().map(str::to_owned).collect();
        (!set.is_empty()).then_some(set)
    });
    let stress_base_oid = if args.phase == DeterministicPhase::HeavyStress {
        Some(resolve_stress_base_oid(root, args.stress_base.as_deref())?)
    } else {
        None
    };
    let specs = t3_subblock_specs(
        args.phase,
        &inputs.workspace,
        stress_base_oid.as_deref(),
        crates_filter.as_ref(),
        targets_filter.as_ref(),
    );
    let l1_store = SubblockStore::new(records.clone());
    let l2_store = JournalStore::new(records);
    let policy = SubblockCachePolicy::from_flags(Layer::Merge, (false, no_resume), (false, false));

    let (l1_recorded, l2_recorded, fail_to_pass) = if args.phase.is_crate_nextest() {
        record_crate_nextest_phase(
            &specs,
            &ctx,
            &key,
            &l1_store,
            &l2_store,
            policy,
            args,
            &head,
            &tree,
            &host_fp,
            order_seed.as_deref(),
            now,
            junit_dir.as_deref(),
        )?
    } else {
        record_non_crate_phase(
            &specs,
            &ctx,
            &key,
            &l1_store,
            &l2_store,
            policy,
            args,
            &head,
            &tree,
            &host_fp,
            order_seed.as_deref(),
            now,
            junit_dir.as_deref(),
        )?
    };

    output::line(&format!(
        "recorded=true\nl1_recorded={l1_recorded}\nl2_recorded={l2_recorded}\nfail_to_pass={fail_to_pass}"
    ));
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::results::{LocalGateStatus, LocalIngest, ingest_local};
    use crate::scan::scan_local;
    use rstest::rstest;

    #[test]
    fn build_nextest_exclude_expr_formats_and_escapes_binary_and_test_pairs() {
        let passed = BTreeSet::from([
            "crate-a::it mod1::t1".to_owned(),
            "crate-a::it mod2::t2".to_owned(),
        ]);
        let expr = build_nextest_exclude_expr(&passed).expect("valid filterset");
        assert_eq!(
            expr,
            "not ((binary_id(=crate-a::it) & test(=mod1::t1)) | (binary_id(=crate-a::it) & test(=mod2::t2)))"
        );
        assert!(build_nextest_exclude_expr(&BTreeSet::new()).is_none());

        let with_meta = BTreeSet::from(["crate-a::it mod::case(1)|b".to_owned()]);
        let escaped = build_nextest_exclude_expr(&with_meta).expect("escaped filterset");
        assert_eq!(
            escaped,
            r"not ((binary_id(=crate-a::it) & test(=mod::case\(1\)\|b)))"
        );

        let invalid = BTreeSet::from(["crate-a::it bad\nid".to_owned()]);
        assert!(build_nextest_exclude_expr(&invalid).is_none());
    }

    #[test]
    fn runner_of_junit_filename_ignores_reused_audit_and_merged_files() {
        assert_eq!(
            runner_of_junit_filename("nextest-t3.xml"),
            Some(JournalRunner::Nextest)
        );
        assert_eq!(
            runner_of_junit_filename("vitest.xml"),
            Some(JournalRunner::Vitest)
        );
        assert_eq!(
            runner_of_junit_filename("playwright-docs.xml"),
            Some(JournalRunner::Playwright)
        );
        assert_eq!(
            runner_of_junit_filename("pytest-unit.xml"),
            Some(JournalRunner::Pytest)
        );
        assert_eq!(
            runner_of_junit_filename("reused/t3_nextest/nextest.xml"),
            None
        );
        assert_eq!(
            runner_of_junit_filename("raw-attempts/t3_visual/playwright-attempt-1.xml"),
            None
        );
        assert_eq!(
            runner_of_junit_filename("merged/t3_nextest/nextest.xml"),
            None
        );
        assert_eq!(
            runner_of_junit_filename("reused-t3_nextest--nextest.xml"),
            None
        );
        assert_eq!(runner_of_junit_filename("audit-crate-attempt-1.xml"), None);
        assert_eq!(runner_of_junit_filename("merged-crate.xml"), None);
    }

    #[test]
    fn raw_audit_junits_for_t3_visual_attribute_to_playwright_and_flag_flake() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src_dir = dir.path().join("attempts");
        let dest_dir = dir.path().join("t3-junit");
        let store_dir = dir.path().join("results-store");
        std::fs::create_dir_all(&src_dir).expect("create attempts dir");

        let attempt1 = src_dir.join("attempt-1.xml");
        let attempt2 = src_dir.join("attempt-2.xml");
        std::fs::write(
            &attempt1,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="1" failures="1">
  <testsuite name="visual/docs.spec.ts" tests="1" failures="1">
    <testcase classname="visual/docs.spec.ts" name="renders hero snapshot" time="0.42">
      <failure message="diff">pixel mismatch</failure>
    </testcase>
  </testsuite>
</testsuites>
"#,
        )
        .expect("write attempt-1");
        std::fs::write(
            &attempt2,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="1" failures="0">
  <testsuite name="visual/docs.spec.ts" tests="1" failures="0">
    <testcase classname="visual/docs.spec.ts" name="renders hero snapshot" time="0.39"/>
  </testsuite>
</testsuites>
"#,
        )
        .expect("write attempt-2");

        let copied = copy_raw_audit_junits(
            &[attempt1, attempt2],
            &dest_dir,
            "t3_visual",
            JournalRunner::Playwright,
        )
        .expect("copy raw audit junits");
        assert_eq!(copied, 2);

        let copied_1 = dest_dir.join("raw-attempts/t3_visual/playwright-attempt-1.xml");
        let copied_2 = dest_dir.join("raw-attempts/t3_visual/playwright-attempt-2.xml");
        assert!(copied_1.is_file());
        assert!(copied_2.is_file());
        assert_eq!(junit::infer_runner(&copied_1), "playwright");
        assert_eq!(junit::infer_runner(&copied_2), "playwright");

        let ingest_report = ingest_local(&LocalIngest {
            root: dir.path(),
            store: store_dir.clone(),
            form: "t3".to_owned(),
            suite: Some("t3".to_owned()),
            tier: "T3".to_owned(),
            status: LocalGateStatus::Pass,
            commit: Some("1111111111111111111111111111111111111111".to_owned()),
            tree: Some("2222222222222222222222222222222222222222".to_owned()),
            branch: Some("main".to_owned()),
            order_seed: None,
            entropy_seed: None,
            junit_paths: vec![dest_dir],
        })
        .expect("ingest_local");
        assert_eq!(ingest_report.files_ingested, 2);
        assert_eq!(ingest_report.test_runs_ingested, 2);

        let scan_report = scan_local(
            &store_dir,
            None,
            crate::scan::ScanWindow::current_two_months(),
        )
        .expect("scan_local");
        assert_eq!(
            scan_report.flaky.len(),
            1,
            "T3Visual FAIL -> PASS must be flagged as flaky: {scan_report:?}"
        );
        let flake = &scan_report.flaky[0];
        assert_eq!(flake.runner, "playwright");
        assert!(flake.passes >= 1 && flake.failures >= 1);
    }

    #[test]
    fn record_green_disjoint_cores_preserves_quiet_window_debt_and_last_green_commit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_path = dir.path().join(STATE_FILE_NAME);

        let initial = record_green(
            &state_path,
            "1111111111111111111111111111111111111111",
            T3Mode::QuietWindow,
            Some(FuzzTier::Quick),
            "2026-12-01T00:00:00Z",
            10,
        )
        .expect("initial quiet-window green");
        assert_eq!(initial.merges, 0);
        assert_eq!(initial.fuzz_merges, 0);

        let after_merge = record_merge(&state_path, 10).expect("merge 1");
        assert_eq!(after_merge.merges, 1);
        assert_eq!(after_merge.fuzz_merges, 1);

        // DisjointCores must NOT reset quiet-window last_green_commit or merges_since_last_green,
        // while still resetting fuzz debt when fuzz ran.
        let disjoint = record_green(
            &state_path,
            "2222222222222222222222222222222222222222",
            T3Mode::DisjointCores,
            Some(FuzzTier::Quick),
            "2026-12-02T00:00:00Z",
            10,
        )
        .expect("disjoint-cores green");
        assert_eq!(
            disjoint.last_green_commit.as_deref(),
            Some("1111111111111111111111111111111111111111")
        );
        assert_eq!(disjoint.merges, 1);
        assert_eq!(disjoint.fuzz_merges, 0);
        assert_eq!(
            disjoint.last_green_fuzz_commit.as_deref(),
            Some("2222222222222222222222222222222222222222")
        );
    }

    #[test]
    fn record_fuzz_green_updates_fuzz_debt_without_touching_overall_t3_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_path = dir.path().join(STATE_FILE_NAME);

        let initial = record_green(
            &state_path,
            "1111111111111111111111111111111111111111",
            T3Mode::QuietWindow,
            Some(FuzzTier::Quick),
            "2026-12-01T00:00:00Z",
            10,
        )
        .expect("initial quiet-window green");
        assert_eq!(initial.merges, 0);
        assert_eq!(initial.fuzz_merges, 0);

        let _ = record_merge(&state_path, 10).expect("merge 1");
        let after_merges = record_merge(&state_path, 10).expect("merge 2");
        assert_eq!(after_merges.merges, 2);
        assert_eq!(after_merges.fuzz_merges, 2);

        let fuzz_only = record_fuzz_green(
            &state_path,
            "3333333333333333333333333333333333333333",
            FuzzTier::Deep,
            "2026-12-03T00:00:00Z",
            10,
        )
        .expect("record fuzz green");
        assert_eq!(
            fuzz_only.last_green_commit.as_deref(),
            Some("1111111111111111111111111111111111111111")
        );
        assert_eq!(fuzz_only.merges, 2);
        assert_eq!(
            fuzz_only.last_green_fuzz_commit.as_deref(),
            Some("3333333333333333333333333333333333333333")
        );
        assert_eq!(fuzz_only.last_green_fuzz_tier, Some(FuzzTier::Deep));
        assert_eq!(fuzz_only.fuzz_merges, 0);

        let persisted = load_state(&state_path).expect("reload state");
        assert_eq!(
            persisted.last_green_at.as_deref(),
            Some("2026-12-01T00:00:00Z")
        );
        assert_eq!(persisted.last_mode.as_deref(), Some("quiet-window"));
        assert_eq!(
            persisted.last_green_fuzz_at.as_deref(),
            Some("2026-12-03T00:00:00Z")
        );
    }

    #[test]
    fn record_green_cli_fuzz_only_rejects_off_and_replay_and_preserves_t3_debt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        let (c1, c2) = init_clean_git_repo(&repo);
        let records = dir.path().join("records");
        let state_path = state_path_in(&records);
        let mut env = Environment::of(&[]);
        env.root = repo;
        let _ = record_green(
            &state_path,
            &c1,
            T3Mode::QuietWindow,
            None,
            "2026-12-01T00:00:00Z",
            10,
        )
        .expect("seed state");
        let _ = record_merge(&state_path, 10).expect("merge 1");

        for invalid_mode in [FuzzMode::Off, FuzzMode::Replay] {
            let err = run(
                Command::RecordFuzzGreen {
                    records: records.clone(),
                    commit: c2.clone(),
                    fuzz_mode: invalid_mode,
                    now: Some("2026-12-04T00:00:00Z".to_owned()),
                    threshold: 10,
                },
                &env,
            )
            .expect_err("record-fuzz-green must reject off/replay");
            assert!(
                err.to_string().contains("record-fuzz-green"),
                "unexpected error: {err}"
            );
        }

        let code = run(
            Command::RecordFuzzGreen {
                records: records.clone(),
                commit: c2.clone(),
                fuzz_mode: FuzzMode::Quick,
                now: Some("2026-12-04T00:00:00Z".to_owned()),
                threshold: 10,
            },
            &env,
        )
        .expect("record-fuzz-green quick should succeed");
        assert_eq!(code, ExitCode::SUCCESS);

        let state = load_state(&state_path).expect("load state");
        assert_eq!(state.last_green_commit.as_deref(), Some(c1.as_str()));
        assert_eq!(state.merges_since_last_green, 1);
        assert_eq!(state.last_green_fuzz_commit.as_deref(), Some(c2.as_str()));
        assert_eq!(state.last_green_fuzz_tier, Some(FuzzTier::Quick));
        assert_eq!(state.merges_since_last_green_fuzz, 0);
    }

    #[test]
    fn t3_non_crate_scope_strips_runner_prefixes_for_dual_manifest_packages() {
        let vitest_spec = t3_base_spec(
            SubblockKind::T3Vitest {
                package: Some("ts:adapters/collie/langchain".to_owned()),
            },
            None,
        );
        assert_eq!(
            non_crate_scope_of(&vitest_spec),
            NonCrateScope::Package(Some("adapters/collie/langchain".to_owned()))
        );

        let playwright_spec = t3_base_spec(
            SubblockKind::T3Playwright {
                package: Some("playwright:website".to_owned()),
            },
            None,
        );
        assert_eq!(
            non_crate_scope_of(&playwright_spec),
            NonCrateScope::Package(Some("website".to_owned()))
        );

        let pytest_spec = t3_base_spec(
            SubblockKind::T3Pytest {
                package: Some("pytest:adapters/collie/langchain".to_owned()),
            },
            None,
        );
        assert_eq!(
            non_crate_scope_of(&pytest_spec),
            NonCrateScope::Package(Some("adapters/collie/langchain".to_owned()))
        );

        let stress_spec = t3_base_spec(
            SubblockKind::Stress {
                tier: StressTier::T3,
                runner: Runner::Pytest,
                member: "pytest:adapters/collie/langchain".to_owned(),
                selected_tests: Vec::new(),
            },
            None,
        );
        assert_eq!(
            non_crate_scope_of(&stress_spec),
            NonCrateScope::Package(Some("adapters/collie/langchain".to_owned()))
        );

        let unowned_spec = t3_base_spec(SubblockKind::T3Vitest { package: None }, None);
        assert_eq!(
            non_crate_scope_of(&unowned_spec),
            NonCrateScope::Package(None)
        );
    }

    #[test]
    fn t3_exit_status_guards_block_l1_promotion_on_crash_timeout_and_heavy_stress_failure() {
        // Nextest crate exit: 0 ONLY on clean pass (phase exit 0 or normal test failure 100).
        assert_eq!(nextest_crate_exit(false, 0, false), 0);
        assert_eq!(nextest_crate_exit(false, 100, false), 0);
        assert_eq!(nextest_crate_exit(true, 100, false), 100);
        assert_eq!(nextest_crate_exit(false, 0, true), 143);
        assert_eq!(nextest_crate_exit(false, 101, false), 101);
        assert_eq!(nextest_crate_exit(false, 124, false), 124);
        assert_eq!(nextest_crate_exit(false, 137, false), 137);
        assert_eq!(nextest_crate_exit(false, 1, false), 1);

        // Non-crate package exit: strict allowlist (0 with zero ::unowned
        // failures, or 1 on non-HeavyStress ONLY when explained by a concrete
        // listed package failure with zero ::unowned failures) so pytest
        // 2/3/4/5, panic 101, timeout 124/125, shell 126/127, signals >=128,
        // interruption, unexplained exit 1, exit 0 with ::unowned failure, and
        // any HeavyStress non-zero never promote to L1.
        let clean = RunnerExitAccounting::default();
        let explained = RunnerExitAccounting {
            exit_one_explained: true,
            runner_has_unowned_failure: false,
            runner_has_any_failure: true,
        };
        let unowned_fail = RunnerExitAccounting {
            exit_one_explained: false,
            runner_has_unowned_failure: true,
            runner_has_any_failure: true,
        };
        assert_eq!(
            non_crate_package_exit(false, DeterministicPhase::TsPython, 0, false, clean),
            0
        );
        assert_eq!(
            non_crate_package_exit(false, DeterministicPhase::TsPython, 1, false, explained),
            0
        );
        assert_eq!(
            non_crate_package_exit(false, DeterministicPhase::TsPython, 1, false, clean),
            1,
            "unexplained TsPython exit=1 (e.g. ::unowned failure) must block L1 promotion"
        );
        assert_eq!(
            non_crate_package_exit(false, DeterministicPhase::TsPython, 0, false, unowned_fail),
            1,
            "TsPython exit=0 with ::unowned failure must return 1 instead of 0"
        );
        assert_eq!(
            non_crate_package_exit(true, DeterministicPhase::TsPython, 1, false, explained),
            1
        );
        assert_eq!(
            non_crate_package_exit(false, DeterministicPhase::TsPython, 0, true, explained),
            143
        );
        for blocked in [2, 3, 4, 5, 101, 124, 125, 126, 127, 128, 137] {
            assert_eq!(
                non_crate_package_exit(
                    false,
                    DeterministicPhase::TsPython,
                    blocked,
                    false,
                    explained
                ),
                blocked,
                "expected TsPython phase_exit={blocked} to block L1 promotion"
            );
        }
        assert_eq!(
            non_crate_package_exit(false, DeterministicPhase::HeavyStress, 1, false, explained),
            1
        );
        assert_eq!(
            non_crate_package_exit(
                false,
                DeterministicPhase::HeavyStress,
                100,
                false,
                explained
            ),
            100
        );
        assert_eq!(
            non_crate_package_exit(false, DeterministicPhase::HeavyStress, 0, false, clean),
            0
        );
        assert_eq!(
            non_crate_package_exit(
                false,
                DeterministicPhase::HeavyStress,
                0,
                false,
                unowned_fail
            ),
            1
        );
    }

    #[test]
    fn t3_plan_phase_subblocks_cleans_stale_reused_junits_for_non_crate_run_only() {
        let spec_a = t3_base_spec(
            SubblockKind::T3Vitest {
                package: Some("pkg-a".to_owned()),
            },
            None,
        );
        let spec_b = t3_base_spec(
            SubblockKind::T3Vitest {
                package: Some("pkg-b".to_owned()),
            },
            None,
        );
        let spec_c = t3_base_spec(
            SubblockKind::T3Vitest {
                package: Some("pkg-c".to_owned()),
            },
            None,
        );
        let specs = [spec_a, spec_b, spec_c];

        // Non-crate phase with partial miss -> stops restoring after miss, deletes `reused/`, zeros count.
        let dir_run = tempfile::tempdir().expect("tempdir");
        let mut restore_seen = Vec::new();
        let (action, totals) = plan_phase_subblocks_with(
            &specs,
            DeterministicPhase::TsPython,
            Some(dir_run.path()),
            |spec, restore_dir, totals| {
                restore_seen.push(restore_dir.is_some());
                match &spec.kind {
                    SubblockKind::T3Vitest { package: Some(p) } if p == "pkg-b" => {
                        totals.missing += 1;
                    }
                    _ => {
                        if let Some(dest) = restore_dir {
                            let target = dest.join("reused").join("sub");
                            std::fs::create_dir_all(&target)?;
                            std::fs::write(target.join("vitest.xml"), "<testsuites/>")?;
                            totals.restored_junit_files += 1;
                        }
                        totals.reused += 1;
                    }
                }
                Ok(())
            },
        )
        .expect("plan non-crate run");
        assert_eq!(action, "run");
        assert_eq!(restore_seen, vec![true, true, false]);
        assert_eq!(totals.reused, 2);
        assert_eq!(totals.missing, 1);
        assert_eq!(totals.restored_junit_files, 0);
        assert!(!dir_run.path().join("reused").exists());

        // Non-crate phase with full reuse -> keeps `reused/` and restored count.
        let dir_reuse = tempfile::tempdir().expect("tempdir");
        let (action, totals) = plan_phase_subblocks_with(
            &specs[..1],
            DeterministicPhase::TsPython,
            Some(dir_reuse.path()),
            |_spec, restore_dir, totals| {
                let dest = restore_dir.expect("restore_dir present");
                let target = dest.join("reused").join("sub");
                std::fs::create_dir_all(&target)?;
                std::fs::write(target.join("vitest.xml"), "<testsuites/>")?;
                totals.restored_junit_files += 1;
                totals.reused += 1;
                Ok(())
            },
        )
        .expect("plan non-crate reuse");
        assert_eq!(action, "reuse");
        assert_eq!(totals.restored_junit_files, 1);
        assert!(dir_reuse.path().join("reused/sub/vitest.xml").is_file());

        // Crate nextest phase (`NextestT3`) with partial miss -> keeps `reused/` and restores subsequent hits.
        let dir_nextest = tempfile::tempdir().expect("tempdir");
        let mut nextest_restore_seen = Vec::new();
        let (action, totals) = plan_phase_subblocks_with(
            &specs,
            DeterministicPhase::NextestT3,
            Some(dir_nextest.path()),
            |spec, restore_dir, totals| {
                nextest_restore_seen.push(restore_dir.is_some());
                match &spec.kind {
                    SubblockKind::T3Vitest { package: Some(p) } if p == "pkg-b" => {
                        totals.missing += 1;
                    }
                    _ => {
                        let dest = restore_dir.expect("nextest always restores");
                        let target = dest.join("reused").join("sub");
                        std::fs::create_dir_all(&target)?;
                        std::fs::write(target.join("nextest.xml"), "<testsuites/>")?;
                        totals.restored_junit_files += 1;
                        totals.reused += 1;
                    }
                }
                Ok(())
            },
        )
        .expect("plan nextest partial run");
        assert_eq!(action, "run");
        assert_eq!(nextest_restore_seen, vec![true, true, true]);
        assert_eq!(totals.restored_junit_files, 2);
        assert!(dir_nextest.path().join("reused/sub/nextest.xml").is_file());
    }

    fn test_phase_record_args(
        records: &Path,
        junit_dir: &Path,
        head: &str,
        host_fp: &str,
        exit_status: i32,
    ) -> PhaseRecordArguments {
        PhaseRecordArguments {
            records: records.to_path_buf(),
            key: None,
            head: Some(head.to_owned()),
            phase: DeterministicPhase::TsPython,
            exit_status,
            interrupted: false,
            host: Some(host_fp.to_owned()),
            environment: String::new(),
            target_dir: None,
            order_seed: None,
            stress_base: None,
            crates: None,
            targets: None,
            now: Some(1_800_000_000),
            no_resume: false,
            junit_dir: Some(junit_dir.to_path_buf()),
        }
    }

    #[test]
    fn empty_failure_testsuite_blocks_l1_promotion_and_records_failed_l2_attempt() {
        use crate::gate::subblock_key::{ComputedSubblockKey, ContentKey, SubblockId};

        let dir = tempfile::tempdir().expect("tempdir");
        let records = dir.path().join("records");
        let junit_dir = dir.path().join("junit");
        std::fs::create_dir_all(&junit_dir).expect("create junit dir");
        let key =
            Key::new(b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_vec());
        let l1_store = SubblockStore::new(records.clone());
        let l2_store = JournalStore::new(records.clone());
        let policy = SubblockCachePolicy::standard(Layer::Merge);
        let head = "1111111111111111111111111111111111111111";
        let tree = "2222222222222222222222222222222222222222";
        let host_fp = "3333333333333333333333333333333333333333333333333333333333333333";
        let computed = ComputedSubblockKey {
            subblock_id: SubblockId::parse("t3-pytest::unowned").expect("subblock id"),
            content_key: ContentKey::parse(
                "4444444444444444444444444444444444444444444444444444444444444444",
            )
            .expect("content key"),
            pinned_to_tree: false,
            pin_reason: None,
        };
        let fail_args = test_phase_record_args(&records, &junit_dir, head, host_fp, 1);
        let empty_fail_xml = concat!(
            r#"<?xml version="1.0" encoding="utf-8"?>"#,
            "\n<testsuites name=\"pytest tests\">\n",
            r#"  <testsuite name="pytest" errors="0" failures="1" skipped="0" tests="0" time="0.0"></testsuite>"#,
            "\n</testsuites>\n",
        )
        .to_owned();
        let docs = vec![empty_fail_xml.clone()];

        let (l1_recorded, l2_recorded, ftp) = record_non_crate_package_spec(
            JournalRunner::Pytest,
            Some(&docs),
            true,
            RunnerExitAccounting::default(),
            &computed,
            &key,
            &l1_store,
            &l2_store,
            &[],
            policy,
            &fail_args,
            head,
            tree,
            host_fp,
            None,
            1_800_000_000,
            Some(&junit_dir),
        )
        .expect("record empty failure testsuite");
        assert_eq!(l1_recorded, 0);
        assert_eq!(l2_recorded, 1);
        assert_eq!(ftp, 0);

        let jkey = JournalKey::new(head, host_fp, T3_STEP_NAME, computed.subblock_id.clone())
            .expect("jkey");
        let journal = l2_store.read_strict(&key, &jkey).expect("journal recorded");
        assert_eq!(journal.attempts.len(), 1);
        assert_eq!(journal.attempts[0].exit_status, 1);
        assert!(!journal.allows_l1_promotion());

        // Subsequent clean run with `pkg_xmls = None` must still be blocked by L2 journal.
        let clean_args = test_phase_record_args(&records, &junit_dir, head, host_fp, 0);
        let (l1_after, _, _) = record_non_crate_package_spec(
            JournalRunner::Pytest,
            None,
            true,
            RunnerExitAccounting::default(),
            &computed,
            &key,
            &l1_store,
            &l2_store,
            &[],
            policy,
            &clean_args,
            head,
            tree,
            host_fp,
            None,
            1_800_000_100,
            Some(&junit_dir),
        )
        .expect("subsequent clean pass");
        assert_eq!(l1_after, 0);
    }

    #[test]
    fn multi_doc_empty_failure_testsuite_blocks_l1_promotion() {
        use crate::gate::subblock_key::{ComputedSubblockKey, ContentKey, SubblockId};

        let dir = tempfile::tempdir().expect("tempdir");
        let records = dir.path().join("records");
        let junit_dir = dir.path().join("junit");
        std::fs::create_dir_all(&junit_dir).expect("create junit dir");
        let key =
            Key::new(b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_vec());
        let l1_store = SubblockStore::new(records.clone());
        let l2_store = JournalStore::new(records.clone());
        let policy = SubblockCachePolicy::standard(Layer::Merge);
        let head = "1111111111111111111111111111111111111111";
        let tree = "2222222222222222222222222222222222222222";
        let host_fp = "3333333333333333333333333333333333333333333333333333333333333333";
        let fail_args = test_phase_record_args(&records, &junit_dir, head, host_fp, 1);
        let computed_multi = ComputedSubblockKey {
            subblock_id: SubblockId::parse("t3-pytest:pkg-multi").expect("subblock id"),
            content_key: ContentKey::parse(
                "5555555555555555555555555555555555555555555555555555555555555555",
            )
            .expect("content key"),
            pinned_to_tree: false,
            pin_reason: None,
        };
        let passing_doc = concat!(
            r#"<?xml version="1.0" encoding="utf-8"?>"#,
            "\n<testsuites name=\"pytest tests\">\n",
            r#"  <testsuite name="pytest" errors="0" failures="0" skipped="0" tests="1" time="0.1">"#,
            "\n    <testcase classname=\"tests.test_ok\" name=\"test_ok\" time=\"0.1\"/>\n",
            "  </testsuite>\n</testsuites>\n",
        )
        .to_owned();
        let empty_fail_xml = concat!(
            r#"<?xml version="1.0" encoding="utf-8"?>"#,
            "\n<testsuites name=\"pytest tests\">\n",
            r#"  <testsuite name="pytest" errors="0" failures="1" skipped="0" tests="0" time="0.0"></testsuite>"#,
            "\n</testsuites>\n",
        )
        .to_owned();
        let multi_docs = vec![passing_doc, empty_fail_xml];
        let (l1_multi, l2_multi, _) = record_non_crate_package_spec(
            JournalRunner::Pytest,
            Some(&multi_docs),
            true,
            RunnerExitAccounting::default(),
            &computed_multi,
            &key,
            &l1_store,
            &l2_store,
            &[],
            policy,
            &fail_args,
            head,
            tree,
            host_fp,
            None,
            1_800_000_200,
            Some(&junit_dir),
        )
        .expect("record multi-doc empty failure testsuite");
        assert_eq!(l1_multi, 0);
        assert_eq!(l2_multi, 1);
    }

    #[test]
    fn t3_crate_nextest_and_whole_runner_refuse_suite_level_failure_with_exit_zero() {
        use crate::gate::subblock_key::{ComputedSubblockKey, ContentKey, SubblockId};

        let dir = tempfile::tempdir().expect("tempdir");
        let records = dir.path().join("records");
        let junit_dir = dir.path().join("junit");
        std::fs::create_dir_all(&junit_dir).expect("create junit dir");
        let key =
            Key::new(b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_vec());
        let l1_store = SubblockStore::new(records.clone());
        let l2_store = JournalStore::new(records.clone());
        let policy = SubblockCachePolicy::standard(Layer::Merge);
        let head = "1111111111111111111111111111111111111111";
        let tree = "2222222222222222222222222222222222222222";
        let host_fp = "3333333333333333333333333333333333333333333333333333333333333333";
        let zero_args = test_phase_record_args(&records, &junit_dir, head, host_fp, 0);
        let suite_fail_xml = r#"<testsuites tests="0" failures="1" errors="0"><testsuite name="crate-a::it" tests="0" failures="1" errors="0"/></testsuites>"#;

        let computed_nextest = ComputedSubblockKey {
            subblock_id: SubblockId::parse("t3-nextest:crate-a").expect("id"),
            content_key: ContentKey::parse(&"6".repeat(64)).expect("ck"),
            pinned_to_tree: false,
            pin_reason: None,
        };
        let (l1_nx, l2_nx, _) = record_one_crate_nextest(
            "crate-a",
            suite_fail_xml,
            &computed_nextest,
            &key,
            &l1_store,
            &l2_store,
            &[],
            policy,
            &zero_args,
            head,
            tree,
            host_fp,
            None,
            1_800_000_000,
            Some(&junit_dir),
        )
        .expect("record_one_crate_nextest");
        assert_eq!(
            l1_nx, 0,
            "suite-level failure must never produce T3 nextest L1 entry"
        );
        assert_eq!(l2_nx, 1);

        let whole_xml = dir.path().join("playwright.xml");
        std::fs::write(&whole_xml, suite_fail_xml).expect("write whole xml");
        let computed_whole = ComputedSubblockKey {
            subblock_id: SubblockId::parse("t3-journeys:playwright").expect("id"),
            content_key: ContentKey::parse(&"7".repeat(64)).expect("ck"),
            pinned_to_tree: false,
            pin_reason: None,
        };
        let (l1_w, l2_w, _) = record_whole_runner_spec(
            Some(JournalRunner::Playwright),
            vec![whole_xml],
            &computed_whole,
            &key,
            &l1_store,
            &l2_store,
            &[],
            policy,
            &zero_args,
            head,
            tree,
            host_fp,
            None,
            1_800_000_000,
            Some(&junit_dir),
        )
        .expect("record_whole_runner_spec");
        assert_eq!(
            l1_w, 0,
            "suite-level failure must never produce T3 whole-runner L1 entry"
        );
        assert_eq!(l2_w, 1);
        let jkey =
            JournalKey::new(head, host_fp, T3_STEP_NAME, computed_whole.subblock_id).unwrap();
        let j = l2_store.read_strict(&key, &jkey).unwrap();
        assert_ne!(j.attempts[0].exit_status, 0);
    }

    fn test_computed_key(id: &str, ch: char) -> crate::gate::subblock_key::ComputedSubblockKey {
        use crate::gate::subblock_key::{ComputedSubblockKey, ContentKey, SubblockId};
        ComputedSubblockKey {
            subblock_id: SubblockId::parse(id).expect("id"),
            content_key: ContentKey::parse(&ch.to_string().repeat(64)).expect("ck"),
            pinned_to_tree: false,
            pin_reason: None,
        }
    }

    fn seed_t3_resume_audit_entries(
        records: &Path,
        key: &Key,
        head: &str,
        host_fp: &str,
        entries: &[(
            &crate::gate::subblock_key::ComputedSubblockKey,
            JournalRunner,
            &str,
        )],
    ) {
        use crate::gate::journal::{ResumeAuditEntry, append_resume_audit};
        let rows: Vec<ResumeAuditEntry> = entries
            .iter()
            .map(|(computed, runner, test_id)| ResumeAuditEntry {
                head: head.to_owned(),
                host: host_fp.to_owned(),
                step: T3_STEP_NAME.to_owned(),
                subblock_id: computed.subblock_id.as_str().to_owned(),
                runner: *runner,
                test_id: (*test_id).to_owned(),
                content_key: computed.content_key.as_str().to_owned(),
                prev_attempt: 1,
                curr_attempt: 2,
                at: 1_800_000_000,
            })
            .collect();
        append_resume_audit(records, key, &rows).expect("append resume audit");
    }

    #[test]
    fn t3_resume_audit_blocks_nextest_l1_after_journal_gc() {
        let dir = tempfile::tempdir().expect("tempdir");
        let records = dir.path().join("records");
        let junit_dir = dir.path().join("junit");
        std::fs::create_dir_all(&junit_dir).expect("create junit dir");
        let key =
            Key::new(b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_vec());
        let l1_store = SubblockStore::new(records.clone());
        let l2_store = JournalStore::new(records.clone());
        let policy = SubblockCachePolicy::standard(Layer::Merge);
        let head = "1111111111111111111111111111111111111111";
        let tree = "2222222222222222222222222222222222222222";
        let host_fp = "3333333333333333333333333333333333333333333333333333333333333333";
        let pass_args = test_phase_record_args(&records, &junit_dir, head, host_fp, 0);
        let pass_xml = r#"<testsuites tests="1" failures="0" errors="0"><testsuite name="crate-a::it" tests="1" failures="0" errors="0"><testcase classname="crate-a::it" name="ok" time="0.01"/></testsuite></testsuites>"#;

        let nx = test_computed_key("t3-nextest:crate-a", '1');
        let nx_bin = test_computed_key("t3-nextest:crate-a::it", '2');
        seed_t3_resume_audit_entries(
            &records,
            &key,
            head,
            host_fp,
            &[(&nx, JournalRunner::Nextest, "crate-a::it ok")],
        );
        let _ = std::fs::remove_dir_all(records.join(crate::gate::journal::JOURNALS_DIR));
        let audit_entries = crate::gate::journal::read_resume_audit(&records, &key).unwrap();

        let (l1_nx, l2_nx, _) = record_one_crate_nextest(
            "crate-a",
            pass_xml,
            &nx,
            &key,
            &l1_store,
            &l2_store,
            &audit_entries,
            policy,
            &pass_args,
            head,
            tree,
            host_fp,
            None,
            1_800_000_100,
            Some(&junit_dir),
        )
        .unwrap();
        assert_eq!((l1_nx, l2_nx), (0, 1));

        let bin_jkey = JournalKey::new(head, host_fp, T3_STEP_NAME, nx_bin.subblock_id).unwrap();
        assert!(l2_journal_blocks_l1(
            &l2_store,
            &key,
            &audit_entries,
            &bin_jkey,
            &nx_bin.content_key,
            None,
            1_800_000_100
        ));
    }

    #[rstest]
    #[case::with_pkg_xml(true)]
    #[case::without_pkg_xml(false)]
    fn t3_resume_audit_blocks_non_crate_package_l1_after_journal_gc(#[case] has_xml: bool) {
        let dir = tempfile::tempdir().expect("tempdir");
        let records = dir.path().join("records");
        let junit_dir = dir.path().join("junit");
        std::fs::create_dir_all(&junit_dir).expect("create junit dir");
        let key =
            Key::new(b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_vec());
        let l1_store = SubblockStore::new(records.clone());
        let l2_store = JournalStore::new(records.clone());
        let policy = SubblockCachePolicy::standard(Layer::Merge);
        let head = "1111111111111111111111111111111111111111";
        let tree = "2222222222222222222222222222222222222222";
        let host_fp = "3333333333333333333333333333333333333333333333333333333333333333";
        let pass_args = test_phase_record_args(&records, &junit_dir, head, host_fp, 0);
        let pass_xml = r#"<testsuites tests="1" failures="0" errors="0"><testsuite name="crate-a::it" tests="1" failures="0" errors="0"><testcase classname="crate-a::it" name="ok" time="0.01"/></testsuite></testsuites>"#;

        let pkg = test_computed_key("t3-vitest:sdks/typescript", '3');
        seed_t3_resume_audit_entries(
            &records,
            &key,
            head,
            host_fp,
            &[(
                &pkg,
                JournalRunner::Vitest,
                "sdks/typescript/a.test.ts > ok",
            )],
        );
        let _ = std::fs::remove_dir_all(records.join(crate::gate::journal::JOURNALS_DIR));
        let audit_entries = crate::gate::journal::read_resume_audit(&records, &key).unwrap();

        let pkg_docs = vec![pass_xml.to_owned()];
        let (l1_pkg, _, _) = record_non_crate_package_spec(
            JournalRunner::Vitest,
            has_xml.then_some(&pkg_docs),
            true,
            RunnerExitAccounting::default(),
            &pkg,
            &key,
            &l1_store,
            &l2_store,
            &audit_entries,
            policy,
            &pass_args,
            head,
            tree,
            host_fp,
            None,
            1_800_000_100,
            Some(&junit_dir),
        )
        .unwrap();
        assert_eq!(l1_pkg, 0);
    }

    #[rstest]
    #[case::with_runner_xml(true)]
    #[case::without_runner_xml(false)]
    fn t3_resume_audit_blocks_whole_runner_l1_after_journal_gc(#[case] has_runner_xml: bool) {
        let dir = tempfile::tempdir().expect("tempdir");
        let records = dir.path().join("records");
        let junit_dir = dir.path().join("junit");
        std::fs::create_dir_all(&junit_dir).expect("create junit dir");
        let key =
            Key::new(b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_vec());
        let l1_store = SubblockStore::new(records.clone());
        let l2_store = JournalStore::new(records.clone());
        let policy = SubblockCachePolicy::standard(Layer::Merge);
        let head = "1111111111111111111111111111111111111111";
        let tree = "2222222222222222222222222222222222222222";
        let host_fp = "3333333333333333333333333333333333333333333333333333333333333333";
        let pass_args = test_phase_record_args(&records, &junit_dir, head, host_fp, 0);
        let pass_xml = r#"<testsuites tests="1" failures="0" errors="0"><testsuite name="crate-a::it" tests="1" failures="0" errors="0"><testcase classname="crate-a::it" name="ok" time="0.01"/></testsuite></testsuites>"#;

        let whole = test_computed_key("t3-journeys:playwright", '4');
        seed_t3_resume_audit_entries(
            &records,
            &key,
            head,
            host_fp,
            &[(&whole, JournalRunner::Playwright, "journey.spec.ts > ok")],
        );
        let _ = std::fs::remove_dir_all(records.join(crate::gate::journal::JOURNALS_DIR));
        let audit_entries = crate::gate::journal::read_resume_audit(&records, &key).unwrap();

        let whole_xml_path = dir.path().join("playwright.xml");
        std::fs::write(&whole_xml_path, pass_xml).unwrap();
        let (runner, xmls) = if has_runner_xml {
            (Some(JournalRunner::Playwright), vec![whole_xml_path])
        } else {
            (None, Vec::new())
        };
        let (l1_w, _, _) = record_whole_runner_spec(
            runner,
            xmls,
            &whole,
            &key,
            &l1_store,
            &l2_store,
            &audit_entries,
            policy,
            &pass_args,
            head,
            tree,
            host_fp,
            None,
            1_800_000_100,
            Some(&junit_dir),
        )
        .unwrap();
        assert_eq!(l1_w, 0);
    }

    #[test]
    fn t3_tampered_resume_audit_fails_closed_across_all_l1_paths() {
        let (dir, head, tree, workspace, tree_index, precomputed) = make_t3_ts_fixture_repo();
        let records = dir.path().join("records");
        let junit_dir = dir.path().join("junit");
        std::fs::create_dir_all(&records).unwrap();
        std::fs::create_dir_all(&junit_dir).unwrap();
        std::fs::write(
            records.join(crate::gate::journal::RESUME_AUDIT_FILE),
            "tampered\tline\n",
        )
        .unwrap();
        let key =
            Key::new(b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_vec());
        let l1_store = SubblockStore::new(records.clone());
        let l2_store = JournalStore::new(records.clone());
        let policy = SubblockCachePolicy::standard(Layer::Merge);
        let host_fp = "3333333333333333333333333333333333333333333333333333333333333333";
        let pass_args = test_phase_record_args(&records, &junit_dir, &head, host_fp, 0);
        let empty = BTreeSet::new();
        let ctx = SubblockKeyContext {
            root: dir.path(),
            head: &head,
            tree: &tree,
            tree_index: &tree_index,
            host_fingerprint: host_fp,
            workspace: &workspace,
            rust_inputs: None,
            tests_read_elsewhere: &empty,
            order_seed: None,
            skipped_txt_digest: None,
            docs_samples_manifest_digest: None,
            docs_site_build_digest: None,
            precomputed: Some(&precomputed),
        };
        let nextest_specs = vec![t3_base_spec(
            SubblockKind::T3Nextest {
                krate: "stub".to_owned(),
                binary: None,
            },
            Some("t3"),
        )];
        let non_crate_specs = vec![t3_base_spec(
            SubblockKind::T3Vitest {
                package: Some("sdks/typescript/collie".to_owned()),
            },
            None,
        )];

        assert!(
            record_crate_nextest_phase(
                &nextest_specs,
                &ctx,
                &key,
                &l1_store,
                &l2_store,
                policy,
                &pass_args,
                &head,
                &tree,
                host_fp,
                None,
                1_800_000_200,
                Some(&junit_dir),
            )
            .is_err(),
            "tampered resume-audit.tsv must fail closed in record_crate_nextest_phase"
        );
        assert!(
            record_non_crate_phase(
                &non_crate_specs,
                &ctx,
                &key,
                &l1_store,
                &l2_store,
                policy,
                &pass_args,
                &head,
                &tree,
                host_fp,
                None,
                1_800_000_200,
                Some(&junit_dir),
            )
            .is_err(),
            "tampered resume-audit.tsv must fail closed in record_non_crate_phase"
        );
    }

    #[test]
    fn t3_l2_resumed_promotion_clamps_l1_timestamp_to_earliest_attempt() {
        use crate::gate::subblock_key::{ComputedSubblockKey, ContentKey, SubblockId};

        let dir = tempfile::tempdir().expect("tempdir");
        let records = dir.path().join("records");
        let junit_dir = dir.path().join("junit");
        std::fs::create_dir_all(&junit_dir).expect("create junit dir");
        let key =
            Key::new(b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_vec());
        let l1_store = SubblockStore::new(records.clone());
        let l2_store = JournalStore::new(records.clone());
        let policy = SubblockCachePolicy::standard(Layer::Merge);
        let head = "1111111111111111111111111111111111111111";
        let tree = "2222222222222222222222222222222222222222";
        let host_fp = "3333333333333333333333333333333333333333333333333333333333333333";
        let t0 = 1_800_000_000_u64;
        let t1 = t0 + 3600;

        let mut interrupted_args = test_phase_record_args(&records, &junit_dir, head, host_fp, 143);
        interrupted_args.interrupted = true;
        let pass_args = test_phase_record_args(&records, &junit_dir, head, host_fp, 0);

        let xml_a = r#"<testsuites tests="1" failures="0" errors="0"><testsuite name="crate-a::it" tests="1" failures="0" errors="0"><testcase classname="crate-a::it" name="t_a" time="0.01"/></testsuite></testsuites>"#;
        let xml_b = r#"<testsuites tests="1" failures="0" errors="0"><testsuite name="crate-a::it" tests="1" failures="0" errors="0"><testcase classname="crate-a::it" name="t_b" time="0.01"/></testsuite></testsuites>"#;

        let computed = ComputedSubblockKey {
            subblock_id: SubblockId::parse("t3-nextest:crate-a").expect("id"),
            content_key: ContentKey::parse(&"8".repeat(64)).expect("ck"),
            pinned_to_tree: false,
            pin_reason: None,
        };
        let (l1_first, _, _) = record_one_crate_nextest(
            "crate-a",
            xml_a,
            &computed,
            &key,
            &l1_store,
            &l2_store,
            &[],
            policy,
            &interrupted_args,
            head,
            tree,
            host_fp,
            None,
            t0,
            Some(&junit_dir),
        )
        .expect("interrupted attempt 1");
        assert_eq!(l1_first, 0);

        let (l1_second, _, _) = record_one_crate_nextest(
            "crate-a",
            xml_b,
            &computed,
            &key,
            &l1_store,
            &l2_store,
            &[],
            policy,
            &pass_args,
            head,
            tree,
            host_fp,
            None,
            t1,
            Some(&junit_dir),
        )
        .expect("resumed attempt 2");
        assert_eq!(l1_second, 1);

        let entries = l1_store.read_ledger(&key).expect("read L1 ledger");
        assert_eq!(entries.len(), 1);
        assert!(
            entries[0].at <= t0,
            "promoted L1 entry must clamp timestamp <= t0 ({t0}), got {}",
            entries[0].at
        );
    }

    fn init_clean_git_repo(root: &Path) -> (String, String) {
        let run_git = |args: &[&str]| -> String {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        std::fs::create_dir_all(root).expect("create repo dir");
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "test@goodfetch.dev"]);
        run_git(&["config", "user.name", "Test User"]);
        std::fs::write(root.join("file.txt"), b"v1\n").expect("write v1");
        run_git(&["add", "file.txt"]);
        run_git(&["commit", "-q", "--no-verify", "-m", "c1"]);
        let c1 = run_git(&["rev-parse", "HEAD"]);
        std::fs::write(root.join("file.txt"), b"v2\n").expect("write v2");
        run_git(&["add", "file.txt"]);
        run_git(&["commit", "-q", "--no-verify", "-m", "c2"]);
        let c2 = run_git(&["rev-parse", "HEAD"]);
        (c1, c2)
    }

    #[test]
    fn record_green_and_fuzz_green_refuse_dirty_worktree_outside_rnd_and_mismatched_head() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        let records = dir.path().join("records");
        let state_path = state_path_in(&records);
        let (c1, c2) = init_clean_git_repo(&repo);
        let mut env = Environment::of(&[]);
        env.root = repo.clone();

        // Mismatched HEAD (`c1` while HEAD is `c2`) must be refused on both commands.
        let err = run(
            Command::RecordGreen {
                records: records.clone(),
                commit: c1.clone(),
                mode: T3Mode::QuietWindow,
                fuzz_mode: Some(FuzzMode::Deep),
                now: Some("2026-12-07T00:00:00Z".to_owned()),
                threshold: 10,
            },
            &env,
        )
        .expect_err("record-green must refuse commit != HEAD");
        assert!(err.to_string().contains("HEAD"), "unexpected err: {err}");

        let err = run(
            Command::RecordFuzzGreen {
                records: records.clone(),
                commit: c1,
                fuzz_mode: FuzzMode::Deep,
                now: Some("2026-12-07T00:00:00Z".to_owned()),
                threshold: 10,
            },
            &env,
        )
        .expect_err("record-fuzz-green must refuse commit != HEAD");
        assert!(err.to_string().contains("HEAD"), "unexpected err: {err}");
        assert!(
            !state_path.exists(),
            "refused updates must leave t3-state.json untouched"
        );

        // Uncommitted changes strictly under `rnd/` are allowed.
        std::fs::create_dir_all(repo.join("rnd")).expect("create rnd");
        std::fs::write(repo.join("rnd/scratch.md"), b"ok\n").expect("write rnd");
        assert_eq!(
            run(
                Command::RecordGreen {
                    records: records.clone(),
                    commit: c2.clone(),
                    mode: T3Mode::QuietWindow,
                    fuzz_mode: Some(FuzzMode::Quick),
                    now: Some("2026-12-07T00:00:00Z".to_owned()),
                    threshold: 10,
                },
                &env,
            )
            .expect("dirty rnd/ must remain allowed"),
            ExitCode::SUCCESS
        );
        let after_rnd = std::fs::read_to_string(&state_path).expect("state exists");

        // Control #8 (X-05): dirty file outside `rnd/` refuses both commands and preserves state.
        std::fs::write(repo.join("dirty.txt"), b"uncommitted\n").expect("write dirty");
        let err = run(
            Command::RecordGreen {
                records: records.clone(),
                commit: c2.clone(),
                mode: T3Mode::QuietWindow,
                fuzz_mode: Some(FuzzMode::Deep),
                now: Some("2026-12-07T01:00:00Z".to_owned()),
                threshold: 10,
            },
            &env,
        )
        .expect_err("record-green must refuse dirty worktree outside rnd/");
        assert!(
            err.to_string().contains("uncommitted changes"),
            "unexpected err: {err}"
        );

        let err = run(
            Command::RecordFuzzGreen {
                records: records.clone(),
                commit: c2,
                fuzz_mode: FuzzMode::Deep,
                now: Some("2026-12-07T01:00:00Z".to_owned()),
                threshold: 10,
            },
            &env,
        )
        .expect_err("record-fuzz-green must refuse dirty worktree outside rnd/");
        assert!(
            err.to_string().contains("uncommitted changes"),
            "unexpected err: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(&state_path).expect("state preserved"),
            after_rnd,
            "dirty refusal must not modify t3-state.json"
        );
    }

    #[rstest]
    #[case::none(None)]
    #[case::empty(Some(""))]
    #[case::whitespace(Some("   "))]
    fn resolve_stress_base_oid_refuses_absent_or_blank_base_instead_of_head_tilde_1(
        #[case] missing: Option<&str>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        let (_c1, _c2) = init_clean_git_repo(&repo);

        let err = resolve_stress_base_oid(&repo, missing)
            .expect_err("missing --stress-base must fail closed instead of falling back to HEAD~1");
        assert!(
            err.to_string().contains("--stress-base"),
            "expected --stress-base guidance: {err}"
        );
    }

    #[test]
    fn resolve_stress_base_oid_accepts_explicit_ref() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        let (c1, _c2) = init_clean_git_repo(&repo);

        let resolved =
            resolve_stress_base_oid(&repo, Some(&c1)).expect("explicit --stress-base resolves");
        assert_eq!(resolved, c1);
    }

    fn make_t3_ts_fixture_repo() -> (
        tempfile::TempDir,
        String,
        String,
        WorkspaceMembers,
        GitTreeIndex,
        PrecomputedKeyData,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let write = |rel: &str, body: &str| {
            let p = root.join(rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).expect("create parent");
            }
            std::fs::write(p, body).expect("write fixture file");
        };
        write(
            "Cargo.toml",
            "[workspace]\nresolver = \"2\"\nmembers = [\"crates/stub\"]\n",
        );
        write(
            "crates/stub/Cargo.toml",
            "[package]\nname = \"stub\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write("crates/stub/src/lib.rs", "");
        write(
            "pnpm-workspace.yaml",
            "packages:\n  - 'sdks/typescript/collie'\n  - 'sdks/typescript/foxhound'\n",
        );
        write(
            "sdks/typescript/collie/package.json",
            r#"{"name":"@goodfetch/collie","version":"0.0.0"}"#,
        );
        write(
            "sdks/typescript/foxhound/package.json",
            r#"{"name":"@goodfetch/foxhound","version":"0.0.0"}"#,
        );
        let run_git = |args: &[&str]| -> String {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "test@goodfetch.dev"]);
        run_git(&["config", "user.name", "Test User"]);
        run_git(&["add", "-A"]);
        run_git(&["commit", "-q", "--no-verify", "-m", "init"]);
        let head = run_git(&["rev-parse", "HEAD"]);
        let tree = run_git(&["rev-parse", "HEAD^{tree}"]);
        let workspace =
            WorkspaceMembers::read(std::ffi::OsStr::new("cargo"), root).expect("read workspace");
        let tree_index = GitTreeIndex::from_git(root, &tree).expect("tree index");
        let precomputed =
            PrecomputedKeyData::build(root, &workspace, &tree_index, None).expect("precomputed");
        (dir, head, tree, workspace, tree_index, precomputed)
    }

    #[test]
    fn t3_non_crate_phase_blocks_empty_xml_sibling_l1_when_concrete_pkg_has_suite_failure_exit_zero()
     {
        let (dir, head, tree, workspace, tree_index, precomputed) = make_t3_ts_fixture_repo();
        let records = dir.path().join("records");
        let junit_dir = dir.path().join("junit");
        std::fs::create_dir_all(&junit_dir).expect("create junit dir");
        // Concrete listed package `sdks/typescript/collie` fails at suite level with
        // exit_status=0 while sibling `sdks/typescript/foxhound` emits zero XML (`pkg_xmls=None`).
        std::fs::write(
            junit_dir.join("vitest.xml"),
            r#"<testsuites tests="0" failures="1" errors="0"><testsuite name="sdks/typescript/collie/a.test.ts" tests="0" failures="1" errors="0"/></testsuites>"#,
        )
        .expect("write vitest.xml");

        let host_fp = "3333333333333333333333333333333333333333333333333333333333333333";
        let key =
            Key::new(b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_vec());
        let l1_store = SubblockStore::new(records.clone());
        let l2_store = JournalStore::new(records.clone());
        let policy = SubblockCachePolicy::standard(Layer::Merge);
        let args = test_phase_record_args(&records, &junit_dir, &head, host_fp, 0);
        let empty = BTreeSet::new();
        let ctx = SubblockKeyContext {
            root: dir.path(),
            head: &head,
            tree: &tree,
            tree_index: &tree_index,
            host_fingerprint: host_fp,
            workspace: &workspace,
            rust_inputs: None,
            tests_read_elsewhere: &empty,
            order_seed: None,
            skipped_txt_digest: None,
            docs_samples_manifest_digest: None,
            docs_site_build_digest: None,
            precomputed: Some(&precomputed),
        };
        let specs = vec![
            t3_base_spec(
                SubblockKind::T3Vitest {
                    package: Some("sdks/typescript/collie".to_owned()),
                },
                None,
            ),
            t3_base_spec(
                SubblockKind::T3Vitest {
                    package: Some("sdks/typescript/foxhound".to_owned()),
                },
                None,
            ),
        ];

        let (l1_recorded, _, _) = record_non_crate_phase(
            &specs,
            &ctx,
            &key,
            &l1_store,
            &l2_store,
            policy,
            &args,
            &head,
            &tree,
            host_fp,
            None,
            1_800_000_000,
            Some(&junit_dir),
        )
        .expect("record_non_crate_phase");
        assert_eq!(
            l1_recorded, 0,
            "sibling with pkg_xmls=None must NOT promote to L1 when another concrete package failed with exit 0"
        );
        let ledger = l1_store.read_ledger(&key).expect("read L1 ledger");
        assert!(ledger.is_empty(), "L1 ledger must stay empty: {ledger:?}");
    }

    #[test]
    fn t3_non_crate_phase_blocks_concrete_pkg_l1_when_unowned_fails_with_exit_zero() {
        let (dir, head, tree, workspace, tree_index, precomputed) = make_t3_ts_fixture_repo();
        let records = dir.path().join("records");
        let junit_dir = dir.path().join("junit");
        std::fs::create_dir_all(&junit_dir).expect("create junit dir");
        std::fs::write(
            junit_dir.join("vitest.xml"),
            r#"<testsuites tests="2" failures="1" errors="0">
  <testsuite name="sdks/typescript/collie/ok.test.ts" tests="1" failures="0" errors="0">
    <testcase classname="sdks/typescript/collie/ok.test.ts" name="ok" time="0.1"/>
  </testsuite>
  <testsuite name="vitest unhandled errors" tests="1" failures="1" errors="0">
    <testcase classname="vitest unhandled errors" name="unhandled" time="0.0">
      <failure message="boom">boom</failure>
    </testcase>
  </testsuite>
</testsuites>"#,
        )
        .expect("write vitest.xml");

        let host_fp = "3333333333333333333333333333333333333333333333333333333333333333";
        let key =
            Key::new(b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_vec());
        let l1_store = SubblockStore::new(records.clone());
        let l2_store = JournalStore::new(records.clone());
        let policy = SubblockCachePolicy::standard(Layer::Merge);
        let args = test_phase_record_args(&records, &junit_dir, &head, host_fp, 0);
        let empty = BTreeSet::new();
        let ctx = SubblockKeyContext {
            root: dir.path(),
            head: &head,
            tree: &tree,
            tree_index: &tree_index,
            host_fingerprint: host_fp,
            workspace: &workspace,
            rust_inputs: None,
            tests_read_elsewhere: &empty,
            order_seed: None,
            skipped_txt_digest: None,
            docs_samples_manifest_digest: None,
            docs_site_build_digest: None,
            precomputed: Some(&precomputed),
        };
        let collie_spec = t3_base_spec(
            SubblockKind::T3Vitest {
                package: Some("sdks/typescript/collie".to_owned()),
            },
            None,
        );
        let unowned_spec = t3_base_spec(SubblockKind::T3Vitest { package: None }, None);
        let specs = vec![collie_spec.clone(), unowned_spec];

        let (l1_recorded, _, _) = record_non_crate_phase(
            &specs,
            &ctx,
            &key,
            &l1_store,
            &l2_store,
            policy,
            &args,
            &head,
            &tree,
            host_fp,
            None,
            1_800_000_000,
            Some(&junit_dir),
        )
        .expect("record_non_crate_phase");
        assert_eq!(
            l1_recorded, 0,
            "passing concrete package must NOT promote to L1 when ::unowned fails with exit 0"
        );
        let ledger = l1_store.read_ledger(&key).expect("read L1 ledger");
        assert!(ledger.is_empty(), "L1 ledger must stay empty: {ledger:?}");

        let computed = compute_subblock_key_detailed(&ctx, &collie_spec).expect("collie key");
        let jkey = JournalKey::new(&head, host_fp, T3_STEP_NAME, computed.subblock_id)
            .expect("collie jkey");
        let journal = l2_store.read_strict(&key, &jkey).expect("collie journal");
        assert_eq!(
            journal.attempts[0].exit_status, 1,
            "collie L2 attempt must record exit_status=1 when ::unowned fails with exit 0"
        );
        assert!(!journal.allows_l1_promotion());
    }

    #[test]
    fn write_metrology_junit_renders_pass_fail_and_rejects_empty_phase() {
        let dir = tempfile::tempdir().unwrap();
        let pass_path = dir.path().join("counts-deep/metrology-counts-deep.xml");
        write_metrology_junit("counts-deep", 0, &pass_path).unwrap();
        let pass_xml = std::fs::read_to_string(&pass_path).unwrap();
        let pass_cases = junit::test_cases("metrology", &pass_xml).unwrap();
        assert_eq!(pass_cases.len(), 1);
        assert_eq!(pass_cases[0].suite, "t3.metrology");
        assert_eq!(pass_cases[0].test, "t3.metrology counts-deep");
        assert_eq!(pass_cases[0].ending, Ending::Passed);

        let fail_path = dir.path().join("perf/metrology-perf.xml");
        write_metrology_junit("perf", 2, &fail_path).unwrap();
        let fail_xml = std::fs::read_to_string(&fail_path).unwrap();
        let fail_cases = junit::test_cases("metrology", &fail_xml).unwrap();
        assert_eq!(fail_cases.len(), 1);
        assert_eq!(fail_cases[0].test, "t3.metrology perf");
        assert_eq!(fail_cases[0].ending, Ending::Failed);
        assert_eq!(
            fail_cases[0]
                .first_failure
                .as_ref()
                .and_then(|f| f.message.as_deref()),
            Some("T3 metrology phase perf exited with status 2")
        );

        assert!(write_metrology_junit("   ", 0, &fail_path).is_err());
    }
}
