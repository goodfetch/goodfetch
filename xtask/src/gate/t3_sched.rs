//! Two-lane Rust DAG `T3` scheduler (`xtask gate t3 schedule`) and `PR-E`
//! `fuzz-run` fold beside `constrained-shuffled` (ADR 0135, ADR 0067, spec W2-D).
//!
//! Pure scheduling layer built directly on [`super::dag::TokenPool`] and
//! [`super::dag::schedule_dag_with_pool`]:
//! - Computes proportional dynamic CPU splits from detected granted CPUs `C`
//!   and `MemAvailable`, falling back cleanly to `serial` when `C < 12`,
//!   `MemAvailable` is below the two-lane reservation, or Linux cgroup v2
//!   `cpuset` delegation is unavailable (no `taskset -c` fallback, no
//!   macOS/Windows lane overlap, no POSIX shared jobserver FIFO).
//! - Supports `--schedule serial|lanes|lanes-fold` (`serial` default),
//!   `--serial` alias, and `--print-plan`.
//! - Performs phase-boundary `AllowedCPUs` expansion only when a sibling lane
//!   permanently empties (never mutating an already-running test phase), plus
//!   one declared demand-downgrade callback consuming `perf`'s
//!   `goodfetch-perf-tail-active <=2` marker.
//! - Enforces start-only resource veto guards (`MemAvailable`, lane's own
//!   cgroup `memory.pressure`, free disk above floor + expected incremental
//!   growth), delaying start up to 10 minutes while another phase runs; once
//!   alone (`running_count == 0`), soft RAM/PSI vetoes proceed with a warning
//!   while hard disk-floor violations fail closed without spawning (unless
//!   opted out via `min_free_disk_gb == 0`; never killing a running node).
//!
//! Size: split cleanly into pure model/planning (`t3_sched.rs`), OS execution
//! and cgroup/signal teardown (`t3_sched/exec.rs`), and unit/property tests
//! (`t3_sched/tests.rs`).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous and reads host env/fs/processes directly; blocking bans target async crates (STYLE.md)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "xtask is a synchronous CLI tool outside loom-tested async crates (STYLE.md)"
)]

mod exec;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};

use super::dag::{
    AdmissionDecision, DagNode, ExclusiveToken, FatalGateError, PlanHeader, RawExecutionResult,
    ResourceDemand, SchedulerConfig, StepExecutionRequest, StepExecutor, StepOutcome,
    schedule_dag_with_pool,
};
use super::steps::{Kind, Stage};
use super::t3_common::T3Mode;
use crate::environment::Environment;
use crate::output;

/// Minimum granted CPU count required for 2-lane overlap.
pub(crate) const MIN_TWO_LANE_CPUS: usize = 12;
/// Minimum granted CPU count required for `PR-E` folding `fuzz-run` beside
/// `constrained-shuffled` (`0-7` + `8..C-1`).
pub(crate) const MIN_FOLD_CPUS: usize = 16;
/// Fixed core grant for `constrained-shuffled` during `lanes-fold`.
pub(crate) const FOLD_CONSTRAINED_CPUS: usize = 8;
/// Minimum core grant for Lane M (`max(4, floor(C * 0.25))`).
pub(crate) const MIN_LANE_M_CPUS: usize = 4;
/// Maximum expected remaining duration for an in-flight `constrained-shuffled`
/// phase before `fuzz-run` waits to run solo on all granted CPUs instead of
/// folding onto 24 cores (9.9m fold-wait).
pub(crate) const FUZZ_FOLD_WAIT_THRESHOLD_SECS: u64 = 600;
/// Default `MemAvailable` headroom margin required above a node's anonymous
/// memory reservation (`MemAvailable >= node_anon + 8 GiB`).
pub(crate) const DEFAULT_MEM_HEADROOM_GIB: u64 = 8;
/// Default minimum `MemAvailable` required to enable 2-lane overlap
/// (`nextest-t3` 8 GiB + `fuzz-build` 6 GiB + 8 GiB headroom = 22 GiB).
pub(crate) const DEFAULT_MIN_TWO_LANE_MEM_GIB: u64 = 22;
/// Default lane-local cgroup `memory.pressure` `some avg10` cap in hundredths
/// of a percent (`2000` = `20.00`).
pub(crate) const DEFAULT_PSI_MEMORY_MAX_HUNDREDTHS: u32 = 2000;
/// Default maximum start-only veto delay in seconds (`10 min`).
pub(crate) const DEFAULT_VETO_MAX_WAIT_SECS: u64 = 600;
/// Default total `GOODFETCH_FUZZ_SECONDS` budget for `deep` mode matching
/// `ci/fuzz-nightly.sh` (`3600`).
pub(crate) const DEFAULT_FUZZ_DEEP_TOTAL_SECS: u64 = 3600;
/// Default base `GOODFETCH_FUZZ_TARGET_SECONDS` for `quick` mode.
pub(crate) const DEFAULT_FUZZ_QUICK_TARGET_SECS: u64 = 600;
/// Fallback fuzz target count used only outside a tracked git workspace or in
/// synthetic unit fixtures when no `cargo-fuzz = true` manifests are found.
pub(crate) const FALLBACK_FUZZ_TARGET_COUNT: usize = 33;
/// Minimum available host memory (GiB) required before `lanes-fold` opts into
/// up-to-1.5x single-round `fuzz-run` oversubscription (`23.01 GiB` peak RSS
/// across 33 targets + `constrained-shuffled` + headroom).
pub(crate) const MIN_FUZZ_SINGLE_ROUND_MEM_GIB: u64 = 48;
/// Reference host core count at which unscaled Lane M base timeouts apply.
pub(crate) const REFERENCE_HOST_CORES: usize = 32;
/// Tail-active marker emitted by `xtask::perf::measure::TAIL_ACTIVE_MARKER`.
pub(crate) const PERF_TAIL_ACTIVE_MARKER: &str = "goodfetch-perf-tail-active <=2";
/// Core demand retained by `perf` once [`PERF_TAIL_ACTIVE_MARKER`] fires.
pub(crate) const PERF_TAIL_CORES: usize = 2;
/// Default systemd user slice holding sibling T3 lane scopes.
pub(crate) const DEFAULT_GATE_SLICE: &str = "goodfetch-gate.slice";
/// Freshness window for a lane's last-sampled scope `memory.pressure` `avg10`.
pub(crate) const LANE_PSI_FRESHNESS: Duration = Duration::from_secs(10);

/// Schedule mode selected for `just t3-run` / `xtask gate t3 schedule`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum ScheduleMode {
    /// Legacy strict serial phase order (default until 3x3 A/A parity passes).
    #[default]
    Serial,
    /// Two disjoint-cpuset sibling scopes (Lane T functional + Lane M metrology/fuzz-build),
    /// followed by exclusive `fuzz-run -> junit-scan`.
    Lanes,
    /// Like `lanes`, plus `PR-E` folding `fuzz-run` on `8..C-1` concurrently with
    /// `constrained-shuffled` on `0-7` when `C >= 16`.
    LanesFold,
}

impl ScheduleMode {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Serial => "serial",
            Self::Lanes => "lanes",
            Self::LanesFold => "lanes-fold",
        }
    }
}

/// Fuzzing intensity passed to `xtask gate t3 schedule`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum FuzzScope {
    Off,
    Replay,
    Quick,
    #[default]
    Deep,
}

impl FuzzScope {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Replay => "replay",
            Self::Quick => "quick",
            Self::Deep => "deep",
        }
    }
}

/// `xtask perf` scope passed to `xtask gate t3 schedule`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum PerfScope {
    Quick,
    #[default]
    Full,
}

impl PerfScope {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Quick => "quick",
            Self::Full => "full",
        }
    }
}

/// Execution lane ownership for a T3 DAG node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Lane {
    T,
    M,
    Exclusive,
}

impl Lane {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::T => "T",
            Self::M => "M",
            Self::Exclusive => "exclusive",
        }
    }
}

/// Non-empty validated set of logical CPU IDs, formatted in canonical Linux
/// `cpuset` list syntax (e.g. `0-23`, `24-31`, `0-7,16-23`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CpuSet {
    cpus: Vec<usize>,
}

impl CpuSet {
    /// Builds a contiguous range `[start, end_inclusive]`.
    pub(crate) fn range(start: usize, end_inclusive: usize) -> Result<Self> {
        ensure!(
            start <= end_inclusive,
            "invalid CPU range `{start}-{end_inclusive}`: start exceeds end"
        );
        Ok(Self {
            cpus: (start..=end_inclusive).collect(),
        })
    }

    /// Builds `0..(count - 1)`.
    pub(crate) fn zero_to(count: usize) -> Result<Self> {
        ensure!(count >= 1, "CPU count must be at least 1");
        Self::range(0, count - 1)
    }

    /// Wraps a non-empty list of CPU indices into a sorted, deduplicated set.
    pub(super) fn from_cpus(cpus: Vec<usize>) -> Option<Self> {
        let deduped: Vec<usize> = cpus
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        (!deduped.is_empty()).then_some(Self { cpus: deduped })
    }

    /// Parses Linux cpuset syntax such as `"0-23"`, `"24-31"`, or `"0-7,16-23"`.
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        ensure!(!trimmed.is_empty(), "CPU set cannot be empty");
        let mut set = BTreeSet::new();
        for part in trimmed.split(',') {
            let token = part.trim();
            ensure!(!token.is_empty(), "empty CPU range entry in `{trimmed}`");
            if let Some((a, b)) = token.split_once('-') {
                let start: usize = a
                    .trim()
                    .parse()
                    .with_context(|| format!("invalid CPU range start in `{token}`"))?;
                let end: usize = b
                    .trim()
                    .parse()
                    .with_context(|| format!("invalid CPU range end in `{token}`"))?;
                ensure!(
                    start <= end,
                    "inverted CPU range `{token}` in `{trimmed}` (start > end)"
                );
                ensure!(
                    end.saturating_sub(start) < 4096,
                    "CPU range `{token}` exceeds sanity bound (4096 CPUs)"
                );
                for cpu in start..=end {
                    set.insert(cpu);
                }
            } else {
                let cpu: usize = token
                    .parse()
                    .with_context(|| format!("invalid CPU id `{token}` in `{trimmed}`"))?;
                set.insert(cpu);
            }
        }
        ensure!(!set.is_empty(), "CPU set `{trimmed}` resolved to zero CPUs");
        Ok(Self {
            cpus: set.into_iter().collect(),
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.cpus.len()
    }

    pub(crate) fn is_disjoint(&self, other: &Self) -> bool {
        let mut i = 0;
        let mut j = 0;
        while i < self.cpus.len() && j < other.cpus.len() {
            match self.cpus[i].cmp(&other.cpus[j]) {
                std::cmp::Ordering::Equal => return false,
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
            }
        }
        true
    }

    pub(crate) fn is_subset_of(&self, universe: &Self) -> bool {
        self.cpus
            .iter()
            .all(|cpu| universe.cpus.binary_search(cpu).is_ok())
    }

    /// Returns the highest `n` CPUs from this set.
    pub(crate) fn top_n(&self, n: usize) -> Option<Self> {
        if n == 0 || n > self.cpus.len() {
            return None;
        }
        let start = self.cpus.len() - n;
        Some(Self {
            cpus: self.cpus[start..].to_vec(),
        })
    }

    /// Returns the lowest `n` CPUs from this set.
    pub(crate) fn bottom_n(&self, n: usize) -> Option<Self> {
        if n == 0 || n > self.cpus.len() {
            return None;
        }
        Some(Self {
            cpus: self.cpus[..n].to_vec(),
        })
    }

    /// Returns `universe \ self`, or `None` when the complement is empty.
    pub(crate) fn complement_in(&self, universe: &Self) -> Option<Self> {
        let rest: Vec<usize> = universe
            .cpus
            .iter()
            .copied()
            .filter(|cpu| self.cpus.binary_search(cpu).is_err())
            .collect();
        (!rest.is_empty()).then_some(Self { cpus: rest })
    }

    /// Formats canonically in Linux cpuset syntax (e.g. `0-23`, `0-7,16-23`).
    pub(crate) fn format_spec(&self) -> String {
        let mut out = String::new();
        let mut idx = 0;
        while idx < self.cpus.len() {
            let start = self.cpus[idx];
            let mut end = start;
            while idx + 1 < self.cpus.len() && self.cpus[idx + 1] == end + 1 {
                idx += 1;
                end = self.cpus[idx];
            }
            if !out.is_empty() {
                out.push(',');
            }
            if start == end {
                let _ = write!(out, "{start}");
            } else {
                let _ = write!(out, "{start}-{end}");
            }
            idx += 1;
        }
        out
    }
}

impl fmt::Display for CpuSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_spec())
    }
}

/// Parsed override for `GOODFETCH_GATE_RUNTIME_T3_LANE_M_CPUS`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LaneMOverride {
    /// Reserve the top `n` granted CPUs for Lane M.
    Count(usize),
    /// Reserve an explicit subset of granted CPUs for Lane M.
    Explicit(CpuSet),
}

