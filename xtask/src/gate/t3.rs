//! Event-driven `T3` full-workspace safety net orchestration and merge-debt
//! tracking (ADR 0135, spec `#4188` / `#4213`, `D1`).
//!
//! Tracks merges landed since the last green `T3` run in persistent local gate
//! state (`<records>/t3-state.json` on the 500 GB volume beside
//! `goodfetch-gate-runs/`), validates `T3` host preflight invariants (`>= 65 GB`
//! free disk, exclusive `quiet share` lock), and computes resource plans for
//! `--mode quiet-window` and `--mode disjoint-cores` (16 dedicated cores /
//! 64 GiB RAM via `cgroup v2`) with `fail-fast = false`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, ExitCode};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use crate::environment::Environment;
use crate::{git, output};

use super::host::{
    self, BudgetOverrides, DEFAULT_MIN_FREE_GB, DEFAULT_QUIET_SHARE_LOCK_FILE, HostCapacity,
    ResourceBudget,
};

/// Default merge-debt threshold (`K = 10` merges since the last green `T3`,
/// ADR 0135 / `D1`).
pub(crate) const DEFAULT_MERGE_THRESHOLD: u64 = 10;

/// Dedicated CPU core count for `--mode disjoint-cores` on CCX53 (`#4213`).
pub(crate) const DISJOINT_CORES: usize = 16;

/// Dedicated memory high cap (GiB) for `--mode disjoint-cores` on CCX53 (`#4213`).
pub(crate) const DISJOINT_MEMORY_HIGH_GIB: u64 = 64;

/// State filename stored under the shared gate records folder.
pub(crate) const STATE_FILE_NAME: &str = "t3-state.json";

/// Execution mode for `just t3-run` (`#4213`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum T3Mode {
    /// Reserved quiet window: full unselected workspace suite plus metrology
    /// workloads (`counts --deep`, `xtask perf`, isolated `Daemon soak`).
    QuietWindow,
    /// Disjoint 16-core / 64 GiB RAM `cgroup v2` partition for functional
    /// suites and fuzzing without `nice 19` contention.
    DisjointCores,
}

impl T3Mode {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::QuietWindow => "quiet-window",
            Self::DisjointCores => "disjoint-cores",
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
}

/// Evaluated merge-debt report printed on every `just merge`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DebtReport {
    pub(crate) merges: u64,
    pub(crate) threshold: u64,
    pub(crate) alert: bool,
    pub(crate) last_green_commit: Option<String>,
}

impl DebtReport {
    /// Human-readable status line matching `#4213`'s contract:
    /// `N/10 merges since last green T3`, with an `ALERT:` suffix once `N >= 10`.
    pub(crate) fn summary_line(&self) -> String {
        if self.alert {
            format!(
                "{}/{} merges since last green T3 — ALERT: T3 safety net due (run `just t3-run`)",
                self.merges, self.threshold
            )
        } else {
            format!(
                "{}/{} merges since last green T3",
                self.merges, self.threshold
            )
        }
    }

    pub(crate) fn render_kv(&self) -> String {
        format!(
            "merges={}\nthreshold={}\nalert={}\nlast_green_commit={}\nsummary={}",
            self.merges,
            self.threshold,
            self.alert,
            self.last_green_commit.as_deref().unwrap_or(""),
            self.summary_line(),
        )
    }
}

/// Validated preflight plan for a `T3` run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct T3PreflightPlan {
    pub(super) mode: T3Mode,
    pub(super) fail_fast: bool,
    pub(super) free_disk_gb: u64,
    pub(super) min_free_gb: u64,
    pub(super) budget: ResourceBudget,
    pub(super) phases: Vec<&'static str>,
}

impl T3PreflightPlan {
    pub(crate) fn render_kv(&self) -> String {
        let mut text = host::render_budget(&self.budget);
        let _ = write!(
            text,
            "\nmode={}\nfail_fast={}\nfree_disk_gb={}\nphases={}",
            self.mode.as_str(),
            self.fail_fast,
            self.free_disk_gb,
            self.phases.join(","),
        );
        text
    }
}

/// Ordered `T3` phases executed in `--mode quiet-window` (full unselected
/// workspace plus metrology and exploration phases, `fail-fast = false`).
const QUIET_WINDOW_PHASES: &[&str] = &[
    "nextest-t3",
    "ts-python",
    "journeys",
    "visual-docs",
    "docker-sinks",
    "conformance",
    "counts-deep",
    "perf",
    "daemon-soak",
    "fuzz-32",
    "swarm-dst-proptest",
    "heavy-stress",
    "constrained-shuffled",
    "junit-scan",
];