impl LaneMOverride {
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        ensure!(
            !trimmed.is_empty(),
            "GOODFETCH_GATE_RUNTIME_T3_LANE_M_CPUS cannot be empty"
        );
        if !trimmed.contains('-') && !trimmed.contains(',') {
            let count: usize = trimmed.parse().with_context(|| {
                format!("invalid GOODFETCH_GATE_RUNTIME_T3_LANE_M_CPUS `{trimmed}`")
            })?;
            ensure!(
                count >= 1,
                "GOODFETCH_GATE_RUNTIME_T3_LANE_M_CPUS count must be >= 1"
            );
            return Ok(Self::Count(count));
        }
        Ok(Self::Explicit(CpuSet::parse(trimmed).with_context(
            || format!("invalid GOODFETCH_GATE_RUNTIME_T3_LANE_M_CPUS `{trimmed}`"),
        )?))
    }
}

/// Lane cgroup `MemoryHigh` configuration. Defaults to [`Self::Unbounded`]
/// (`systemd-run` `MemoryHigh=infinity`, kernel cgroup `max`) so large clean
/// page caches (e.g. 69 GiB observed on CCX53) are never throttled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum MemoryHighLimit {
    #[default]
    Unbounded,
    Gib(u64),
}

impl MemoryHighLimit {
    pub(crate) fn parse(raw: &str, var_name: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("max") || trimmed.eq_ignore_ascii_case("infinity") {
            return Ok(Self::Unbounded);
        }
        let stripped = trimmed
            .strip_suffix('G')
            .or_else(|| trimmed.strip_suffix('g'))
            .unwrap_or(trimmed);
        let gib: u64 = stripped.parse().with_context(|| {
            format!("invalid {var_name} `{trimmed}` (expected positive GiB integer, `max`, or `infinity`)")
        })?;
        ensure!(
            gib >= 1,
            "{var_name} must be >= 1 GiB (or `max`/`infinity`)"
        );
        Ok(Self::Gib(gib))
    }

    /// Property value accepted by `systemd-run -p MemoryHigh=<value>`.
    /// Note: systemd parses `infinity` (not `max`, which systemd 259 rejects).
    pub(crate) fn systemd_value(self) -> String {
        match self {
            Self::Unbounded => "infinity".to_owned(),
            Self::Gib(gib) => format!("{gib}G"),
        }
    }

    /// Human-readable display (`max` for unbounded, `<N>G` for GiB cap).
    pub(crate) fn display_value(self) -> String {
        match self {
            Self::Unbounded => "max".to_owned(),
            Self::Gib(gib) => format!("{gib}G"),
        }
    }
}

/// Computed disjoint CPU partition for 2-lane scheduling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LaneSplit {
    pub(crate) universe: CpuSet,
    pub(crate) lane_t: CpuSet,
    pub(crate) lane_m: CpuSet,
    pub(crate) fold_constrained: Option<CpuSet>,
    pub(crate) fold_fuzz: Option<CpuSet>,
}

/// Pure metadata for one scheduled T3 phase node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct T3NodeSpec {
    pub(crate) name: String,
    pub(crate) lane: Lane,
    pub(crate) depends_on: Vec<String>,
    pub(crate) tokens: Vec<ExclusiveToken>,
    pub(crate) anon_reservation_gib: u64,
    pub(crate) expected_disk_growth_gb: u64,
    pub(crate) base_timeout_s: u64,
    pub(crate) scaled_timeout_s: u64,
    pub(crate) has_timeout_override: bool,
    pub(crate) kill_after_s: u64,
    pub(crate) planned_cpus: CpuSet,
    pub(crate) pre_skipped_reason: Option<String>,
    pub(crate) fuzz_target_seconds: Option<u64>,
    pub(crate) fuzz_allow_single_round: bool,
    pub(crate) is_exclusive_host: bool,
}

/// Inputs required to resolve a [`T3SchedulePlan`] deterministically.
#[derive(Clone, Debug)]
pub(crate) struct PlanInput {
    pub(crate) mode: T3Mode,
    pub(crate) requested_schedule: ScheduleMode,
    pub(crate) fuzz_mode: FuzzScope,
    pub(crate) perf_mode: PerfScope,
    pub(crate) universe: CpuSet,
    pub(crate) mem_available_gib: u64,
    pub(crate) min_two_lane_mem_gib: u64,
    pub(crate) cgroup_cpuset_available: bool,
    pub(crate) cgroup_unavailable_reason: Option<String>,
    pub(crate) lane_m_override: Option<LaneMOverride>,
    pub(crate) lane_t_memory_high: MemoryHighLimit,
    pub(crate) lane_m_memory_high: MemoryHighLimit,
    pub(crate) caller_fuzz_target_seconds: Option<u64>,
    pub(crate) caller_fuzz_seconds: Option<u64>,
    pub(crate) fuzz_target_count: usize,
    pub(crate) global_timeout_override_s: Option<u64>,
    pub(crate) per_phase_timeout_overrides_s: BTreeMap<String, u64>,
    pub(crate) slice: String,
}

/// Complete resolved schedule plan shared by `--print-plan` and execution.
#[derive(Clone, Debug)]
pub(crate) struct T3SchedulePlan {
    pub(crate) mode: T3Mode,
    pub(crate) fuzz_mode: FuzzScope,
    pub(crate) perf_mode: PerfScope,
    pub(crate) requested_schedule: ScheduleMode,
    pub(crate) effective_schedule: ScheduleMode,
    pub(crate) fold_active: bool,
    pub(crate) fallback_notes: Vec<String>,
    pub(crate) universe: CpuSet,
    pub(crate) mem_available_gib: u64,
    pub(crate) min_two_lane_mem_gib: u64,
    pub(crate) split: Option<LaneSplit>,
    pub(crate) lane_t_memory_high: MemoryHighLimit,
    pub(crate) lane_m_memory_high: MemoryHighLimit,
    pub(crate) caller_fuzz_target_seconds: Option<u64>,
    pub(crate) caller_fuzz_seconds: Option<u64>,
    pub(crate) fuzz_target_count: usize,
    pub(crate) slice: String,
    pub(crate) nodes: Vec<T3NodeSpec>,
    pub(crate) dag_nodes: Vec<DagNode>,
}

/// Runtime CPU/timeout/fuzz grant resolved at a phase's exact start boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedNodeGrant {
    pub(crate) cpus: CpuSet,
    pub(crate) cores: usize,
    pub(crate) timeout_s: u64,
    pub(crate) kill_after_s: u64,
    pub(crate) fuzz_target_seconds: Option<u64>,
    pub(crate) fuzz_allow_single_round: bool,
    pub(crate) expanded: bool,
    pub(crate) folded: bool,
    pub(crate) constrained_cpus: Option<usize>,
    pub(crate) memory_high: MemoryHighLimit,
}

/// Record of when and how each phase was admitted (realized schedule log).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RealizedStart {
    pub(crate) phase: String,
    pub(crate) lane: Lane,
    pub(crate) cpus: CpuSet,
    pub(crate) cores: usize,
    pub(crate) timeout_s: u64,
    pub(crate) fuzz_target_seconds: Option<u64>,
    pub(crate) expanded: bool,
    pub(crate) folded: bool,
}

/// Event emitted once when `perf` announces [`PERF_TAIL_ACTIVE_MARKER`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DemandDowngradeEvent {
    pub(crate) phase: String,
    pub(crate) from_cores: usize,
    pub(crate) to_cores: usize,
    pub(crate) narrowed_cpus: Option<CpuSet>,
}

/// Single declared demand-downgrade observer callback.
pub(crate) type DemandDowngradeCallback = Arc<dyn Fn(&DemandDowngradeEvent) + Send + Sync>;

/// Point-in-time host & lane-local resource metrics for start-only veto checks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ResourceSample {
    pub(crate) mem_available_gib: Option<u64>,
    /// Lane's own cgroup `memory.pressure` `some avg10` in hundredths of `%`.
    /// Never populated from system-wide `/proc/pressure/memory`.
    pub(crate) lane_psi_some_avg10_hundredths: Option<u32>,
    pub(crate) free_root_disk_gb: Option<u64>,
    pub(crate) free_target_disk_gb: Option<u64>,
}

/// Configuration thresholds for start-only resource veto guards.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct VetoPolicy {
    pub(crate) mem_headroom_gib: u64,
    pub(crate) psi_memory_max_hundredths: u32,
    pub(crate) min_free_disk_gb: u64,
    pub(crate) max_wait: Duration,
}

impl Default for VetoPolicy {
    fn default() -> Self {
        Self {
            mem_headroom_gib: DEFAULT_MEM_HEADROOM_GIB,
            psi_memory_max_hundredths: DEFAULT_PSI_MEMORY_MAX_HUNDREDTHS,
            min_free_disk_gb: super::budget::DEFAULT_MIN_FREE_GB,
            max_wait: Duration::from_secs(DEFAULT_VETO_MAX_WAIT_SECS),
        }
    }
}

/// Outcome of evaluating start-only resource veto guards for one ready node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum VetoOutcome {
    Admit,
    AdmitAloneWithWarning(String),
    AdmitAfterTimeoutAlone(String),
    Defer(String),
    FailClosed(String),
}

/// Stateful per-node tracker for start-only veto delays.
#[derive(Debug, Default)]
pub(crate) struct VetoTracker {
    policy: VetoPolicy,
    first_veto_at: BTreeMap<String, Duration>,
    last_reason: BTreeMap<String, String>,
    timed_out_waiting_alone: BTreeSet<String>,
}

impl VetoTracker {
    pub(crate) fn new(policy: VetoPolicy) -> Self {
        Self {
            policy,
            ..Self::default()
        }
    }

    /// Evaluates start-only veto guards for `spec` at monotonic `now`.
    ///
    /// - Never kills any running node.
    /// - When `running_count == 0` (the node's lane is alone):
    ///   - Hard disk-floor violations (`free_root` or `free_target` below
    ///     `min_free_disk_gb + expected_disk_growth_gb` when `min_free_disk_gb > 0`)
    ///     ALWAYS fail closed (`VetoOutcome::FailClosed`), never admitting solo
    ///     work past the floor into ENOSPC (`#4492`).
    ///   - Soft RAM/PSI concurrency vetoes admit alone (`AdmitAloneWithWarning`
    ///     or `AdmitAfterTimeoutAlone`) so solo work is never deadlocked.
    /// - When `running_count > 0`, defers up to `policy.max_wait` (default 10
    ///   min) so running sibling lanes can finish and free RAM or transient
    ///   disk (such as `target/stress-base`); if the condition clears before
    ///   `max_wait`, admits concurrently; once `max_wait` elapses, keeps
    ///   holding until `running_count == 0` and then re-evaluates alone.
    pub(crate) fn evaluate(
        &mut self,
        spec: &T3NodeSpec,
        sample: ResourceSample,
        running_count: usize,
        now: Duration,
    ) -> (VetoOutcome, bool) {
        let hard_disk = hard_disk_veto_reason(spec, sample, self.policy);
        let soft = soft_resource_veto_reason(spec, sample, self.policy);
        if running_count == 0 {
            let timed_out = self.timed_out_waiting_alone.remove(&spec.name);
            self.first_veto_at.remove(&spec.name);
            self.last_reason.remove(&spec.name);
            if let Some(disk_reason) = hard_disk {
                return (VetoOutcome::FailClosed(disk_reason), true);
            }
            return match (timed_out, soft) {
                (true, Some(r)) => (VetoOutcome::AdmitAfterTimeoutAlone(r), true),
                (true, None) => (
                    VetoOutcome::AdmitAfterTimeoutAlone(
                        "pressure cleared while waiting".to_owned(),
                    ),
                    true,
                ),
                (false, Some(r)) => (VetoOutcome::AdmitAloneWithWarning(r), true),
                (false, None) => (VetoOutcome::Admit, false),
            };
        }

        if self.timed_out_waiting_alone.contains(&spec.name) {
            let msg = format!(
                "veto timeout ({}s) reached; waiting for sibling lane to finish",
                self.policy.max_wait.as_secs()
            );
            let changed = self.record_reason(&spec.name, &msg);
            return (VetoOutcome::Defer(msg), changed);
        }

        let Some(reason) = hard_disk.or(soft) else {
            self.first_veto_at.remove(&spec.name);
            self.last_reason.remove(&spec.name);
            return (VetoOutcome::Admit, false);
        };

        let first = *self.first_veto_at.entry(spec.name.clone()).or_insert(now);
        if now.saturating_sub(first) >= self.policy.max_wait {
            self.timed_out_waiting_alone.insert(spec.name.clone());
            let msg = format!(
                "veto persisted {}s ({reason}); will run once lane is alone",
                self.policy.max_wait.as_secs()
            );
            let changed = self.record_reason(&spec.name, &msg);
            return (VetoOutcome::Defer(msg), changed);
        }
        let changed = self.record_reason(&spec.name, &reason);
        (VetoOutcome::Defer(reason), changed)
    }

    fn record_reason(&mut self, name: &str, reason: &str) -> bool {
        match self.last_reason.get(name) {
            Some(prev) if prev == reason => false,
            _ => {
                self.last_reason.insert(name.to_owned(), reason.to_owned());
                true
            }
        }
    }
}

/// Hard disk-floor check (`#4492`): fails closed when free disk on `/` or the
/// target filesystem drops below `min_free_disk_gb + expected_disk_growth_gb`.
/// A `min_free_disk_gb` of `0` disables the floor (matching `GOODFETCH_GATE_MIN_FREE_GB=0`).
fn hard_disk_veto_reason(
    spec: &T3NodeSpec,
    sample: ResourceSample,
    policy: VetoPolicy,
) -> Option<String> {
    if policy.min_free_disk_gb == 0 {
        return None;
    }
    let required_disk = policy
        .min_free_disk_gb
        .saturating_add(spec.expected_disk_growth_gb);
    if let Some(free_root) = sample.free_root_disk_gb
        && free_root < required_disk
    {
        return Some(format!(
            "free disk on / is {free_root} GiB < required {required_disk} GiB (floor {} + growth {})",
            policy.min_free_disk_gb, spec.expected_disk_growth_gb
        ));
    }
    if let Some(free_target) = sample.free_target_disk_gb
        && free_target < required_disk
    {
        return Some(format!(
            "free disk on target fs is {free_target} GiB < required {required_disk} GiB (floor {} + growth {})",
            policy.min_free_disk_gb, spec.expected_disk_growth_gb
        ));
    }
    None
}

/// Soft RAM headroom and lane-local cgroup memory PSI concurrency check.
fn soft_resource_veto_reason(
    spec: &T3NodeSpec,
    sample: ResourceSample,
    policy: VetoPolicy,
) -> Option<String> {
    let required_mem = spec
        .anon_reservation_gib
        .saturating_add(policy.mem_headroom_gib);
    if let Some(avail) = sample.mem_available_gib
        && avail < required_mem
    {
        return Some(format!(
            "MemAvailable={avail} GiB < required {required_mem} GiB (anon {} + headroom {})",
            spec.anon_reservation_gib, policy.mem_headroom_gib
        ));
    }
    if let Some(psi) = sample.lane_psi_some_avg10_hundredths
        && psi >= policy.psi_memory_max_hundredths
    {
        return Some(format!(
            "lane {} cgroup memory.pressure some avg10={:.2} >= max {:.2}",
            spec.lane.as_str(),
            f64::from(psi) / 100.0,
            f64::from(policy.psi_memory_max_hundredths) / 100.0,
        ));
    }
    None
}

/// Default proportional Lane M core count: `max(4, floor(C * 0.25))`.
pub(crate) fn default_lane_m_count(total_cpus: usize) -> usize {
    (total_cpus / 4).max(MIN_LANE_M_CPUS)
}

/// Returns whether `ci/fuzz-nightly.sh`'s `compute_fuzz_schedule` runs all
/// `target_count` fuzz targets in a single oversubscribed round sharing
/// `fuzz_cpus` cores (`lanes = target_count > fuzz_cpus`, `rounds = 1`).
pub(crate) fn fuzz_runs_shared_single_round(
    fuzz_cpus: usize,
    target_count: usize,
    allow_single_round: bool,
) -> bool {
    let fuzz_cpus = fuzz_cpus.max(1);
    if target_count <= fuzz_cpus {
        return false;
    }
    let oversub_slack = (fuzz_cpus / 8).max(2);
    if target_count <= fuzz_cpus.saturating_add(oversub_slack) {
        return true;
    }
    allow_single_round && target_count.saturating_mul(2) <= fuzz_cpus.saturating_mul(3)
}

/// Scales `GOODFETCH_FUZZ_TARGET_SECONDS` only when `fuzz-run` shares
/// `fuzz_cpus` across all `target_count` targets in one oversubscribed round
/// (`lanes = target_count > fuzz_cpus`, `rounds = 1`).
///
/// When every active target gets a dedicated core (either `fuzz_cpus >=
/// target_count` or a multi-round schedule where `lanes = fuzz_cpus`), scaling
/// up would double-count wall time and burn extra CPU-seconds per target, so
/// `base_secs` is returned unchanged.
pub(crate) fn scale_fuzz_target_seconds(
    base_secs: u64,
    total_cpus: usize,
    fuzz_cpus: usize,
    target_count: usize,
    allow_single_round: bool,
) -> u64 {
    if !fuzz_runs_shared_single_round(fuzz_cpus, target_count, allow_single_round) {
        return base_secs;
    }
    let ref_effective_cpus = total_cpus.min(target_count).max(1);
    let denom = u64::try_from(fuzz_cpus.max(1)).unwrap_or(1);
    let numerator = base_secs.saturating_mul(u64::try_from(ref_effective_cpus).unwrap_or(1));
    numerator.div_ceil(denom).max(base_secs)
}

/// Scales the outer `fuzz-run` phase wall-clock timeout by `ceil(base * C / fuzz_cpus)`
/// so both shared-round and multi-round folded runs retain headroom.
pub(crate) fn scale_fuzz_phase_timeout_seconds(
    base_timeout_s: u64,
    total_cpus: usize,
    fuzz_cpus: usize,
) -> u64 {
    let denom = u64::try_from(fuzz_cpus.max(1)).unwrap_or(1);
    let numerator = base_timeout_s.saturating_mul(u64::try_from(total_cpus.max(1)).unwrap_or(1));
    numerator.div_ceil(denom).max(base_timeout_s)
}

/// Smoothly scales a Lane M phase timeout when granted fewer than
/// [`REFERENCE_HOST_CORES`] (32) cores using `ceil(base * (g + 32) / (2 * g))`,
/// clamped to `[base, 4 * base]` (1.0x at 32, 1.5x at 16, 2.5x at 8, 4.0x at 4).
pub(crate) fn scale_lane_m_timeout_seconds(base_secs: u64, granted_cpus: usize) -> u64 {
    if granted_cpus >= REFERENCE_HOST_CORES {
        return base_secs;
    }
    let g = u64::try_from(granted_cpus.max(1)).unwrap_or(1);
    let ref_c = u64::try_from(REFERENCE_HOST_CORES).unwrap_or(32);
    let scaled = base_secs
        .saturating_mul(g.saturating_add(ref_c))
        .div_ceil(2_u64.saturating_mul(g));
    scaled.clamp(base_secs, base_secs.saturating_mul(4))
}

/// Computes `constrained.sh --t3`'s `reduced_cpus` from host total CPUs `C`
/// (`min(8, max(2, C / 2))`) so running inside an `AllowedCPUs=0-7` scope never
/// halves `8 -> 4` a second time.
pub(crate) fn constrained_target_cpus(host_cpus: usize) -> usize {
    (host_cpus / 2).clamp(2, FOLD_CONSTRAINED_CPUS)
}

/// Parses `some avg10=<float>` from a Linux cgroup v2 `memory.pressure` file
/// into exact hundredths of a percent (e.g. `4.28` -> `428`).
#[cfg(test)]
pub(crate) fn parse_psi_some_avg10_hundredths(text: &str) -> Option<u32> {
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("some ") else {
            continue;
        };
        for token in rest.split_whitespace() {
            if let Some(raw) = token.strip_prefix("avg10=") {
                return parse_hundredths(raw);
            }
        }
    }
    None
}

/// Parses a non-negative decimal number with up to 2 fractional digits into
/// exact hundredths (e.g. `"20"` -> `2000`, `"4.28"` -> `428`, `"4.5"` -> `450`).
pub(crate) fn parse_hundredths(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (whole_str, frac_str) = match trimmed.split_once('.') {
        Some((w, f)) => (w, f),
        None => (trimmed, ""),
    };
    let whole: u32 = whole_str.parse().ok()?;
    if !frac_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let frac: u32 = match frac_str.len() {
        0 => 0,
        1 => frac_str.parse::<u32>().ok()? * 10,
        _ => frac_str[..2].parse::<u32>().ok()?,
    };
    whole.checked_mul(100)?.checked_add(frac)
}

pub(crate) use crate::environment::parse_mem_available_gib;

/// Counts tracked `[[bin]]` targets across `fuzz/Cargo.toml` and
/// `*/fuzz/Cargo.toml` manifests that declare `cargo-fuzz = true`, matching
/// `ci/fuzz-nightly.sh#discover_fuzz_targets` and `ci/t3-run.sh`.
pub(crate) fn try_discover_fuzz_target_count(root: &std::path::Path) -> Option<usize> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "--", "fuzz/Cargo.toml", "*/fuzz/Cargo.toml"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    let mut count = 0usize;
    for rel in stdout.lines().filter(|l| !l.is_empty()) {
        let Ok(contents) = std::fs::read_to_string(root.join(rel)) else {
            continue;
        };
        if !contents
            .lines()
            .any(|line| line.starts_with("cargo-fuzz = true"))
        {
            continue;
        }
        let mut in_bin = false;
        for line in contents.lines() {
            if line.starts_with("[[bin]]") {
                in_bin = true;
                continue;
            }
            if line.starts_with('[') {
                in_bin = false;
                continue;
            }
            if in_bin
                && let Some(rest) = line.strip_prefix("name")
                && let Some(rest) = rest.trim_start().strip_prefix('=')
                && let Some(rest) = rest.trim_start().strip_prefix('"')
                && let Some((name, _)) = rest.split_once('"')
                && !name.is_empty()
            {
                count += 1;
            }
        }
    }
    (count > 0).then_some(count)
}

/// Discovers the workspace's tracked `cargo-fuzz = true` binary target count,
/// falling back to [`FALLBACK_FUZZ_TARGET_COUNT`] only outside a workspace or
/// when zero targets are tracked.
pub(crate) fn discover_fuzz_target_count(root: &std::path::Path) -> usize {
    try_discover_fuzz_target_count(root).unwrap_or(FALLBACK_FUZZ_TARGET_COUNT)
}

pub(crate) fn base_fuzz_target_seconds(
    fuzz_mode: FuzzScope,
    total_cpus: usize,
    fuzz_target_count: usize,
    caller_target_seconds: Option<u64>,
    caller_fuzz_seconds: Option<u64>,
) -> Option<u64> {
    match fuzz_mode {
        FuzzScope::Off | FuzzScope::Replay => None,
        FuzzScope::Quick => Some(caller_target_seconds.unwrap_or(DEFAULT_FUZZ_QUICK_TARGET_SECS)),
        FuzzScope::Deep => {
            if let Some(target_secs) = caller_target_seconds {
                return Some(target_secs);
            }
            let total = caller_fuzz_seconds.unwrap_or(DEFAULT_FUZZ_DEEP_TOTAL_SECS);
            let rounds = fuzz_target_count.max(1).div_ceil(total_cpus.max(1)).max(1);
            let share = total / u64::try_from(rounds).unwrap_or(1);
            (share >= 1).then_some(share)
        }
    }
}

struct PhaseMeta {
    name: &'static str,
    tokens: &'static [ExclusiveToken],
    anon_gib: u64,
    disk_growth_gb: u64,
    base_timeout_s: u64,
    kill_after_s: u64,
}

const fn meta_spec(
    name: &'static str,
    tokens: &'static [ExclusiveToken],
    anon_gib: u64,
    disk_growth_gb: u64,
    base_timeout_s: u64,
    kill_after_s: u64,
) -> PhaseMeta {
    PhaseMeta {
        name,
        tokens,
        anon_gib,
        disk_growth_gb,
        base_timeout_s,
        kill_after_s,
    }
}

fn phase_meta(name: &'static str) -> PhaseMeta {
    use ExclusiveToken as T;
    match name {
        "nextest-t3" => meta_spec(name, &[T::TargetDebug, T::JunitShared], 8, 2, 2400, 30),
        "ts-python" => meta_spec(name, &[T::JunitShared], 8, 2, 1800, 30),
        "journeys" | "conformance" => meta_spec(name, &[], 2, 0, 300, 30),
        "visual-docs" => meta_spec(name, &[T::JunitShared], 6, 2, 1200, 30),
        "docker-sinks" => meta_spec(
            name,
            &[T::TargetDebug, T::JunitShared, T::Docker],
            6,
            2,
            1800,
            30,
        ),
        "lazyfs-smoke" => meta_spec(
            name,
            &[T::TargetDebug, T::JunitShared, T::Fuse],
            2,
            1,
            600,
            30,
        ),
        "counts-deep" => meta_spec(name, &[T::TargetRelease], 6, 3, 2700, 30),
        "perf" => meta_spec(name, &[T::TargetRelease, T::GitCommon], 30, 6, 6000, 30),
        "daemon-soak" => meta_spec(name, &[T::TargetDebug, T::JunitShared], 4, 1, 2400, 30),
        "fuzz-32" => meta_spec(name, &[T::FuzzWorktree, T::ExclusiveHost], 8, 8, 9000, 360),
        "fuzz-build" => meta_spec(name, &[T::FuzzWorktree, T::GitCommon], 6, 6, 1800, 360),
        "fuzz-run" => meta_spec(name, &[T::FuzzWorktree], 8, 2, 9000, 360),
        "swarm-dst-proptest" => meta_spec(name, &[T::TargetDebug, T::JunitShared], 6, 1, 1800, 30),
        "heavy-stress" => meta_spec(
            name,
            &[T::TargetDebug, T::JunitShared, T::GitCommon],
            8,
            22,
            3600,
            30,
        ),
        "constrained-shuffled" => {
            meta_spec(name, &[T::TargetDebug, T::JunitShared], 8, 2, 4200, 30)
        }
        "junit-scan" => meta_spec(name, &[T::ExclusiveHost], 2, 0, 900, 30),
        other => unreachable!("unknown T3 phase metadata: {other}"),
    }
}