/// Ordered `T3` phases executed in `--mode disjoint-cores` (functional suites
/// and fuzzing on 16 dedicated cores / 64 GiB RAM; metrology stays in
/// `--mode quiet-window`).
const DISJOINT_CORES_PHASES: &[&str] = &[
    "nextest-t3",
    "ts-python",
    "journeys",
    "visual-docs",
    "docker-sinks",
    "conformance",
    "fuzz-32",
    "swarm-dst-proptest",
    "heavy-stress",
    "constrained-shuffled",
    "junit-scan",
];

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
    /// Validates `T3` host preflight invariants (`>= 65 GB` free disk and
    /// unheld `quiet share` lock) and renders the mode's resource/phase plan.
    Preflight {
        /// Execution mode (`quiet-window` or `disjoint-cores`).
        #[arg(long, value_enum, default_value = "quiet-window")]
        mode: T3Mode,
        /// Directory whose filesystem free disk space is checked.
        #[arg(long, default_value = "target")]
        target_dir: PathBuf,
        /// Minimum required free disk space in GB (default 65).
        #[arg(long, default_value_t = DEFAULT_MIN_FREE_GB)]
        min_free_gb: u64,
        /// Optional path to the shared `quiet share` lock file.
        #[arg(long)]
        quiet_share_lock: Option<PathBuf>,
        /// Skip probing the lock when the parent launcher already holds it.
        #[arg(long)]
        lock_held: bool,
        /// Optional CPU affinity override (`GOODFETCH_GATE_CPUS`).
        #[arg(long)]
        cpus: Option<String>,
    },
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

/// Atomically persists `T3State` to `path`.
pub(crate) fn save_state(path: &Path, state: &T3State) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating T3 state folder `{}`", parent.display()))?;
    }
    let encoded = serde_json::to_string_pretty(state).context("encoding T3 state JSON")?;
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    std::fs::write(&tmp, format!("{encoded}\n"))
        .with_context(|| format!("writing temporary T3 state `{}`", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| {
        format!(
            "replacing T3 state `{}` from `{}`",
            path.display(),
            tmp.display()
        )
    })
}

/// Computes the merge-debt report from persisted state and an optional git
/// first-parent commit count since `last_green_commit`.
pub(crate) fn debt_report(state: &T3State, git_merges: Option<u64>, threshold: u64) -> DebtReport {
    let threshold = threshold.max(1);
    let merges = git_merges.unwrap_or(state.merges_since_last_green);
    DebtReport {
        merges,
        threshold,
        alert: merges >= threshold,
        last_green_commit: state.last_green_commit.clone(),
    }
}

/// Increments persisted merge debt by 1 and returns the updated report.
pub(crate) fn record_merge(state_path: &Path, threshold: u64) -> Result<DebtReport> {
    let mut state = load_state(state_path)?;
    state.merges_since_last_green = state.merges_since_last_green.saturating_add(1);
    save_state(state_path, &state)?;
    Ok(debt_report(&state, None, threshold))
}

/// Records a green `T3` run at `commit` and resets merge debt to `0`.
pub(crate) fn record_green(
    state_path: &Path,
    commit: &str,
    mode: T3Mode,
    now: &str,
    threshold: u64,
) -> Result<DebtReport> {
    let state = T3State {
        last_green_commit: Some(commit.to_owned()),
        last_green_at: Some(now.to_owned()),
        merges_since_last_green: 0,
        last_mode: Some(mode.as_str().to_owned()),
    };
    save_state(state_path, &state)?;
    Ok(debt_report(&state, None, threshold))
}

/// Validates `T3` preflight invariants (`>= min_free_gb` free disk and unheld
/// `quiet share` lock) and computes the mode's execution plan.
pub(super) fn check_preflight(
    mode: T3Mode,
    available_free_gb: u64,
    min_free_gb: u64,
    lock_path: &Path,
    lock_held: bool,
    capacity: HostCapacity,
    cpus_override: Option<String>,
) -> Result<T3PreflightPlan> {
    if available_free_gb < min_free_gb {
        bail!(
            "T3 preflight refused: free disk is {available_free_gb} GB, below the {min_free_gb} GB floor (GOODFETCH_GATE_MIN_FREE_GB); free space before running `just t3-run`"
        );
    }
    if !lock_held {
        host::check_quiet_share_lock(lock_path)?;
    }

    let (overrides, phases) = match mode {
        T3Mode::QuietWindow => (
            BudgetOverrides {
                cores: Some(capacity.total_cpus.max(1)),
                cpus_spec: cpus_override,
                memory_high_gib: Some(capacity.total_memory_gib.max(1)),
            },
            QUIET_WINDOW_PHASES.to_vec(),
        ),
        T3Mode::DisjointCores => (
            BudgetOverrides {
                cores: Some(DISJOINT_CORES),
                cpus_spec: cpus_override,
                memory_high_gib: Some(DISJOINT_MEMORY_HIGH_GIB),
            },
            DISJOINT_CORES_PHASES.to_vec(),
        ),
    };

    let budget = host::compute_budget(capacity, overrides);
    Ok(T3PreflightPlan {
        mode,
        fail_fast: false,
        free_disk_gb: available_free_gb,
        min_free_gb,
        budget,
        phases,
    })
}