/// Canonical list of all T3 phase names recognized by `phase_meta`.
pub(crate) const ALL_T3_PHASES: &[&str] = &[
    "nextest-t3",
    "ts-python",
    "journeys",
    "visual-docs",
    "docker-sinks",
    "lazyfs-smoke",
    "conformance",
    "counts-deep",
    "perf",
    "daemon-soak",
    "fuzz-32",
    "fuzz-build",
    "fuzz-run",
    "swarm-dst-proptest",
    "heavy-stress",
    "constrained-shuffled",
    "junit-scan",
];

/// Canonical list of JUnit-producing T3 phases checked by `junit-scan` (`X-07`).
pub(crate) const JUNIT_PRODUCING_PHASES: &[&str] = &[
    "nextest-t3",
    "ts-python",
    "visual-docs",
    "docker-sinks",
    "lazyfs-smoke",
    "counts-deep",
    "perf",
    "daemon-soak",
    "swarm-dst-proptest",
    "heavy-stress",
    "constrained-shuffled",
];

/// Canonical query inputs for `xtask gate t3 phase-meta`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PhaseMetaQuery {
    pub(crate) mode: T3Mode,
    pub(crate) fuzz_mode: FuzzScope,
    pub(crate) cpus: usize,
    pub(crate) fuzz_target_count: usize,
    pub(crate) caller_fuzz_target_seconds: Option<u64>,
    pub(crate) caller_fuzz_seconds: Option<u64>,
}

/// Renders canonical T3 phase lists, timeout/kill-after budgets, and realized
/// fuzz target count/seconds as `key=value` lines for `ci/t3-run.sh`.
pub(crate) fn render_phase_meta_kv(query: &PhaseMetaQuery) -> String {
    let serial = legacy_serial_phases(query.mode).join(" ");
    let junit = JUNIT_PRODUCING_PHASES.join(" ");
    let fuzz_secs = base_fuzz_target_seconds(
        query.fuzz_mode,
        query.cpus.max(1),
        query.fuzz_target_count,
        query.caller_fuzz_target_seconds,
        query.caller_fuzz_seconds,
    )
    .unwrap_or(0);
    let mut out = String::with_capacity(1024);
    let _ = writeln!(out, "serial_phases={serial}");
    let _ = writeln!(out, "junit_phases={junit}");
    for &phase in ALL_T3_PHASES {
        let meta = phase_meta(phase);
        let _ = writeln!(out, "timeout.{phase}={}", meta.base_timeout_s);
        let _ = writeln!(out, "kill_after.{phase}={}", meta.kill_after_s);
    }
    let _ = writeln!(out, "fuzz_target_count={}", query.fuzz_target_count);
    let _ = write!(out, "fuzz_target_seconds={fuzz_secs}");
    out
}

/// Legacy exact serial phase order matching `ci/t3-run.sh`.
pub(crate) fn legacy_serial_phases(mode: T3Mode) -> Vec<&'static str> {
    let mut phases = vec![
        "nextest-t3",
        "ts-python",
        "journeys",
        "visual-docs",
        "docker-sinks",
        "lazyfs-smoke",
        "conformance",
    ];
    if mode == T3Mode::QuietWindow {
        phases.extend(["counts-deep", "perf", "daemon-soak"]);
    }
    phases.extend([
        "fuzz-32",
        "swarm-dst-proptest",
        "heavy-stress",
        "constrained-shuffled",
        "junit-scan",
    ]);
    phases
}

fn lane_t_phases(mode: T3Mode) -> Vec<&'static str> {
    let mut phases = vec![
        "nextest-t3",
        "ts-python",
        "journeys",
        "visual-docs",
        "docker-sinks",
        "lazyfs-smoke",
        "conformance",
    ];
    if mode == T3Mode::QuietWindow {
        phases.push("daemon-soak");
    }
    phases.extend(["swarm-dst-proptest", "heavy-stress", "constrained-shuffled"]);
    phases
}

fn lane_m_phases(mode: T3Mode) -> Vec<&'static str> {
    match mode {
        T3Mode::QuietWindow => vec!["fuzz-build", "counts-deep", "perf"],
        T3Mode::DisjointCores => vec!["fuzz-build"],
    }
}

fn resolve_lane_split(
    universe: &CpuSet,
    override_spec: Option<&LaneMOverride>,
    want_fold: bool,
) -> Result<LaneSplit> {
    let total = universe.len();
    let lane_m = match override_spec {
        Some(LaneMOverride::Count(n)) => {
            ensure!(
                *n < total,
                "GOODFETCH_GATE_RUNTIME_T3_LANE_M_CPUS={n} leaves zero CPUs for Lane T (granted {total})"
            );
            universe
                .top_n(*n)
                .expect("invariant: 1 <= n < universe.len()")
        }
        Some(LaneMOverride::Explicit(explicit)) => {
            ensure!(
                explicit.is_subset_of(universe),
                "GOODFETCH_GATE_RUNTIME_T3_LANE_M_CPUS={explicit} is outside granted CPU set `{universe}`"
            );
            ensure!(
                explicit.len() < total,
                "GOODFETCH_GATE_RUNTIME_T3_LANE_M_CPUS={explicit} leaves zero CPUs for Lane T"
            );
            explicit.clone()
        }
        None => {
            let count = default_lane_m_count(total).min(total.saturating_sub(1));
            universe
                .top_n(count)
                .expect("invariant: 1 <= count < universe.len()")
        }
    };
    let lane_t = lane_m
        .complement_in(universe)
        .expect("invariant: lane_m is a strict subset of universe");
    let (fold_constrained, fold_fuzz) = if want_fold && total >= MIN_FOLD_CPUS {
        let constrained = universe
            .bottom_n(FOLD_CONSTRAINED_CPUS)
            .expect("invariant: total >= 16 >= 8");
        let fuzz = constrained
            .complement_in(universe)
            .expect("invariant: total >= 16 > 8");
        (Some(constrained), Some(fuzz))
    } else {
        (None, None)
    };
    Ok(LaneSplit {
        universe: universe.clone(),
        lane_t,
        lane_m,
        fold_constrained,
        fold_fuzz,
    })
}

fn resolve_timeout(meta: &PhaseMeta, input: &PlanInput, computed_s: u64) -> (u64, bool) {
    if let Some(&explicit) = input.per_phase_timeout_overrides_s.get(meta.name) {
        return (explicit, true);
    }
    if let Some(global) = input.global_timeout_override_s {
        return (global, true);
    }
    (computed_s, false)
}

/// Builds a complete, validated [`T3SchedulePlan`] from `input`.
pub(crate) fn build_t3_plan(input: &PlanInput) -> Result<T3SchedulePlan> {
    let total_cpus = input.universe.len();
    let mut fallback_notes = Vec::new();
    let effective_schedule = if input.requested_schedule == ScheduleMode::Serial {
        ScheduleMode::Serial
    } else if total_cpus < MIN_TWO_LANE_CPUS {
        fallback_notes.push(format!(
            "falling back from `{}` to `serial`: detected {total_cpus} granted CPUs < minimum {MIN_TWO_LANE_CPUS}",
            input.requested_schedule.as_str()
        ));
        ScheduleMode::Serial
    } else if !input.cgroup_cpuset_available {
        let detail = input
            .cgroup_unavailable_reason
            .as_deref()
            .unwrap_or("systemd-run cgroup v2 cpuset delegation unavailable");
        fallback_notes.push(format!(
            "falling back from `{}` to `serial`: {detail}",
            input.requested_schedule.as_str()
        ));
        ScheduleMode::Serial
    } else if input.mem_available_gib < input.min_two_lane_mem_gib {
        fallback_notes.push(format!(
            "falling back from `{}` to `serial`: MemAvailable={} GiB < minimum two-lane reservation {} GiB",
            input.requested_schedule.as_str(),
            input.mem_available_gib,
            input.min_two_lane_mem_gib
        ));
        ScheduleMode::Serial
    } else if input.requested_schedule == ScheduleMode::LanesFold && total_cpus < MIN_FOLD_CPUS {
        fallback_notes.push(format!(
            "disabling `PR-E` fuzz-run fold (`lanes-fold` -> `lanes` exclusive fuzz-run): detected {total_cpus} granted CPUs < minimum {MIN_FOLD_CPUS}"
        ));
        ScheduleMode::Lanes
    } else {
        input.requested_schedule
    };

    let (split, fold_active, nodes) = if effective_schedule == ScheduleMode::Serial {
        (None, false, build_serial_nodes(input))
    } else {
        let want_fold =
            effective_schedule == ScheduleMode::LanesFold && input.fuzz_mode != FuzzScope::Off;
        let split = resolve_lane_split(&input.universe, input.lane_m_override.as_ref(), want_fold)?;
        let fold_active = want_fold && split.fold_constrained.is_some();
        let nodes = build_lane_nodes(input, &split, fold_active);
        (Some(split), fold_active, nodes)
    };

    let dag_nodes = nodes.iter().map(spec_to_dag_node).collect();
    Ok(T3SchedulePlan {
        mode: input.mode,
        fuzz_mode: input.fuzz_mode,
        perf_mode: input.perf_mode,
        requested_schedule: input.requested_schedule,
        effective_schedule,
        fold_active,
        fallback_notes,
        universe: input.universe.clone(),
        mem_available_gib: input.mem_available_gib,
        min_two_lane_mem_gib: input.min_two_lane_mem_gib,
        split,
        lane_t_memory_high: input.lane_t_memory_high,
        lane_m_memory_high: input.lane_m_memory_high,
        caller_fuzz_target_seconds: input.caller_fuzz_target_seconds,
        caller_fuzz_seconds: input.caller_fuzz_seconds,
        fuzz_target_count: input.fuzz_target_count,
        slice: input.slice.clone(),
        nodes,
        dag_nodes,
    })
}

fn build_serial_nodes(input: &PlanInput) -> Vec<T3NodeSpec> {
    let names = legacy_serial_phases(input.mode);
    let mut nodes = Vec::with_capacity(names.len());
    let mut prev: Option<String> = None;
    for name in names {
        let meta = phase_meta(name);
        let pre_skipped_reason = (name == "fuzz-32" && input.fuzz_mode == FuzzScope::Off)
            .then(|| "fuzz-32 skipped (--fuzz=off / --skip-fuzz)".to_owned());
        let (scaled_timeout_s, has_timeout_override) =
            resolve_timeout(&meta, input, meta.base_timeout_s);
        let mut tokens = meta.tokens.to_vec();
        if !tokens.contains(&ExclusiveToken::ExclusiveHost) {
            tokens.push(ExclusiveToken::ExclusiveHost);
        }
        nodes.push(T3NodeSpec {
            name: name.to_owned(),
            lane: Lane::Exclusive,
            depends_on: prev.into_iter().collect(),
            tokens,
            anon_reservation_gib: meta.anon_gib,
            expected_disk_growth_gb: meta.disk_growth_gb,
            base_timeout_s: meta.base_timeout_s,
            scaled_timeout_s,
            has_timeout_override,
            kill_after_s: meta.kill_after_s,
            planned_cpus: input.universe.clone(),
            pre_skipped_reason,
            fuzz_target_seconds: (name == "fuzz-32")
                .then_some(input.caller_fuzz_target_seconds)
                .flatten(),
            fuzz_allow_single_round: false,
            is_exclusive_host: true,
        });
        prev = Some(name.to_owned());
    }
    nodes
}

fn build_lane_nodes(input: &PlanInput, split: &LaneSplit, fold_active: bool) -> Vec<T3NodeSpec> {
    let mut nodes = Vec::new();
    let functional_phases = lane_t_phases(input.mode);
    let metrology_phases = lane_m_phases(input.mode);
    let lane_m_tail = metrology_phases
        .last()
        .copied()
        .expect("invariant: lane M has at least fuzz-build");
    let lane_m_disjoint_from_fold = split
        .fold_constrained
        .as_ref()
        .is_none_or(|fc| fc.is_disjoint(&split.lane_m));

    let mut prev_t: Option<String> = None;
    for name in functional_phases {
        let meta = phase_meta(name);
        let is_fold_constrained = fold_active && name == "constrained-shuffled";
        let planned_cpus = if is_fold_constrained {
            split
                .fold_constrained
                .clone()
                .expect("invariant: fold_active sets fold_constrained")
        } else {
            split.lane_t.clone()
        };
        let mut deps: Vec<String> = prev_t.into_iter().collect();
        if is_fold_constrained && !lane_m_disjoint_from_fold {
            deps.push(lane_m_tail.to_owned());
        }
        let (scaled_timeout_s, has_timeout_override) =
            resolve_timeout(&meta, input, meta.base_timeout_s);
        nodes.push(T3NodeSpec {
            name: name.to_owned(),
            lane: Lane::T,
            depends_on: deps,
            tokens: meta.tokens.to_vec(),
            anon_reservation_gib: meta.anon_gib,
            expected_disk_growth_gb: meta.disk_growth_gb,
            base_timeout_s: meta.base_timeout_s,
            scaled_timeout_s,
            has_timeout_override,
            kill_after_s: meta.kill_after_s,
            planned_cpus,
            pre_skipped_reason: None,
            fuzz_target_seconds: None,
            fuzz_allow_single_round: false,
            is_exclusive_host: false,
        });
        prev_t = Some(name.to_owned());
    }

    let mut prev_m: Option<String> = None;
    for name in metrology_phases {
        let meta = phase_meta(name);
        let scaled = scale_lane_m_timeout_seconds(meta.base_timeout_s, split.lane_m.len());
        let pre_skipped_reason = (name == "fuzz-build" && input.fuzz_mode == FuzzScope::Off)
            .then(|| "fuzz-build skipped (--fuzz=off / --skip-fuzz)".to_owned());
        let (scaled_timeout_s, has_timeout_override) = resolve_timeout(&meta, input, scaled);
        nodes.push(T3NodeSpec {
            name: name.to_owned(),
            lane: Lane::M,
            depends_on: prev_m.into_iter().collect(),
            tokens: meta.tokens.to_vec(),
            anon_reservation_gib: meta.anon_gib,
            expected_disk_growth_gb: meta.disk_growth_gb,
            base_timeout_s: meta.base_timeout_s,
            scaled_timeout_s,
            has_timeout_override,
            kill_after_s: meta.kill_after_s,
            planned_cpus: split.lane_m.clone(),
            pre_skipped_reason,
            fuzz_target_seconds: (name == "fuzz-build")
                .then_some(input.caller_fuzz_target_seconds)
                .flatten(),
            fuzz_allow_single_round: false,
            is_exclusive_host: false,
        });
        prev_m = Some(name.to_owned());
    }

    append_tail_nodes(input, split, fold_active, lane_m_tail, &mut nodes);
    nodes
}

fn append_tail_nodes(
    input: &PlanInput,
    split: &LaneSplit,
    fold_active: bool,
    lane_m_tail: &str,
    nodes: &mut Vec<T3NodeSpec>,
) {
    let total_cpus = split.universe.len();
    let fuzz_meta = phase_meta("fuzz-run");
    let fuzz_skipped = (input.fuzz_mode == FuzzScope::Off)
        .then(|| "fuzz-run skipped (--fuzz=off / --skip-fuzz)".to_owned());
    if fold_active {
        let fold_fuzz = split
            .fold_fuzz
            .clone()
            .expect("invariant: fold_active sets fold_fuzz");
        let allow_single_round = input.mem_available_gib >= MIN_FUZZ_SINGLE_ROUND_MEM_GIB
            && fuzz_runs_shared_single_round(fold_fuzz.len(), input.fuzz_target_count, true);
        let scaled_secs = base_fuzz_target_seconds(
            input.fuzz_mode,
            total_cpus,
            input.fuzz_target_count,
            input.caller_fuzz_target_seconds,
            input.caller_fuzz_seconds,
        )
        .map(|base| {
            scale_fuzz_target_seconds(
                base,
                total_cpus,
                fold_fuzz.len(),
                input.fuzz_target_count,
                allow_single_round,
            )
        });
        let scaled_timeout =
            scale_fuzz_phase_timeout_seconds(fuzz_meta.base_timeout_s, total_cpus, fold_fuzz.len());
        let (scaled_timeout_s, has_timeout_override) =
            resolve_timeout(&fuzz_meta, input, scaled_timeout);
        nodes.push(T3NodeSpec {
            name: "fuzz-run".to_owned(),
            lane: Lane::M,
            depends_on: vec![lane_m_tail.to_owned(), "heavy-stress".to_owned()],
            tokens: fuzz_meta.tokens.to_vec(),
            anon_reservation_gib: fuzz_meta.anon_gib,
            expected_disk_growth_gb: fuzz_meta.disk_growth_gb,
            base_timeout_s: fuzz_meta.base_timeout_s,
            scaled_timeout_s,
            has_timeout_override,
            kill_after_s: fuzz_meta.kill_after_s,
            planned_cpus: fold_fuzz,
            pre_skipped_reason: fuzz_skipped,
            fuzz_target_seconds: scaled_secs,
            fuzz_allow_single_round: allow_single_round,
            is_exclusive_host: false,
        });
    } else {
        let mut tokens = fuzz_meta.tokens.to_vec();
        tokens.push(ExclusiveToken::ExclusiveHost);
        let (scaled_timeout_s, has_timeout_override) =
            resolve_timeout(&fuzz_meta, input, fuzz_meta.base_timeout_s);
        nodes.push(T3NodeSpec {
            name: "fuzz-run".to_owned(),
            lane: Lane::Exclusive,
            depends_on: vec!["constrained-shuffled".to_owned(), lane_m_tail.to_owned()],
            tokens,
            anon_reservation_gib: fuzz_meta.anon_gib,
            expected_disk_growth_gb: fuzz_meta.disk_growth_gb,
            base_timeout_s: fuzz_meta.base_timeout_s,
            scaled_timeout_s,
            has_timeout_override,
            kill_after_s: fuzz_meta.kill_after_s,
            planned_cpus: split.universe.clone(),
            pre_skipped_reason: fuzz_skipped,
            fuzz_target_seconds: input.caller_fuzz_target_seconds,
            fuzz_allow_single_round: false,
            is_exclusive_host: true,
        });
    }

    let scan_meta = phase_meta("junit-scan");
    let (scan_timeout_s, scan_has_override) =
        resolve_timeout(&scan_meta, input, scan_meta.base_timeout_s);
    nodes.push(T3NodeSpec {
        name: "junit-scan".to_owned(),
        lane: Lane::Exclusive,
        depends_on: vec!["constrained-shuffled".to_owned(), "fuzz-run".to_owned()],
        tokens: scan_meta.tokens.to_vec(),
        anon_reservation_gib: scan_meta.anon_gib,
        expected_disk_growth_gb: scan_meta.disk_growth_gb,
        base_timeout_s: scan_meta.base_timeout_s,
        scaled_timeout_s: scan_timeout_s,
        has_timeout_override: scan_has_override,
        kill_after_s: scan_meta.kill_after_s,
        planned_cpus: split.universe.clone(),
        pre_skipped_reason: None,
        fuzz_target_seconds: None,
        fuzz_allow_single_round: false,
        is_exclusive_host: true,
    });
}

fn spec_to_dag_node(spec: &T3NodeSpec) -> DagNode {
    DagNode {
        name: spec.name.clone(),
        kind: if spec.is_exclusive_host {
            Kind::After
        } else {
            Kind::Step
        },
        stage: Stage::QuickAndLint,
        just: vec![spec.name.clone()],
        depends_on: spec.depends_on.clone(),
        skip_if_failed: Vec::new(),
        pre_skipped_reason: spec.pre_skipped_reason.clone(),
        env_overrides: Vec::new(),
        junit_path: None,
        demand: ResourceDemand {
            cpu_tokens: spec.planned_cpus.len(),
            memory_gib_tokens: spec.anon_reservation_gib.max(1),
            exclusive: spec.tokens.first().copied(),
        },
    }
}

/// Resolves the exact phase-boundary CPU set, timeout, and fuzz budget for
/// `spec` using the currently pending/running node set `remaining_nodes`.
///
/// Only expands when the sibling lane is permanently empty (no pending or
/// running nodes left in it), or when `perf` has actively narrowed its own
/// systemd scope via `set-property` (`perf_narrowed_cpus`). Never mutates any
/// already-running phase.
pub(crate) fn resolve_runtime_grant(
    plan: &T3SchedulePlan,
    spec: &T3NodeSpec,
    remaining_nodes: &[&str],
    perf_narrowed_cpus: Option<&CpuSet>,
) -> ResolvedNodeGrant {
    let host_cpus = plan.universe.len();
    let constrained_cpus =
        (spec.name == "constrained-shuffled").then(|| constrained_target_cpus(host_cpus));
    let memory_high = match spec.lane {
        Lane::T | Lane::Exclusive => plan.lane_t_memory_high,
        Lane::M => plan.lane_m_memory_high,
    };
    let mut grant = if let Some(split) = &plan.split
        && spec.lane != Lane::Exclusive
    {
        let remaining_set: BTreeSet<&str> = remaining_nodes.iter().copied().collect();
        resolve_fold_grant(
            plan,
            split,
            spec,
            &remaining_set,
            constrained_cpus,
            memory_high,
        )
        .unwrap_or_else(|| {
            resolve_lane_expansion_grant(
                plan,
                split,
                spec,
                &remaining_set,
                perf_narrowed_cpus,
                constrained_cpus,
                memory_high,
            )
        })
    } else {
        static_universe_grant(plan, spec, constrained_cpus, memory_high)
    };
    grant.constrained_cpus = grant.constrained_cpus.map(|c| c.min(grant.cores.max(1)));
    grant
}

fn static_universe_grant(
    plan: &T3SchedulePlan,
    spec: &T3NodeSpec,
    constrained_cpus: Option<usize>,
    memory_high: MemoryHighLimit,
) -> ResolvedNodeGrant {
    ResolvedNodeGrant {
        cpus: plan.universe.clone(),
        cores: plan.universe.len(),
        timeout_s: spec.scaled_timeout_s,
        kill_after_s: spec.kill_after_s,
        fuzz_target_seconds: spec.fuzz_target_seconds,
        fuzz_allow_single_round: spec.fuzz_allow_single_round,
        expanded: false,
        folded: false,
        constrained_cpus,
        memory_high,
    }
}

fn resolve_fold_grant(
    plan: &T3SchedulePlan,
    split: &LaneSplit,
    spec: &T3NodeSpec,
    remaining_set: &BTreeSet<&str>,
    constrained_cpus: Option<usize>,
    memory_high: MemoryHighLimit,
) -> Option<ResolvedNodeGrant> {
    if !plan.fold_active {
        return None;
    }
    if spec.name == "constrained-shuffled"
        && (remaining_set.contains("fuzz-run") || remaining_set.contains("perf"))
    {
        let fc = split
            .fold_constrained
            .clone()
            .expect("invariant: fold_active sets fold_constrained");
        return Some(ResolvedNodeGrant {
            cores: fc.len(),
            cpus: fc,
            timeout_s: spec.scaled_timeout_s,
            kill_after_s: spec.kill_after_s,
            fuzz_target_seconds: None,
            fuzz_allow_single_round: false,
            expanded: false,
            folded: true,
            constrained_cpus,
            memory_high,
        });
    }
    if spec.name == "perf"
        && remaining_set.contains("constrained-shuffled")
        && !plan.nodes.iter().any(|n| {
            n.lane == Lane::T
                && n.name != "constrained-shuffled"
                && n.pre_skipped_reason.is_none()
                && remaining_set.contains(n.name.as_str())
        })
        && let (Some(fc), Some(ff)) = (&split.fold_constrained, &split.fold_fuzz)
        && fc.is_disjoint(&split.lane_m)
        && fc.is_disjoint(ff)
        && ff.len() > split.lane_m.len()
    {
        let timeout_s = if spec.has_timeout_override {
            spec.scaled_timeout_s
        } else {
            scale_lane_m_timeout_seconds(spec.base_timeout_s, ff.len())
        };
        return Some(ResolvedNodeGrant {
            cores: ff.len(),
            cpus: ff.clone(),
            timeout_s,
            kill_after_s: spec.kill_after_s,
            fuzz_target_seconds: None,
            fuzz_allow_single_round: false,
            expanded: true,
            folded: true,
            constrained_cpus: None,
            memory_high,
        });
    }
    if spec.name == "fuzz-run" {
        if remaining_set.contains("constrained-shuffled") {
            let ff = split
                .fold_fuzz
                .clone()
                .expect("invariant: fold_active sets fold_fuzz");
            return Some(ResolvedNodeGrant {
                cores: ff.len(),
                cpus: ff,
                timeout_s: spec.scaled_timeout_s,
                kill_after_s: spec.kill_after_s,
                fuzz_target_seconds: spec.fuzz_target_seconds,
                fuzz_allow_single_round: spec.fuzz_allow_single_round,
                expanded: false,
                folded: true,
                constrained_cpus: None,
                memory_high,
            });
        }
        return Some(ResolvedNodeGrant {
            cpus: split.universe.clone(),
            cores: split.universe.len(),
            timeout_s: if spec.has_timeout_override {
                spec.scaled_timeout_s
            } else {
                spec.base_timeout_s
            },
            kill_after_s: spec.kill_after_s,
            fuzz_target_seconds: plan.caller_fuzz_target_seconds,
            fuzz_allow_single_round: false,
            expanded: true,
            folded: false,
            constrained_cpus: None,
            memory_high,
        });
    }
    None
}