/// Queries free disk space in GiB on the filesystem hosting `path` (or its
/// nearest existing ancestor).
pub(crate) fn free_disk_gib(path: &Path) -> Result<u64> {
    let mut probe = path.to_path_buf();
    while !probe.exists() {
        if let Some(parent) = probe.parent() {
            if parent.as_os_str().is_empty() {
                probe = PathBuf::from(".");
                break;
            }
            probe = parent.to_path_buf();
        } else {
            probe = PathBuf::from(".");
            break;
        }
    }
    let output = Process::new("df")
        .args(["-Pk"])
        .arg(&probe)
        .output()
        .with_context(|| format!("checking free disk space for `{}`", probe.display()))?;
    if !output.status.success() {
        bail!(
            "`df -Pk {}` failed with status {}",
            probe.display(),
            output.status
        );
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let data_line = text
        .lines()
        .nth(1)
        .with_context(|| format!("unexpected `df -Pk` output for `{}`", probe.display()))?;
    let available_kib: u64 = data_line
        .split_whitespace()
        .nth(3)
        .with_context(|| format!("missing available blocks in `df -Pk`: {data_line}"))?
        .parse()
        .with_context(|| format!("parsing available blocks from `df -Pk`: {data_line}"))?;
    Ok(available_kib / 1_048_576)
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
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!("unix:{secs}")
}

pub(crate) fn run(command: Command, environment: &Environment) -> Result<ExitCode> {
    let root = environment.root.as_path();
    match command {
        Command::Debt {
            records,
            git_ref,
            threshold,
            kv,
        } => {
            let state_path = state_path_in(&environment.path(&records));
            let state = load_state(&state_path)?;
            let git_count = state
                .last_green_commit
                .as_deref()
                .zip(git_ref.as_deref())
                .and_then(|(commit, reference)| git_first_parent_merges(root, commit, reference));
            let report = debt_report(&state, git_count, threshold);
            if kv {
                output::line(&report.render_kv());
            } else {
                output::line(&report.summary_line());
            }
        }
        Command::RecordMerge { records, threshold } => {
            let state_path = state_path_in(&environment.path(&records));
            let report = record_merge(&state_path, threshold)?;
            output::line(&report.summary_line());
        }
        Command::RecordGreen {
            records,
            commit,
            mode,
            now,
            threshold,
        } => {
            let state_path = state_path_in(&environment.path(&records));
            let timestamp = now.unwrap_or_else(utc_now_iso);
            let report = record_green(&state_path, &commit, mode, &timestamp, threshold)?;
            output::line(&report.summary_line());
        }
        Command::LastGreen { records } => {
            let state_path = state_path_in(&environment.path(&records));
            let state = load_state(&state_path)?;
            if let Some(commit) = state.last_green_commit {
                output::line(&commit);
            }
        }
        Command::Preflight {
            mode,
            target_dir,
            min_free_gb,
            quiet_share_lock,
            lock_held,
            cpus,
        } => {
            let resolved_target = environment.path(&target_dir);
            let available_free_gb = free_disk_gib(&resolved_target)?;
            let lock_path = if let Some(path) = quiet_share_lock {
                environment.path(&path)
            } else {
                let common = git::line(
                    root,
                    &["rev-parse", "--path-format=absolute", "--git-common-dir"],
                )
                .map_or_else(|_| root.join("target"), PathBuf::from);
                common.join(DEFAULT_QUIET_SHARE_LOCK_FILE)
            };
            let plan = check_preflight(
                mode,
                available_free_gb,
                min_free_gb,
                &lock_path,
                lock_held,
                host::detect_host_capacity(),
                cpus,
            )?;
            output::line(&plan.render_kv());
        }
    }
    Ok(ExitCode::SUCCESS)
}