fn resolve_lane_expansion_grant(
    plan: &T3SchedulePlan,
    split: &LaneSplit,
    spec: &T3NodeSpec,
    remaining_set: &BTreeSet<&str>,
    perf_narrowed_cpus: Option<&CpuSet>,
    constrained_cpus: Option<usize>,
    memory_high: MemoryHighLimit,
) -> ResolvedNodeGrant {
    let host_cpus = split.universe.len();
    let lane_m_core_active = plan.nodes.iter().any(|n| {
        n.lane == Lane::M
            && n.name != "fuzz-run"
            && n.name != spec.name
            && n.pre_skipped_reason.is_none()
            && remaining_set.contains(n.name.as_str())
    });
    let lane_t_active = plan.nodes.iter().any(|n| {
        n.lane == Lane::T
            && n.name != spec.name
            && n.pre_skipped_reason.is_none()
            && remaining_set.contains(n.name.as_str())
    });

    let grant = |cpus: CpuSet,
                 timeout_s: u64,
                 expanded: bool,
                 constrained: Option<usize>,
                 fuzz_target_seconds: Option<u64>| {
        ResolvedNodeGrant {
            cores: cpus.len(),
            cpus,
            timeout_s,
            kill_after_s: spec.kill_after_s,
            fuzz_target_seconds,
            fuzz_allow_single_round: false,
            expanded,
            folded: false,
            constrained_cpus: constrained,
            memory_high,
        }
    };

    match spec.lane {
        Lane::T => {
            if !lane_m_core_active {
                let expanded_timeout = if spec.has_timeout_override {
                    spec.scaled_timeout_s
                } else {
                    spec.base_timeout_s
                };
                return grant(
                    split.universe.clone(),
                    expanded_timeout,
                    true,
                    constrained_cpus,
                    None,
                );
            }
            if let Some(narrowed) = perf_narrowed_cpus
                && remaining_set.contains("perf")
                && let Some(expanded_t) = narrowed.complement_in(&split.universe)
                && expanded_t.len() > split.lane_t.len()
            {
                return grant(
                    expanded_t,
                    spec.scaled_timeout_s,
                    true,
                    constrained_cpus,
                    None,
                );
            }
            grant(
                spec.planned_cpus.clone(),
                spec.scaled_timeout_s,
                false,
                constrained_cpus,
                None,
            )
        }
        Lane::M => {
            if !lane_t_active {
                let expanded_timeout = if spec.has_timeout_override {
                    spec.scaled_timeout_s
                } else {
                    scale_lane_m_timeout_seconds(spec.base_timeout_s, host_cpus)
                };
                let fuzz_secs = if spec.name == "fuzz-build" {
                    plan.caller_fuzz_target_seconds
                } else {
                    spec.fuzz_target_seconds
                };
                return grant(
                    split.universe.clone(),
                    expanded_timeout,
                    true,
                    None,
                    fuzz_secs,
                );
            }
            grant(
                spec.planned_cpus.clone(),
                spec.scaled_timeout_s,
                false,
                None,
                spec.fuzz_target_seconds,
            )
        }
        Lane::Exclusive => unreachable!("handled above"),
    }
}

/// Renders a human- and test-readable deterministic plan for `--print-plan`.
pub(crate) fn render_plan(plan: &T3SchedulePlan) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "mode={}", plan.mode.as_str());
    let _ = writeln!(
        out,
        "requested_schedule={}",
        plan.requested_schedule.as_str()
    );
    let _ = writeln!(
        out,
        "effective_schedule={}",
        plan.effective_schedule.as_str()
    );
    let _ = writeln!(out, "fold_active={}", plan.fold_active);
    let _ = writeln!(out, "fuzz_mode={}", plan.fuzz_mode.as_str());
    let _ = writeln!(out, "fuzz_target_count={}", plan.fuzz_target_count);
    let _ = writeln!(out, "perf_mode={}", plan.perf_mode.as_str());
    let _ = writeln!(out, "granted_cpus={}", plan.universe);
    let _ = writeln!(out, "granted_cores={}", plan.universe.len());
    let _ = writeln!(out, "mem_available_gib={}", plan.mem_available_gib);
    let _ = writeln!(out, "min_two_lane_mem_gib={}", plan.min_two_lane_mem_gib);
    let _ = writeln!(out, "slice={}", plan.slice);
    let _ = writeln!(
        out,
        "lane_t_memory_high={}",
        plan.lane_t_memory_high.display_value()
    );
    let _ = writeln!(
        out,
        "lane_m_memory_high={}",
        plan.lane_m_memory_high.display_value()
    );
    if let Some(split) = &plan.split {
        let _ = writeln!(out, "lane_t_cpus={}", split.lane_t);
        let _ = writeln!(out, "lane_t_cores={}", split.lane_t.len());
        let _ = writeln!(out, "lane_m_cpus={}", split.lane_m);
        let _ = writeln!(out, "lane_m_cores={}", split.lane_m.len());
        if let (Some(fc), Some(ff)) = (&split.fold_constrained, &split.fold_fuzz) {
            let _ = writeln!(out, "fold_constrained_cpus={fc}");
            let _ = writeln!(out, "fold_fuzz_cpus={ff}");
            if fc.is_disjoint(&split.lane_m) && fc.is_disjoint(ff) && ff.len() > split.lane_m.len()
            {
                let _ = writeln!(out, "fold_perf_cpus={ff}");
                let _ = writeln!(out, "fold_perf_cores={}", ff.len());
            }
        }
    }
    for note in &plan.fallback_notes {
        let _ = writeln!(out, "fallback={note}");
    }
    let order: Vec<&str> = plan.nodes.iter().map(|n| n.name.as_str()).collect();
    let _ = writeln!(out, "phases={}", order.join(" "));
    for node in &plan.nodes {
        let deps = if node.depends_on.is_empty() {
            "-".to_owned()
        } else {
            node.depends_on.join(",")
        };
        let tokens = if node.tokens.is_empty() {
            "-".to_owned()
        } else {
            node.tokens
                .iter()
                .map(|t| t.as_str())
                .collect::<Vec<_>>()
                .join(",")
        };
        let fuzz_s = node
            .fuzz_target_seconds
            .map_or_else(|| "-".to_owned(), |s| s.to_string());
        let skip = node.pre_skipped_reason.as_deref().unwrap_or("-");
        let _ = writeln!(
            out,
            "node={} lane={} cpus={} cores={} anon_gib={} growth_gb={} timeout_s={} kill_after_s={} fuzz_target_s={} deps={} tokens={} skip={}",
            node.name,
            node.lane.as_str(),
            node.planned_cpus,
            node.planned_cpus.len(),
            node.anon_reservation_gib,
            node.expected_disk_growth_gb,
            node.scaled_timeout_s,
            node.kill_after_s,
            fuzz_s,
            deps,
            tokens,
            skip
        );
    }
    out
}

/// Output from executing a single T3 phase through [`PhaseRunner`].
#[derive(Clone, Debug)]
pub(crate) struct PhaseExecOutput {
    pub(crate) result: RawExecutionResult,
    pub(crate) lane_psi_some_avg10_hundredths: Option<u32>,
}

/// Host & lane-local resource sampling seam for [`T3ScheduledExecutor`].
pub(crate) trait ResourceProbe: Send + Sync {
    fn sample(&self, lane: Lane) -> ResourceSample;
    fn elapsed(&self) -> Duration;
    fn observe_lane_psi(&self, _lane: Lane, _psi_hundredths: Option<u32>) {}
}

/// Phase execution seam decoupling [`T3ScheduledExecutor`] from OS processes.
pub(crate) trait PhaseRunner: Send + Sync {
    fn run_phase(
        &self,
        request: &StepExecutionRequest,
        spec: &T3NodeSpec,
        grant: &ResolvedNodeGrant,
        on_perf_tail: &(dyn Fn(Option<CpuSet>) + Send + Sync),
    ) -> Result<PhaseExecOutput, FatalGateError>;

    /// Strictly serialized by `dag::schedule_dag_with_pool` on the single
    /// scheduler thread (guards lockless whole-file `subblocks.tsv` &
    /// `t3-checkpoints/*.tsv` rewrites and `goodfetch-t3-timings.jsonl`).
    fn record_phase(
        &self,
        node: &DagNode,
        spec: &T3NodeSpec,
        grant: &ResolvedNodeGrant,
        result: &RawExecutionResult,
    ) -> Result<(), FatalGateError>;

    fn on_skipped_phase(&self, _spec: &T3NodeSpec, _reason: &str) {}
    fn terminate_all(&self) {}
    fn stop_signal(&self) -> Option<i32> {
        None
    }
}

struct PerfDowngradeState {
    fired: AtomicBool,
    target_cpu: AtomicUsize,
    narrowed_cpus: Mutex<Option<CpuSet>>,
    observer: Option<DemandDowngradeCallback>,
}

impl PerfDowngradeState {
    fn new(observer: Option<DemandDowngradeCallback>) -> Self {
        Self {
            fired: AtomicBool::new(false),
            target_cpu: AtomicUsize::new(0),
            narrowed_cpus: Mutex::new(None),
            observer,
        }
    }

    fn trigger(&self, from_cores: usize, narrowed: Option<CpuSet>) {
        if self.fired.swap(true, Ordering::SeqCst) {
            return;
        }
        let to_cores = from_cores.clamp(1, PERF_TAIL_CORES);
        self.target_cpu.store(to_cores, Ordering::SeqCst);
        if let Some(ref set) = narrowed {
            *self
                .narrowed_cpus
                .lock()
                .expect("invariant: narrowed_cpus lock not poisoned") = Some(set.clone());
        }
        let event = DemandDowngradeEvent {
            phase: "perf".to_owned(),
            from_cores,
            to_cores,
            narrowed_cpus: narrowed,
        };
        if let Some(ref cb) = self.observer {
            cb(&event);
        }
    }

    fn pending_target_cpu(&self) -> Option<usize> {
        let v = self.target_cpu.load(Ordering::SeqCst);
        (v > 0).then_some(v)
    }

    fn narrowed_cpus(&self) -> Option<CpuSet> {
        self.narrowed_cpus
            .lock()
            .expect("invariant: narrowed_cpus lock not poisoned")
            .clone()
    }
}

/// Returns `true` when `fuzz-run` should wait for an in-flight
/// `constrained-shuffled` phase to finish so `fuzz-run` launches solo on all
/// granted CPUs instead of folding onto 24 cores.
///
/// Missing historical duration (`expected == None`), inactive fold, or
/// reaching the `600s` total fold-wait cap (`now - first_fold_wait_at >= 600s`)
/// falls back to immediate fold (`false`).
pub(crate) fn should_hold_fuzz_run_for_constrained(
    fold_active: bool,
    constrained_started_at: Option<Duration>,
    expected_constrained_duration: Option<Duration>,
    first_fold_wait_at: Option<Duration>,
    now: Duration,
) -> bool {
    if !fold_active {
        return false;
    }
    let (Some(started), Some(expected)) = (constrained_started_at, expected_constrained_duration)
    else {
        return false;
    };
    let threshold = Duration::from_secs(FUZZ_FOLD_WAIT_THRESHOLD_SECS);
    if let Some(wait_started) = first_fold_wait_at
        && now.saturating_sub(wait_started) >= threshold
    {
        return false;
    }
    let elapsed = now.saturating_sub(started);
    let remaining = expected.saturating_sub(elapsed);
    remaining <= threshold
}

#[derive(serde::Deserialize)]
struct TimingHistoryRow {
    phase: String,
    duration_s: u64,
    exit_code: i32,
    #[serde(default)]
    reused: bool,
    #[serde(default)]
    skipped: bool,
}

/// Estimates `phase`'s expected wall duration as the median of the last 5
/// passing, non-reused, non-skipped rows in a `goodfetch-t3-timings.jsonl`
/// transcript.
pub(crate) fn estimate_phase_duration_from_timings(jsonl: &str, phase: &str) -> Option<Duration> {
    let mut durations: Vec<u64> = jsonl
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            let row = serde_json::from_str::<TimingHistoryRow>(trimmed).ok()?;
            (row.phase == phase && row.exit_code == 0 && !row.reused && !row.skipped)
                .then_some(row.duration_s)
        })
        .collect();
    if durations.is_empty() {
        return None;
    }
    let start = durations.len().saturating_sub(5);
    let recent = &mut durations[start..];
    recent.sort_unstable();
    let mid = recent.len() / 2;
    let median_s = if recent.len() % 2 == 1 {
        recent[mid]
    } else {
        recent[mid - 1].midpoint(recent[mid])
    };
    Some(Duration::from_secs(median_s))
}

#[derive(Default)]
struct FoldWaitState {
    constrained_started_at: Option<Duration>,
    first_fold_wait_at: Option<Duration>,
    wait_logged: bool,
    cap_logged: bool,
}

impl FoldWaitState {
    fn clear_fuzz_wait(&mut self) {
        self.first_fold_wait_at = None;
        self.wait_logged = false;
        self.cap_logged = false;
    }

    fn clear_constrained(&mut self) {
        self.constrained_started_at = None;
        self.clear_fuzz_wait();
    }
}

/// Bridges a [`T3SchedulePlan`], [`PhaseRunner`], [`ResourceProbe`], and
/// [`VetoTracker`] onto [`super::dag::StepExecutor`].
pub(crate) struct T3ScheduledExecutor<R: PhaseRunner, P: ResourceProbe> {
    plan: T3SchedulePlan,
    specs_by_name: BTreeMap<String, T3NodeSpec>,
    runner: R,
    probe: P,
    veto: Mutex<VetoTracker>,
    hard_veto_failures: Mutex<BTreeMap<String, String>>,
    grants: Mutex<BTreeMap<String, ResolvedNodeGrant>>,
    realized: Mutex<Vec<RealizedStart>>,
    perf_downgrade: PerfDowngradeState,
    expected_constrained_duration: Option<Duration>,
    fold_wait: Mutex<FoldWaitState>,
    emit_logs: bool,
}

impl<R: PhaseRunner, P: ResourceProbe> T3ScheduledExecutor<R, P> {
    pub(crate) fn new(
        plan: T3SchedulePlan,
        runner: R,
        probe: P,
        veto_policy: VetoPolicy,
        on_demand_downgrade: Option<DemandDowngradeCallback>,
        emit_logs: bool,
    ) -> Self {
        let specs_by_name = plan
            .nodes
            .iter()
            .map(|s| (s.name.clone(), s.clone()))
            .collect();
        Self {
            plan,
            specs_by_name,
            runner,
            probe,
            veto: Mutex::new(VetoTracker::new(veto_policy)),
            hard_veto_failures: Mutex::new(BTreeMap::new()),
            grants: Mutex::new(BTreeMap::new()),
            realized: Mutex::new(Vec::new()),
            perf_downgrade: PerfDowngradeState::new(on_demand_downgrade),
            expected_constrained_duration: None,
            fold_wait: Mutex::new(FoldWaitState::default()),
            emit_logs,
        }
    }

    pub(crate) fn with_expected_constrained_duration(mut self, duration: Option<Duration>) -> Self {
        self.expected_constrained_duration = duration;
        self
    }

    pub(crate) fn realized_order(&self) -> Vec<RealizedStart> {
        self.realized
            .lock()
            .expect("invariant: realized lock not poisoned")
            .clone()
    }

    fn spec_for(&self, name: &str) -> &T3NodeSpec {
        self.specs_by_name
            .get(name)
            .expect("invariant: DAG node name comes from T3SchedulePlan")
    }

    fn record_hard_veto_failure(&self, phase: &str, reason: &str, should_log: bool) {
        self.hard_veto_failures
            .lock()
            .expect("invariant: hard_veto_failures lock not poisoned")
            .insert(phase.to_owned(), reason.to_owned());
        if self.emit_logs && should_log {
            output::error(&format!(
                "error: T3 hard disk-floor veto blocked {phase}: {reason}"
            ));
        }
    }

    fn clear_fold_wait_for_node(&self, name: &str) {
        if name == "constrained-shuffled" {
            self.fold_wait
                .lock()
                .expect("invariant: fold_wait lock not poisoned")
                .clear_constrained();
        } else if name == "fuzz-run" {
            self.fold_wait
                .lock()
                .expect("invariant: fold_wait lock not poisoned")
                .clear_fuzz_wait();
        }
    }
}

impl<R: PhaseRunner, P: ResourceProbe> StepExecutor for T3ScheduledExecutor<R, P> {
    fn extra_exclusives(&self, node: &DagNode) -> Vec<ExclusiveToken> {
        let spec = self.spec_for(&node.name);
        if spec.tokens.len() <= 1 {
            Vec::new()
        } else {
            spec.tokens[1..].to_vec()
        }
    }

    fn check_admission(&self, node: &DagNode, running_count: usize) -> AdmissionDecision {
        if !self
            .hard_veto_failures
            .lock()
            .expect("invariant: hard_veto_failures lock not poisoned")
            .is_empty()
        {
            return AdmissionDecision::Defer;
        }
        let spec = self.spec_for(&node.name);
        let now = self.probe.elapsed();
        if self.plan.effective_schedule == ScheduleMode::Serial {
            let sample = self.probe.sample(spec.lane);
            let (outcome, should_log) = self
                .veto
                .lock()
                .expect("invariant: veto lock not poisoned")
                .evaluate(spec, sample, 0, now);
            if let VetoOutcome::FailClosed(reason) = outcome {
                self.record_hard_veto_failure(&spec.name, &reason, should_log);
            }
            return AdmissionDecision::Admit;
        }
        if spec.name == "fuzz-run" && running_count > 0 {
            let mut state = self
                .fold_wait
                .lock()
                .expect("invariant: fold_wait lock not poisoned");
            if should_hold_fuzz_run_for_constrained(
                self.plan.fold_active,
                state.constrained_started_at,
                self.expected_constrained_duration,
                state.first_fold_wait_at,
                now,
            ) {
                state.first_fold_wait_at.get_or_insert(now);
                if self.emit_logs && !state.wait_logged {
                    state.wait_logged = true;
                    output::line(
                        "T3 fold-wait deferred fuzz-run: constrained-shuffled expected to finish within 600s; waiting for solo full-host run",
                    );
                }
                return AdmissionDecision::Defer;
            }
            if state.first_fold_wait_at.is_some()
                && state.constrained_started_at.is_some()
                && self.emit_logs
                && !state.cap_logged
            {
                state.cap_logged = true;
                output::line(
                    "T3 fold-wait cap (600s) reached for fuzz-run while constrained-shuffled is still running; releasing to fold",
                );
            }
        }
        let sample = self.probe.sample(spec.lane);
        let (outcome, should_log) = self
            .veto
            .lock()
            .expect("invariant: veto lock not poisoned")
            .evaluate(spec, sample, running_count, now);
        match outcome {
            VetoOutcome::Admit => AdmissionDecision::Admit,
            VetoOutcome::AdmitAloneWithWarning(reason) => {
                if self.emit_logs && should_log {
                    output::line(&format!(
                        "T3 resource veto note ({}): lane alone, proceeding despite {reason}",
                        spec.name
                    ));
                }
                AdmissionDecision::Admit
            }
            VetoOutcome::AdmitAfterTimeoutAlone(reason) => {
                if self.emit_logs && should_log {
                    output::line(&format!(
                        "T3 resource veto release ({}): starting once alone after timeout ({reason})",
                        spec.name
                    ));
                }
                AdmissionDecision::Admit
            }
            VetoOutcome::Defer(reason) => {
                if self.emit_logs && should_log {
                    output::line(&format!(
                        "T3 resource veto deferred {}: {reason}",
                        spec.name
                    ));
                }
                AdmissionDecision::Defer
            }
            VetoOutcome::FailClosed(reason) => {
                self.record_hard_veto_failure(&spec.name, &reason, should_log);
                AdmissionDecision::Admit
            }
        }
    }

    fn prepare_request(
        &self,
        request: &mut StepExecutionRequest,
        remaining_nodes: &[&str],
        has_red: bool,
    ) {
        let spec = self.spec_for(&request.node.name);
        if self
            .hard_veto_failures
            .lock()
            .expect("invariant: hard_veto_failures lock not poisoned")
            .contains_key(&spec.name)
        {
            return;
        }
        let narrowed = self.perf_downgrade.narrowed_cpus();
        let grant = resolve_runtime_grant(&self.plan, spec, remaining_nodes, narrowed.as_ref());
        populate_phase_env(
            &self.plan,
            spec,
            &grant,
            has_red,
            &mut request.node.env_overrides,
        );
        if spec.name == "constrained-shuffled" {
            let mut state = self
                .fold_wait
                .lock()
                .expect("invariant: fold_wait lock not poisoned");
            state.clear_constrained();
            state.constrained_started_at = Some(self.probe.elapsed());
        } else if spec.name == "fuzz-run" {
            self.fold_wait
                .lock()
                .expect("invariant: fold_wait lock not poisoned")
                .clear_fuzz_wait();
        }
        self.grants
            .lock()
            .expect("invariant: grants lock not poisoned")
            .insert(spec.name.clone(), grant.clone());
        self.realized
            .lock()
            .expect("invariant: realized lock not poisoned")
            .push(RealizedStart {
                phase: spec.name.clone(),
                lane: spec.lane,
                cpus: grant.cpus,
                cores: grant.cores,
                timeout_s: grant.timeout_s,
                fuzz_target_seconds: grant.fuzz_target_seconds,
                expanded: grant.expanded,
                folded: grant.folded,
            });
    }

    fn cpu_downgrade(&self, node: &DagNode) -> Option<usize> {
        (node.name == "perf")
            .then(|| self.perf_downgrade.pending_target_cpu())
            .flatten()
    }

    fn execute(
        &self,
        request: &StepExecutionRequest,
    ) -> Result<RawExecutionResult, FatalGateError> {
        let spec = self.spec_for(&request.node.name);
        if let Some(reason) = self
            .hard_veto_failures
            .lock()
            .expect("invariant: hard_veto_failures lock not poisoned")
            .get(&spec.name)
            .cloned()
        {
            return Err(FatalGateError {
                exit_code: 1,
                message: format!(
                    "hard disk-floor veto blocked T3 phase {}: {reason}",
                    spec.name
                ),
            });
        }
        let grant = self
            .grants
            .lock()
            .expect("invariant: grants lock not poisoned")
            .get(&spec.name)
            .cloned()
            .expect("invariant: prepare_request populated grant before execute");
        let from_cores = grant.cores;
        let on_tail = |narrowed: Option<CpuSet>| {
            self.perf_downgrade.trigger(from_cores, narrowed);
        };
        let out = self.runner.run_phase(request, spec, &grant, &on_tail)?;
        self.probe
            .observe_lane_psi(spec.lane, out.lane_psi_some_avg10_hundredths);
        Ok(out.result)
    }

    fn record(&self, node: &DagNode, result: &RawExecutionResult) -> Result<(), FatalGateError> {
        let spec = self.spec_for(&node.name);
        self.clear_fold_wait_for_node(&spec.name);
        let grant = self
            .grants
            .lock()
            .expect("invariant: grants lock not poisoned")
            .get(&spec.name)
            .cloned()
            .expect("invariant: prepare_request populated grant before record");
        self.runner.record_phase(node, spec, &grant, result)
    }

    fn on_non_executed(&self, outcome: &StepOutcome) {
        let spec = self.spec_for(&outcome.step);
        self.clear_fold_wait_for_node(&spec.name);
        let reason = outcome.reason.as_deref().unwrap_or("skipped");
        self.runner.on_skipped_phase(spec, reason);
    }

    fn terminate_active(&self) {
        self.runner.terminate_all();
    }

    fn stop_signal(&self) -> Option<i32> {
        self.runner.stop_signal()
    }
}

fn populate_phase_env(
    plan: &T3SchedulePlan,
    spec: &T3NodeSpec,
    grant: &ResolvedNodeGrant,
    has_red: bool,
    env: &mut Vec<(String, String)>,
) {
    let cpus_str = grant.cpus.format_spec();
    let cores_str = grant.cores.to_string();
    let host_cpus_str = plan.universe.len().to_string();
    env.extend([
        (
            "GOODFETCH_GATE_RUNTIME_T3_LANE".to_owned(),
            spec.lane.as_str().to_owned(),
        ),
        (
            "GOODFETCH_GATE_RUNTIME_T3_ALLOWED_CPUS".to_owned(),
            cpus_str.clone(),
        ),
        (
            "GOODFETCH_GATE_RUNTIME_LAUNCHER_ALLOWED_CPUS".to_owned(),
            cpus_str.clone(),
        ),
        (
            "GOODFETCH_GATE_RUNTIME_LAUNCHER_TOTAL_CPUS".to_owned(),
            host_cpus_str.clone(),
        ),
        (
            "GOODFETCH_GATE_RUNTIME_T3_CORES".to_owned(),
            cores_str.clone(),
        ),
        (
            "GOODFETCH_GATE_RUNTIME_T3_TIMEOUT_S".to_owned(),
            grant.timeout_s.to_string(),
        ),
        (
            "GOODFETCH_GATE_RUNTIME_T3_KILL_AFTER_S".to_owned(),
            grant.kill_after_s.to_string(),
        ),
        (
            "GOODFETCH_GATE_RUNTIME_T3_PRIOR_VERDICT".to_owned(),
            if has_red { "1" } else { "0" }.to_owned(),
        ),
        ("GOODFETCH_T3_CORES".to_owned(), cores_str.clone()),
        ("GOODFETCH_GATE_CORES".to_owned(), cores_str.clone()),
        ("CARGO_BUILD_JOBS".to_owned(), cores_str.clone()),
        ("NEXTEST_TEST_THREADS".to_owned(), cores_str.clone()),
    ]);
    if let Some(c_cpus) = grant.constrained_cpus {
        env.extend([
            (
                "GOODFETCH_GATE_RUNTIME_CONSTRAINED_SLICE".to_owned(),
                plan.slice.clone(),
            ),
            (
                "GOODFETCH_GATE_RUNTIME_CONSTRAINED_ALLOWED_CPUS".to_owned(),
                cpus_str,
            ),
            (
                "GOODFETCH_GATE_RUNTIME_CONSTRAINED_HOST_CPUS".to_owned(),
                host_cpus_str,
            ),
            (
                "GOODFETCH_GATE_RUNTIME_CONSTRAINED_CPUS".to_owned(),
                c_cpus.to_string(),
            ),
        ]);
    }
    populate_fuzz_phase_env(plan, spec, grant, &cores_str, env);
}

fn populate_fuzz_phase_env(
    plan: &T3SchedulePlan,
    spec: &T3NodeSpec,
    grant: &ResolvedNodeGrant,
    cores_str: &str,
    env: &mut Vec<(String, String)>,
) {
    let stage = match spec.name.as_str() {
        "fuzz-build" => Some("build"),
        "fuzz-run" => Some("run"),
        "fuzz-32" => None,
        _ => return,
    };
    env.push(("GOODFETCH_FUZZ_CORES".to_owned(), cores_str.to_owned()));
    if let Some(stage_name) = stage {
        env.push(("GOODFETCH_FUZZ_STAGE".to_owned(), stage_name.to_owned()));
    }
    if spec.name != "fuzz-build" {
        let single_round = spec.name == "fuzz-run" && grant.fuzz_allow_single_round;
        env.push((
            "GOODFETCH_FUZZ_ALLOW_SINGLE_ROUND".to_owned(),
            if single_round { "1" } else { "0" }.to_owned(),
        ));
    }
    if let Some(base_secs) = base_fuzz_target_seconds(
        plan.fuzz_mode,
        plan.universe.len(),
        plan.fuzz_target_count,
        plan.caller_fuzz_target_seconds,
        plan.caller_fuzz_seconds,
    ) {
        env.push((
            "GOODFETCH_GATE_RUNTIME_T3_FUZZ_CHECKPOINT_SECONDS".to_owned(),
            base_secs.to_string(),
        ));
    }
    if let Some(secs) = grant.fuzz_target_seconds {
        env.push(("GOODFETCH_FUZZ_TARGET_SECONDS".to_owned(), secs.to_string()));
    }
}

/// Runs `plan` through [`schedule_dag_with_pool`] with `fail_fast = false`.
pub(crate) fn execute_t3_plan<R: PhaseRunner + 'static, P: ResourceProbe + 'static>(
    plan: &T3SchedulePlan,
    executor: Arc<T3ScheduledExecutor<R, P>>,
) -> Result<super::dag::DagSummary, FatalGateError> {
    let total_memory_gib = plan
        .mem_available_gib
        .max(plan.min_two_lane_mem_gib)
        .max(16);
    let config = SchedulerConfig {
        total_cpu: plan.universe.len(),
        total_memory_gib,
        fail_fast: false,
        only: None,
        plan: None,
        plan_header: PlanHeader::default(),
    };
    let pool = config.new_pool();
    let dyn_exec: Arc<dyn StepExecutor> = executor;
    schedule_dag_with_pool(&plan.dag_nodes, &config, &dyn_exec, pool)
}

/// CLI arguments for `xtask gate t3 schedule`.
#[derive(clap::Args)]
pub(crate) struct ScheduleArguments {
    /// Execution mode (`quiet-window` or `disjoint-cores`).
    #[arg(long, value_enum, default_value = "quiet-window")]
    pub(crate) mode: T3Mode,
    /// Schedule layout (`serial`, `lanes`, or `lanes-fold`).
    #[arg(long, value_enum, default_value = "serial")]
    pub(crate) schedule: ScheduleMode,
    /// Alias for `--schedule serial`.
    #[arg(long)]
    pub(crate) serial: bool,
    /// Fuzzing tier (`off`, `replay`, `quick`, or `deep`).
    #[arg(long, value_enum, default_value = "deep")]
    pub(crate) fuzz_mode: FuzzScope,
    /// Performance benchmark scope (`quick` or `full`).
    #[arg(long, value_enum, default_value = "full")]
    pub(crate) perf_mode: PerfScope,
    /// Print the resolved deterministic schedule plan and exit without running phases.
    #[arg(long)]
    pub(crate) print_plan: bool,
    /// Shared gate records directory.
    #[arg(long)]
    pub(crate) records: Option<PathBuf>,
    /// Commit SHA (`HEAD`); defaults to live `git rev-parse --verify HEAD`.
    #[arg(long)]
    pub(crate) commit: Option<String>,
    /// Cargo target directory relative to repo root or absolute (`target` by default).
    #[arg(long, default_value = "target")]
    pub(crate) target_dir: PathBuf,
    /// Path to the JSONL phase timings log file.
    #[arg(long)]
    pub(crate) timings_file: Option<PathBuf>,
    /// Directory holding per-phase log files (`<records>/t3-logs/<commit>` by default).
    #[arg(long)]
    pub(crate) logs_dir: Option<PathBuf>,
    /// Directory holding snapshotted per-phase JUnit XML folders (`target/t3-junit`).
    #[arg(long)]
    pub(crate) junit_dir: Option<PathBuf>,
    /// Directory holding T3 metadata and deferred-record scratch files.
    #[arg(long)]
    pub(crate) meta_dir: Option<PathBuf>,
    /// Phase runner executable invoked per phase (`ci/t3-run.sh` by default).
    #[arg(long)]
    pub(crate) phase_runner: Option<PathBuf>,
    /// Path to the prebuilt `xtask` executable used for serialized recording.
    #[arg(long)]
    pub(crate) xtask_bin: Option<PathBuf>,
    /// File holding newline-separated `ci/gate-variables.sh` key=value entries.
    #[arg(long)]
    pub(crate) gate_vars_file: Option<PathBuf>,
    /// Last green T3 commit SHA (forwarded to `perf` and `heavy-stress`).
    #[arg(long)]
    pub(crate) last_green: Option<String>,
    /// Bypass L1/L2 sub-block and `PhaseCheckpoint` reuse/recording.
    #[arg(long)]
    pub(crate) no_resume: bool,
    /// Minimum free disk floor in GiB before adding per-node expected growth.
    #[arg(long)]
    pub(crate) min_free_gb: Option<u64>,
    /// Granted CPU set override (e.g. `0-31`, `0-15`).
    #[arg(long)]
    pub(crate) cpus: Option<String>,
    /// Granted `MemAvailable` override in GiB (useful with `--print-plan`).
    #[arg(long)]
    pub(crate) mem_available_gib: Option<u64>,
    /// Systemd user slice hosting sibling T3 lane scopes.
    #[arg(long, default_value = DEFAULT_GATE_SLICE)]
    pub(crate) slice: String,
    /// Optional quiet-share exclusive host lock file to hold when the caller has
    /// not already exported `GOODFETCH_QUIET_SHARE_LOCK_HELD=1`.
    #[arg(long)]
    pub(crate) quiet_share_lock: Option<PathBuf>,
}

/// Entry point for `xtask gate t3 schedule`.
pub(crate) fn run_schedule(
    args: &ScheduleArguments,
    environment: &Environment,
) -> Result<ExitCode> {
    exec::run_schedule_cli(args, environment, Instant::now())
}

fn format_realized_order(starts: &[RealizedStart]) -> String {
    let items: Vec<String> = starts
        .iter()
        .map(|s| {
            let mut tag = format!("{}[lane={},cpus={}", s.phase, s.lane.as_str(), s.cpus);
            if s.expanded {
                tag.push_str(",expanded");
            }
            if s.folded {
                tag.push_str(",folded");
            }
            if let Some(secs) = s.fuzz_target_seconds {
                let _ = write!(tag, ",fuzz_s={secs}");
            }
            tag.push(']');
            tag
        })
        .collect();
    if items.is_empty() {
        "none".to_owned()
    } else {
        items.join(" -> ")
    }
}

fn parse_optional_u64_env(name: &str) -> Result<Option<u64>> {
    match std::env::var(name) {
        Ok(raw) if !raw.trim().is_empty() => {
            let val: u64 = raw
                .trim()
                .parse()
                .with_context(|| format!("invalid {name} `{raw}` (expected integer)"))?;
            Ok(Some(val))
        }
        Ok(_) | Err(_) => Ok(None),
    }
}

fn parse_optional_pos_u64_env(name: &str) -> Result<Option<u64>> {
    let Some(val) = parse_optional_u64_env(name)? else {
        return Ok(None);
    };
    ensure!(val >= 1, "{name} must be a positive integer (got {val})");
    Ok(Some(val))
}

fn collect_per_phase_timeout_overrides() -> Result<BTreeMap<String, u64>> {
    let mut map = BTreeMap::new();
    for &phase in ALL_T3_PHASES {
        let suffix = phase.to_ascii_uppercase().replace('-', "_");
        let var = format!("GOODFETCH_T3_TIMEOUT_{suffix}_S");
        if let Some(secs) = parse_optional_pos_u64_env(&var)? {
            map.insert(phase.to_owned(), secs);
        }
    }
    Ok(map)
}

fn read_veto_policy(cli_min_free_gb: Option<u64>) -> Result<VetoPolicy> {
    let mem_headroom_gib = parse_optional_u64_env("GOODFETCH_GATE_RUNTIME_T3_MEM_HEADROOM_GIB")?
        .unwrap_or(DEFAULT_MEM_HEADROOM_GIB);
    let psi_memory_max_hundredths = match std::env::var("GOODFETCH_GATE_RUNTIME_T3_PSI_MEMORY_MAX")
    {
        Ok(raw) if !raw.trim().is_empty() => parse_hundredths(&raw)
            .with_context(|| format!("invalid GOODFETCH_GATE_RUNTIME_T3_PSI_MEMORY_MAX `{raw}`"))?,
        Ok(_) | Err(_) => DEFAULT_PSI_MEMORY_MAX_HUNDREDTHS,
    };
    let min_free_disk_gb = match cli_min_free_gb {
        Some(v) => v,
        None => parse_optional_u64_env("GOODFETCH_GATE_MIN_FREE_GB")?
            .unwrap_or(super::budget::DEFAULT_MIN_FREE_GB),
    };
    let max_wait_s = parse_optional_u64_env("GOODFETCH_GATE_RUNTIME_T3_VETO_MAX_WAIT_S")?
        .unwrap_or(DEFAULT_VETO_MAX_WAIT_SECS);
    Ok(VetoPolicy {
        mem_headroom_gib,
        psi_memory_max_hundredths,
        min_free_disk_gb,
        max_wait: Duration::from_secs(max_wait_s),
    })
}

fn read_memory_high_env(var_name: &str) -> Result<MemoryHighLimit> {
    match std::env::var(var_name) {
        Ok(raw) if !raw.trim().is_empty() => MemoryHighLimit::parse(&raw, var_name),
        Ok(_) | Err(_) => Ok(MemoryHighLimit::Unbounded),
    }
}

fn read_lane_m_override() -> Result<Option<LaneMOverride>> {
    match std::env::var("GOODFETCH_GATE_RUNTIME_T3_LANE_M_CPUS") {
        Ok(raw) if !raw.trim().is_empty() => LaneMOverride::parse(&raw).map(Some),
        Ok(_) | Err(_) => Ok(None),
    }
}

fn exit_code_from_status(code: i32) -> ExitCode {
    let clamped = u8::try_from(code.clamp(0, 255)).unwrap_or(1);
    ExitCode::from(clamped)
}

fn ensure_valid_commit_label(commit: &str) -> &str {
    commit
        .char_indices()
        .nth(10)
        .map_or(commit, |(idx, _)| &commit[..idx])
}

fn check_print_plan_or_records(args: &ScheduleArguments) -> Result<()> {
    if !args.print_plan && args.records.is_none() {
        bail!("`xtask gate t3 schedule` requires `--records <dir>` unless `--print-plan` is set");
    }
    Ok(())
}
