//! The peak reader: multi-process resident-memory accounting across a child
//! process tree (ADR 0071, as amended on 2026-12-09 under decision D3).
//!
//! - On **Linux**, places the child into a rootless `cgroup v2` leaf directory
//!   (when delegated) and samples the simultaneous sum of proportional set size
//!   (`Pss` from `/proc/<pid>/smaps_rollup`) across all live descendants in the
//!   cgroup, alongside `cgroup v2` working set (`memory.current - inactive_file`)
//!   and kernel group maximum (`memory.peak`). Each fallback path (missing
//!   cgroup delegation, sub-millisecond exit before first `smaps_rollup` read,
//!   or last-resort `getrusage`) and invalid sample (`PermissionDenied`,
//!   malformed `smaps_rollup`, exited-before-sample) is disclosed explicitly.
//! - On **macOS**, recursively walks descendants via `proc_listchildpids` and
//!   sums `proc_pid_rusage(RUSAGE_INFO_V4).ri_phys_footprint` simultaneously,
//!   falling back to `getrusage(RUSAGE_CHILDREN)` only if the child exits
//!   before the first live sample, with explicit fallback disclosure.
//! - On **Windows**, recursively walks descendants via `ToolHelp` snapshots and
//!   sums per-PID working set via `GetProcessMemoryInfo`, falling back to the
//!   root child's `PeakWorkingSetSize` only if the child exits before the first
//!   live sample, with explicit fallback disclosure.
//!
//! Beside the peak, Linux samples the executable's own file-backed resident
//! pages while it runs ([`super::executable`]).
//!
//! System calls Miri cannot run; tests on each OS cover them (STYLE.md,
//! `unsafe`).
//!
//! Size: one concern, the process-tree resident-memory probe across its shared
//! accumulator/parsers and three OS backends (Linux rootless `cgroup v2`
//! `sum(PSS)`, macOS `proc_pid_rusage`, Windows `ToolHelp`/`GetProcessMemoryInfo`)
//! plus unit tests; kept in one module because `xtask/modules.toml` owns the
//! `rss` submodule table.
#![expect(
    unsafe_code,
    reason = "OS process-tree resident-memory accounting uses C interfaces (pre_exec cgroup attach, getrusage, proc_pid_rusage, Win32 ToolHelp/GetProcessMemoryInfo)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous: the RSS sampler reads /proc and cgroup v2 with blocking I/O and sleeps on its own thread (STYLE.md)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "xtask is a synchronous CI tool without a loom sync module (STYLE.md)"
)]

use std::collections::BTreeSet;
use std::process::{Child, Command, Stdio};

#[cfg(unix)]
use anyhow::Context as _;
use anyhow::{Result, bail};

/// The resident-memory metric that produced [`Resident::peak_bytes`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RssMetric {
    /// Simultaneous sum of `/proc/<pid>/smaps_rollup` `Pss` across live descendants.
    SumPss,
    /// Linux `cgroup v2` `memory.peak` fallback when no live `smaps_rollup` sample succeeded.
    CgroupMemoryPeak,
    /// macOS simultaneous sum of `proc_pid_rusage(RUSAGE_INFO_V4).ri_phys_footprint`.
    PhysFootprint,
    /// Windows simultaneous sum of per-PID working set across live descendants.
    PrivateWorkingSet,
    /// Unix last-resort fallback to `getrusage(RUSAGE_CHILDREN)` `ru_maxrss`.
    GetrusageMaxRss,
    /// Windows last-resort fallback to root child `GetProcessMemoryInfo` `PeakWorkingSetSize`.
    GetProcessMemoryInfoPeakWorkingSet,
}

impl RssMetric {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::SumPss => "sum_pss",
            Self::CgroupMemoryPeak => "cgroup_memory_peak",
            Self::PhysFootprint => "phys_footprint",
            Self::PrivateWorkingSet => "private_working_set",
            Self::GetrusageMaxRss => "getrusage_max_rss",
            Self::GetProcessMemoryInfoPeakWorkingSet => "get_process_memory_info_peak_working_set",
        }
    }

    pub(crate) fn parse(raw: &str) -> Result<Self> {
        match raw.trim() {
            "sum_pss" => Ok(Self::SumPss),
            "cgroup_memory_peak" => Ok(Self::CgroupMemoryPeak),
            "phys_footprint" => Ok(Self::PhysFootprint),
            "private_working_set" => Ok(Self::PrivateWorkingSet),
            "getrusage_max_rss" => Ok(Self::GetrusageMaxRss),
            "get_process_memory_info_peak_working_set" => {
                Ok(Self::GetProcessMemoryInfoPeakWorkingSet)
            }
            other => bail!("unknown RSS probe metric `{other}`"),
        }
    }
}

/// Execution phases separated by the RSS probe (#4727).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    /// A standalone command whose whole lifetime is the workload.
    Command,
    /// Right after the first protocol exchange (`hello`).
    FirstExchange,
    /// Right after the first delivered workload result.
    FirstDeliveredResult,
    /// Settled idle state (after idle wait).
    Idle,
    /// Active workload execution within a scenario.
    Workload,
}

/// Resident-memory figures separated by execution phase, in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PhasePeaks {
    pub(crate) first_exchange: Option<u64>,
    pub(crate) first_delivered_result: Option<u64>,
    pub(crate) idle: Option<u64>,
    pub(crate) workload_peak: Option<u64>,
}

/// What [`of`] measured of one child process tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Resident {
    /// The peak resident memory, in bytes.
    pub(crate) peak_bytes: u64,
    /// The metric that produced `peak_bytes` (e.g. `sum_pss` on Linux).
    pub(crate) metric: RssMetric,
    /// Peak working-set bytes (`cgroup v2` `memory.current - inactive_file` on
    /// Linux, or platform-equivalent working set).
    pub(crate) working_set_bytes: Option<u64>,
    /// The executable's own file-backed resident pages, in bytes: the
    /// highest sample while it ran; none on an OS without `/proc`.
    pub(crate) executable_bytes: Option<u64>,
    /// Kernel `cgroup v2` `memory.peak` group maximum in bytes, when measured.
    pub(crate) cgroup_peak_bytes: Option<u64>,
    /// Highest individual peak resident bytes observed on any non-root
    /// descendant (`pid != root_pid`), distinguishing a short-lived child's
    /// peak from the whole-group maximum.
    pub(crate) child_peak_bytes: Option<u64>,
    /// Count of distinct non-root descendant PIDs observed alive.
    pub(crate) descendants_observed: u32,
    /// Phase-separated resident-memory figures.
    pub(crate) phases: PhasePeaks,
    /// Disclosed fallback metric when a non-primary metric or collection path ran.
    pub(crate) fallback_metric: Option<RssMetric>,
    /// Human-readable reason explaining why a fallback metric or path was used.
    pub(crate) fallback_reason: Option<String>,
    /// Count of invalid samples encountered (denied, malformed, or exited before sample).
    pub(crate) invalid_samples: u64,
    /// Human-readable disclosure of invalid samples, when `invalid_samples > 0`.
    pub(crate) invalid_sample_reason: Option<String>,
}

/// Parsed fields from one process's `/proc/<pid>/smaps_rollup`, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SmapsRollupSample {
    pub(crate) pss: u64,
    pub(crate) uss: Option<u64>,
}

impl SmapsRollupSample {
    #[cfg(test)]
    pub(crate) const fn pss_only(pss: u64) -> Self {
        Self { pss, uss: None }
    }

    pub(crate) const fn new(pss: u64, uss: Option<u64>) -> Self {
        Self { pss, uss }
    }
}

/// Whether Linux rootless `cgroup v2` containment is active for this probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CgroupState {
    #[cfg(any(target_os = "linux", test))]
    Active,
    Unavailable(String),
}

impl CgroupState {
    #[cfg_attr(
        not(any(target_os = "linux", test)),
        expect(
            clippy::unnecessary_wraps,
            reason = "Linux and tests construct CgroupState::Active and return None"
        )
    )]
    fn unavailable_reason(&self) -> Option<&str> {
        match self {
            #[cfg(any(target_os = "linux", test))]
            Self::Active => None,
            Self::Unavailable(reason) => Some(reason.as_str()),
        }
    }
}

/// Standard I/O wiring requested by the probe caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChildIo {
    Null,
    Piped,
}

fn apply_child_io(command: &mut Command, child_io: ChildIo) {
    command.stderr(Stdio::null());
    match child_io {
        ChildIo::Null => {
            command.stdin(Stdio::null()).stdout(Stdio::null());
        }
        ChildIo::Piped => {
            command.stdin(Stdio::piped()).stdout(Stdio::piped());
        }
    }
}

/// Per-tick sampling errors counted for invalid-sample disclosure.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TickErrors {
    pub(crate) permission_denied: u64,
    pub(crate) malformed_smaps: u64,
}

/// Parses `/proc/<pid>/smaps_rollup` into byte counts; returns `None` when
/// `Pss:` is absent (malformed or empty sample).
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_smaps_rollup_bytes(raw: &str) -> Option<SmapsRollupSample> {
    let mut pss_kib = None;
    let mut private_clean_kib = 0u64;
    let mut private_dirty_kib = 0u64;
    let mut saw_private = false;

    for line in raw.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let Some(kib) = rest
            .split_whitespace()
            .next()
            .and_then(|val| val.parse::<u64>().ok())
        else {
            continue;
        };
        match key.trim() {
            "Pss" => pss_kib = Some(kib),
            "Private_Clean" => {
                private_clean_kib = kib;
                saw_private = true;
            }
            "Private_Dirty" => {
                private_dirty_kib = kib;
                saw_private = true;
            }
            _ => {}
        }
    }

    let pss_bytes = pss_kib?.saturating_mul(1024);
    let uss_bytes = saw_private.then(|| {
        private_clean_kib
            .saturating_add(private_dirty_kib)
            .saturating_mul(1024)
    });
    Some(SmapsRollupSample::new(pss_bytes, uss_bytes))
}

/// Parses a Linux `cgroup v2` relative path (`0::<relpath>`) from `/proc/<pid>/cgroup`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_cgroup_v2_path(raw: &str) -> Option<String> {
    raw.lines()
        .find_map(|line| line.strip_prefix("0::").map(str::trim))
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
}

/// Parses `inactive_file <bytes>` from Linux `cgroup v2` `memory.stat`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_cgroup_memory_stat_inactive_file(raw: &str) -> Option<u64> {
    raw.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let (Some(key), Some(val)) = (parts.next(), parts.next()) else {
            return None;
        };
        (key == "inactive_file")
            .then(|| val.parse::<u64>().ok())
            .flatten()
    })
}

/// Computes `cgroup v2` working-set bytes (`memory.current - inactive_file`).
#[cfg(any(target_os = "linux", test))]
pub(crate) const fn compute_cgroup_working_set_bytes(
    memory_current: u64,
    inactive_file: Option<u64>,
) -> u64 {
    match inactive_file {
        Some(inactive) => memory_current.saturating_sub(inactive),
        None => memory_current,
    }
}

/// Pure accumulator for simultaneous process-tree samples, phase separation,
/// short-lived child vs group-maximum tracking, and fallback/invalid-sample disclosure.
pub(crate) struct TreeSampleAccumulator {
    root_pid: u32,
    cgroup_state: CgroupState,
    active_phase: Phase,
    peak_sum_pss_bytes: Option<u64>,
    peak_sum_uss_bytes: Option<u64>,
    peak_cgroup_working_set_bytes: Option<u64>,
    cgroup_peak_bytes: Option<u64>,
    max_child_peak_bytes: Option<u64>,
    distinct_descendants: BTreeSet<u32>,
    phases: PhasePeaks,
    invalid_samples: u64,
    invalid_sample_reasons: BTreeSet<String>,
}

impl TreeSampleAccumulator {
    pub(crate) fn new(root_pid: u32, cgroup_state: CgroupState) -> Self {
        Self {
            root_pid,
            cgroup_state,
            active_phase: Phase::Command,
            peak_sum_pss_bytes: None,
            peak_sum_uss_bytes: None,
            peak_cgroup_working_set_bytes: None,
            cgroup_peak_bytes: None,
            max_child_peak_bytes: None,
            distinct_descendants: BTreeSet::new(),
            phases: PhasePeaks::default(),
            invalid_samples: 0,
            invalid_sample_reasons: BTreeSet::new(),
        }
    }

    pub(crate) fn set_active_phase(&mut self, phase: Phase) {
        self.active_phase = phase;
    }

    /// A marker and its sample must be recorded together. A periodic tick
    /// can otherwise supply the wrong reading, even from a different phase.
    pub(crate) fn record_tick(
        &mut self,
        marker: Option<Phase>,
        per_pid: &[(u32, SmapsRollupSample)],
        cgroup_working_set: Option<u64>,
        cgroup_peak: Option<u64>,
        errors: TickErrors,
    ) {
        if let Some(phase) = marker {
            self.active_phase = phase;
        }
        if errors.permission_denied > 0 {
            self.invalid_samples = self
                .invalid_samples
                .saturating_add(errors.permission_denied);
            self.invalid_sample_reasons
                .insert("permission_denied_smaps_rollup".to_owned());
        }
        if errors.malformed_smaps > 0 {
            self.invalid_samples = self.invalid_samples.saturating_add(errors.malformed_smaps);
            self.invalid_sample_reasons
                .insert("malformed_smaps_rollup".to_owned());
        }

        if let Some(ws) = cgroup_working_set {
            self.peak_cgroup_working_set_bytes = Some(
                self.peak_cgroup_working_set_bytes
                    .map_or(ws, |prev| prev.max(ws)),
            );
        }
        if let Some(peak) = cgroup_peak {
            self.cgroup_peak_bytes = Some(self.cgroup_peak_bytes.map_or(peak, |p| p.max(peak)));
        }

        if per_pid.is_empty() {
            return;
        }

        let mut simultaneous_pss = 0u64;
        let mut unique_set_total = 0u64;
        let mut saw_uss = false;
        for &(pid, sample) in per_pid {
            simultaneous_pss = simultaneous_pss.saturating_add(sample.pss);
            if let Some(uss) = sample.uss {
                unique_set_total = unique_set_total.saturating_add(uss);
                saw_uss = true;
            }
            if pid != self.root_pid {
                self.distinct_descendants.insert(pid);
                self.max_child_peak_bytes = Some(
                    self.max_child_peak_bytes
                        .map_or(sample.pss, |prev| prev.max(sample.pss)),
                );
            }
        }

        self.peak_sum_pss_bytes = Some(
            self.peak_sum_pss_bytes
                .map_or(simultaneous_pss, |prev| prev.max(simultaneous_pss)),
        );
        if saw_uss {
            self.peak_sum_uss_bytes = Some(
                self.peak_sum_uss_bytes
                    .map_or(unique_set_total, |prev| prev.max(unique_set_total)),
            );
        }
        if self.active_phase == Phase::Workload {
            self.phases.workload_peak = Some(
                self.phases
                    .workload_peak
                    .map_or(simultaneous_pss, |prev| prev.max(simultaneous_pss)),
            );
        }
        match marker {
            Some(Phase::FirstExchange) => {
                self.phases.first_exchange.get_or_insert(simultaneous_pss);
            }
            Some(Phase::FirstDeliveredResult) => {
                self.phases
                    .first_delivered_result
                    .get_or_insert(simultaneous_pss);
            }
            Some(Phase::Idle) => self.phases.idle = Some(simultaneous_pss),
            Some(Phase::Command | Phase::Workload) | None => {}
        }
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn record_cgroup_post_exit(
        &mut self,
        cgroup_peak: Option<u64>,
        cgroup_working_set: Option<u64>,
    ) {
        if let Some(peak) = cgroup_peak {
            self.cgroup_peak_bytes = Some(self.cgroup_peak_bytes.map_or(peak, |p| p.max(peak)));
        }
        if let Some(ws) = cgroup_working_set {
            self.peak_cgroup_working_set_bytes = Some(
                self.peak_cgroup_working_set_bytes
                    .map_or(ws, |prev| prev.max(ws)),
            );
        }
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn downgrade_cgroup_unavailable(&mut self, reason: impl Into<String>) {
        if self.cgroup_state.unavailable_reason().is_none() {
            self.cgroup_state = CgroupState::Unavailable(reason.into());
        }
    }

    pub(crate) fn finalize(
        mut self,
        executable_bytes: Option<u64>,
        fallback_rusage_bytes: Option<u64>,
    ) -> Resident {
        let descendants_observed =
            u32::try_from(self.distinct_descendants.len()).unwrap_or(u32::MAX);

        if self.cgroup_state.unavailable_reason().is_none() && self.cgroup_peak_bytes.is_none() {
            self.cgroup_state =
                CgroupState::Unavailable("cgroup v2 memory.peak was not observed".to_owned());
        }

        let (peak_bytes, metric, working_set_bytes, fallback_metric, fallback_reason) =
            if let Some(pss) = self.peak_sum_pss_bytes {
                if let Some(reason) = self.cgroup_state.unavailable_reason() {
                    let ws = self.peak_sum_uss_bytes.or(Some(pss));
                    (
                        pss,
                        RssMetric::SumPss,
                        ws,
                        Some(RssMetric::SumPss),
                        Some(format!(
                            "rootless cgroup v2 unavailable ({reason}); sampled /proc descendant tree sum_pss without cgroup containment"
                        )),
                    )
                } else {
                    let ws = self
                        .peak_cgroup_working_set_bytes
                        .or(self.peak_sum_uss_bytes)
                        .or(Some(pss));
                    (pss, RssMetric::SumPss, ws, None, None)
                }
            } else if let Some(cg_peak) = self.cgroup_peak_bytes {
                self.invalid_samples = self.invalid_samples.saturating_add(1);
                self.invalid_sample_reasons
                    .insert("process exited before live sum_pss sample".to_owned());
                let ws = self.peak_cgroup_working_set_bytes.or(Some(cg_peak));
                (
                    cg_peak,
                    RssMetric::CgroupMemoryPeak,
                    ws,
                    Some(RssMetric::CgroupMemoryPeak),
                    Some(
                        "sum_pss collected no live sample before process exit; fell back to cgroup v2 memory.peak"
                            .to_owned(),
                    ),
                )
            } else {
                self.invalid_samples = self.invalid_samples.saturating_add(1);
                self.invalid_sample_reasons
                    .insert("process exited before live sum_pss sample".to_owned());
                let rusage = fallback_rusage_bytes.unwrap_or(0);
                (
                    rusage,
                    RssMetric::GetrusageMaxRss,
                    Some(rusage),
                    Some(RssMetric::GetrusageMaxRss),
                    Some(
                        "no live sum_pss or cgroup v2 sample collected; fell back to getrusage ru_maxrss"
                            .to_owned(),
                    ),
                )
            };

        // A whole-process high-water mark cannot be assigned to any
        // individual phase when the workload ended between samples.
        if self.active_phase == Phase::Command {
            self.phases.workload_peak = Some(peak_bytes);
        }

        let invalid_sample_reason = if self.invalid_sample_reasons.is_empty() {
            None
        } else {
            Some(
                self.invalid_sample_reasons
                    .into_iter()
                    .collect::<Vec<_>>()
                    .join("; "),
            )
        };

        Resident {
            peak_bytes,
            metric,
            working_set_bytes,
            executable_bytes,
            cgroup_peak_bytes: self.cgroup_peak_bytes,
            child_peak_bytes: self.max_child_peak_bytes,
            descendants_observed,
            phases: self.phases,
            fallback_metric,
            fallback_reason,
            invalid_samples: self.invalid_samples,
            invalid_sample_reason,
        }
    }
}

/// Callback handle passed to scenario drivers to mark phase boundaries synchronously.
pub(crate) struct PhaseHandle {
    on_mark: Box<dyn Fn(Phase) + Send + Sync>,
}

impl PhaseHandle {
    pub(crate) fn mark(&self, phase: Phase) {
        (self.on_mark)(phase);
    }
}

/// Starts `command`, lets `drive` run it (marking phase boundaries via
/// [`PhaseHandle`]), waits for it to exit and returns its multi-process
/// resident-memory measurement. A child that exits with a failure is an error,
/// since what it measured is not the scenario's. When `drive` fails, the child
/// (and on Linux its cgroup) is killed first: its figure is no scenario's, and
/// a child such as a keep-alive Daemon never ends by itself.
pub(crate) fn of(
    command: &mut Command,
    child_io: ChildIo,
    initial_phase: Phase,
    drive: impl FnOnce(&mut Child, &PhaseHandle) -> Result<()>,
) -> Result<Resident> {
    #[cfg(target_os = "linux")]
    {
        linux::measure_child(command, child_io, initial_phase, drive)
    }
    #[cfg(target_os = "macos")]
    {
        apply_child_io(command, child_io);
        macos::measure_child(command, initial_phase, drive)
    }
    #[cfg(target_os = "windows")]
    {
        apply_child_io(command, child_io);
        windows::measure_child(command, initial_phase, drive)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (command, child_io, initial_phase, drive);
        bail!("resident-memory probing is unsupported on this OS")
    }
}

#[cfg(unix)]
fn read_getrusage_max_rss() -> Result<u64> {
    // SAFETY: `rusage` is plain data, for which all zeroes is a valid value.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `usage` is a valid, writable `rusage` that outlives the call.
    if unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &raw mut usage) } != 0 {
        return Err(std::io::Error::last_os_error()).context("reading getrusage");
    }
    let maximum = u64::try_from(usage.ru_maxrss).context("a resident set is never negative")?;
    // macOS counts the maximum resident set in bytes, Linux in KiB.
    Ok(if cfg!(target_os = "macos") {
        maximum
    } else {
        maximum * 1024
    })
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs::{File, OpenOptions};
    use std::io::{PipeReader, PipeWriter, Read as _};
    use std::os::fd::AsRawFd as _;
    use std::os::unix::process::CommandExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock, mpsc};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use anyhow::{Context as _, Result, bail};

    use super::{
        CgroupState, ChildIo, Phase, PhaseHandle, Resident, TickErrors, TreeSampleAccumulator,
        apply_child_io, compute_cgroup_working_set_bytes, parse_cgroup_memory_stat_inactive_file,
        parse_cgroup_v2_path, parse_smaps_rollup_bytes, read_getrusage_max_rss,
    };
    use crate::rss::executable;

    /// Fast initial sampling interval so short-lived forked children (2-20 ms)
    /// are captured cleanly without heavy steady-state overhead.
    const FAST_INTERVAL: Duration = Duration::from_micros(250);
    const FAST_WINDOW: Duration = Duration::from_millis(300);
    const STEADY_INTERVAL: Duration = Duration::from_millis(5);
    /// Maximum wait for `systemd-run --user --scope` to enter its transient
    /// scope cgroup and `execvp` the measured command before sampling starts.
    const SCOPE_EXEC_TIMEOUT: Duration = Duration::from_secs(2);
    const SCOPE_EXEC_POLL: Duration = Duration::from_micros(250);
    const SYSTEMD_SCOPE_MEMORY_PROBE: &str = concat!(
        "rel=\"\"; ",
        "while IFS= read -r line; do ",
        "case \"$line\" in 0::*) rel=${line#0::}; break ;; esac; ",
        "done < /proc/self/cgroup; ",
        "case \"$rel\" in *.scope) ;; *) exit 1 ;; esac; ",
        "[ -r \"/sys/fs/cgroup$rel/memory.current\" ] && [ -r \"/sys/fs/cgroup$rel/memory.peak\" ]",
    );

    static LEAF_COUNTER: AtomicU64 = AtomicU64::new(0);
    static SYSTEMD_SCOPE_AVAILABLE: OnceLock<bool> = OnceLock::new();

    fn next_leaf_name() -> String {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let seq = LEAF_COUNTER.fetch_add(1, Ordering::Relaxed);
        format!("goodfetch-rss-{}-{stamp}-{seq}", std::process::id())
    }

    pub(super) const fn is_cgroup_attach_fallback_errno(errno: i32) -> bool {
        matches!(errno, libc::EACCES | libc::EBUSY | libc::EPERM)
    }

    pub(super) fn read_pre_exec_attach_errno(reader: &mut PipeReader) -> Option<i32> {
        let mut buf = [0u8; 4];
        let mut total = 0usize;
        while total < buf.len() {
            match reader.read(&mut buf[total..]) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        (total == buf.len()).then(|| i32::from_ne_bytes(buf))
    }

    fn systemd_user_scope_available() -> bool {
        *SYSTEMD_SCOPE_AVAILABLE.get_or_init(|| {
            if !Path::new("/sys/fs/cgroup/cgroup.controllers").is_file() {
                return false;
            }
            Command::new("systemd-run")
                .args([
                    "--user",
                    "--scope",
                    "--quiet",
                    "-p",
                    "MemoryAccounting=yes",
                    "--",
                    "/bin/sh",
                    "-c",
                    SYSTEMD_SCOPE_MEMORY_PROBE,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        })
    }

    pub(super) fn exe_is_systemd_run(path: &Path) -> bool {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == "systemd-run" || name.starts_with("systemd-run "))
    }

    fn pid_is_systemd_run(pid: u32) -> bool {
        std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| exe_is_systemd_run(&exe))
    }

    struct ScopeReady {
        cgroup_dir: Option<PathBuf>,
        exec_observed: bool,
    }

    fn wait_for_scope_exec(root_pid: u32, unit_name: &str) -> ScopeReady {
        let deadline = Instant::now() + SCOPE_EXEC_TIMEOUT;
        let mut discovered = None;
        loop {
            if discovered.is_none() {
                discovered = discover_scope_cgroup(root_pid, unit_name);
            }
            if discovered.is_some()
                && let Ok(exe) = std::fs::read_link(format!("/proc/{root_pid}/exe"))
                && !exe_is_systemd_run(&exe)
            {
                return ScopeReady {
                    cgroup_dir: discovered,
                    exec_observed: true,
                };
            }
            if !is_pid_alive_not_zombie(root_pid) || Instant::now() >= deadline {
                if discovered.is_none() {
                    discovered = discover_scope_cgroup(root_pid, unit_name);
                }
                return ScopeReady {
                    cgroup_dir: discovered,
                    exec_observed: false,
                };
            }
            std::thread::sleep(SCOPE_EXEC_POLL);
        }
    }

    /// Terminates all processes remaining in a transient `systemd-run --user --scope`
    /// cgroup, preferring a direct write to `<cgroup_dir>/cgroup.kill` and falling
    /// back to `systemctl --user kill --signal=SIGKILL <unit_name>` when the cgroup
    /// directory was not discovered yet or `cgroup.kill` is unavailable.
    fn kill_scope_cgroup(cgroup_dir: Option<&Path>, unit_name: &str) {
        let mut need_systemctl_fallback = true;
        if let Some(dir) = cgroup_dir {
            if std::fs::write(dir.join("cgroup.kill"), b"1").is_ok() {
                need_systemctl_fallback = false;
            } else if !dir.is_dir() {
                return;
            }
        }
        if need_systemctl_fallback {
            let _ = Command::new("systemctl")
                .args(["--user", "kill", "--signal=SIGKILL", unit_name])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        if let Some(dir) = cgroup_dir {
            let deadline = Instant::now() + Duration::from_millis(250);
            while dir.is_dir() && !read_cgroup_pids(dir).is_empty() && Instant::now() < deadline {
                let _ = std::fs::write(dir.join("cgroup.kill"), b"1");
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    struct ScopeCleanup {
        unit_name: Option<Arc<str>>,
        shared_cgroup_dir: Arc<Mutex<Option<PathBuf>>>,
        root_pid: u32,
    }

    impl ScopeCleanup {
        fn kill_now(&self) {
            let Some(unit) = self.unit_name.as_deref() else {
                return;
            };
            let dir = self
                .shared_cgroup_dir
                .lock()
                .ok()
                .and_then(|guard| guard.clone())
                .or_else(|| discover_scope_cgroup(self.root_pid, unit));
            kill_scope_cgroup(dir.as_deref(), unit);
        }
    }

    impl Drop for ScopeCleanup {
        fn drop(&mut self) {
            self.kill_now();
        }
    }

    pub(super) fn build_systemd_scope_command(
        command: &Command,
        unit_name: &str,
        child_io: ChildIo,
    ) -> Command {
        let mut wrapped = Command::new("systemd-run");
        wrapped.args([
            "--user",
            "--scope",
            "--quiet",
            &format!("--unit={unit_name}"),
            "-p",
            "MemoryAccounting=yes",
            "--",
        ]);
        wrapped.arg(command.get_program());
        wrapped.args(command.get_args());
        if let Some(dir) = command.get_current_dir() {
            wrapped.current_dir(dir);
        }
        for (key, value) in command.get_envs() {
            match value {
                Some(val) => {
                    wrapped.env(key, val);
                }
                None => {
                    wrapped.env_remove(key);
                }
            }
        }
        apply_child_io(&mut wrapped, child_io);
        wrapped
    }

    fn discover_scope_cgroup(pid: u32, unit_name: &str) -> Option<PathBuf> {
        let raw = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
        let rel = parse_cgroup_v2_path(&raw)?;
        if !rel.ends_with(unit_name) {
            return None;
        }
        let full = PathBuf::from(format!("/sys/fs/cgroup{rel}"));
        full.is_dir().then_some(full)
    }

    struct OwnedCgroup {
        dir: PathBuf,
        procs_file: Option<File>,
    }

    impl OwnedCgroup {
        fn try_create(leaf_name: &str) -> Result<Self, String> {
            if !Path::new("/sys/fs/cgroup/cgroup.controllers").is_file() {
                return Err("cgroup v2 unified hierarchy not mounted".to_owned());
            }
            let raw = std::fs::read_to_string("/proc/self/cgroup")
                .map_err(|err| format!("reading /proc/self/cgroup: {err}"))?;
            let rel = parse_cgroup_v2_path(&raw)
                .ok_or_else(|| "no cgroup v2 entry in /proc/self/cgroup".to_owned())?;
            let self_dir = PathBuf::from(format!("/sys/fs/cgroup{rel}"));

            let mut candidates = vec![self_dir.clone()];
            if let Some(parent) = self_dir.parent()
                && parent.starts_with("/sys/fs/cgroup")
                && parent != Path::new("/sys/fs/cgroup")
            {
                candidates.push(parent.to_path_buf());
            }

            let mut last_reason = String::from("no delegated memory controller found");
            for parent in candidates {
                let subtree = match std::fs::read_to_string(parent.join("cgroup.subtree_control")) {
                    Ok(s) => s,
                    Err(err) => {
                        last_reason =
                            format!("reading {}/cgroup.subtree_control: {err}", parent.display());
                        continue;
                    }
                };
                if !subtree.split_whitespace().any(|c| c == "memory") {
                    last_reason = format!("memory controller not enabled in {}", parent.display());
                    continue;
                }
                let leaf = parent.join(leaf_name);
                if let Err(err) = std::fs::create_dir(&leaf) {
                    last_reason = format!("creating {}: {err}", leaf.display());
                    continue;
                }
                match OpenOptions::new()
                    .write(true)
                    .open(leaf.join("cgroup.procs"))
                {
                    Ok(procs_file) => {
                        return Ok(Self {
                            dir: leaf,
                            procs_file: Some(procs_file),
                        });
                    }
                    Err(err) => {
                        let _ = std::fs::remove_dir(&leaf);
                        last_reason = format!("opening {}/cgroup.procs: {err}", leaf.display());
                    }
                }
            }
            Err(last_reason)
        }

        fn kill_all(&self) {
            let _ = std::fs::write(self.dir.join("cgroup.kill"), b"1");
        }
    }

    impl Drop for OwnedCgroup {
        fn drop(&mut self) {
            drop(self.procs_file.take());
            self.kill_all();
            let deadline = Instant::now() + Duration::from_millis(250);
            loop {
                match std::fs::remove_dir(&self.dir) {
                    Ok(()) => break,
                    Err(err)
                        if err.kind() == std::io::ErrorKind::NotFound
                            || Instant::now() >= deadline =>
                    {
                        break;
                    }
                    Err(_) => {
                        self.kill_all();
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }
        }
    }

    fn attach_cgroup_pre_exec(command: &mut Command, procs_file: &File, err_tx: &PipeWriter) {
        let procs_fd = procs_file.as_raw_fd();
        let err_tx_fd = err_tx.as_raw_fd();
        // SAFETY: `libc::write` and `libc::close` on open fds with stack byte
        // slices are async-signal-safe; both `procs_file` and `err_tx` stay
        // open in the parent until after `spawn()`.
        unsafe {
            command.pre_exec(move || {
                let self_pid = b"0\n";
                let written = libc::write(
                    procs_fd,
                    self_pid.as_ptr().cast::<libc::c_void>(),
                    self_pid.len(),
                );
                if written < 0 {
                    let err = std::io::Error::last_os_error();
                    let raw = err.raw_os_error().unwrap_or(libc::EIO);
                    if is_cgroup_attach_fallback_errno(raw) {
                        let bytes = raw.to_ne_bytes();
                        let _ = libc::write(
                            err_tx_fd,
                            bytes.as_ptr().cast::<libc::c_void>(),
                            bytes.len(),
                        );
                        let _ = libc::close(err_tx_fd);
                        return Ok(());
                    }
                    let _ = libc::close(err_tx_fd);
                    return Err(err);
                }
                let _ = libc::close(err_tx_fd);
                Ok(())
            });
        }
    }

    struct SpawnedChild {
        child: Child,
        owned_cgroup: Option<OwnedCgroup>,
        scope_unit: Option<Arc<str>>,
        initial_cgroup_dir: Option<PathBuf>,
        cgroup_state: CgroupState,
    }

    fn spawn_measured_child(command: &mut Command, child_io: ChildIo) -> Result<SpawnedChild> {
        let leaf_name = next_leaf_name();
        match OwnedCgroup::try_create(&leaf_name) {
            Ok(mut cg) => {
                apply_child_io(command, child_io);
                let (mut err_rx, err_tx) =
                    std::io::pipe().context("creating cgroup attach status pipe")?;
                if let Some(procs_file) = &cg.procs_file {
                    attach_cgroup_pre_exec(command, procs_file, &err_tx);
                }
                let child = command.spawn().context("starting the measured command")?;
                // Drop parent handles once the child has spawned so the status
                // pipe reaches EOF immediately.
                drop(cg.procs_file.take());
                drop(err_tx);
                if let Some(errno) = read_pre_exec_attach_errno(&mut err_rx) {
                    let os_err = std::io::Error::from_raw_os_error(errno);
                    drop(cg);
                    Ok(SpawnedChild {
                        child,
                        owned_cgroup: None,
                        scope_unit: None,
                        initial_cgroup_dir: None,
                        cgroup_state: CgroupState::Unavailable(format!(
                            "cgroup.procs pre_exec attach failed: {os_err}"
                        )),
                    })
                } else {
                    let dir = cg.dir.clone();
                    Ok(SpawnedChild {
                        child,
                        owned_cgroup: Some(cg),
                        scope_unit: None,
                        initial_cgroup_dir: Some(dir),
                        cgroup_state: CgroupState::Active,
                    })
                }
            }
            Err(direct_reason) => {
                if systemd_user_scope_available() {
                    let unit_name = format!("{leaf_name}.scope");
                    let mut wrapped = build_systemd_scope_command(command, &unit_name, child_io);
                    let child = wrapped
                        .spawn()
                        .context("starting the measured command in systemd user scope")?;
                    Ok(SpawnedChild {
                        child,
                        owned_cgroup: None,
                        scope_unit: Some(Arc::<str>::from(unit_name)),
                        initial_cgroup_dir: None,
                        cgroup_state: CgroupState::Active,
                    })
                } else {
                    apply_child_io(command, child_io);
                    let child = command.spawn().context("starting the measured command")?;
                    Ok(SpawnedChild {
                        child,
                        owned_cgroup: None,
                        scope_unit: None,
                        initial_cgroup_dir: None,
                        cgroup_state: CgroupState::Unavailable(direct_reason),
                    })
                }
            }
        }
    }

    fn record_post_exit_cgroup_metrics(
        shared_cgroup_dir: &Mutex<Option<PathBuf>>,
        scope_unit: Option<&str>,
        acc: &Mutex<TreeSampleAccumulator>,
    ) {
        let final_cgroup_dir = shared_cgroup_dir
            .lock()
            .ok()
            .and_then(|guard| guard.clone());
        if let Some(cg) = &final_cgroup_dir {
            let final_peak = read_cgroup_u64(cg, "memory.peak");
            let final_ws = read_cgroup_working_set(cg);
            if let Ok(mut guard) = acc.lock() {
                guard.record_cgroup_post_exit(final_peak, final_ws);
            }
        }
        if let Ok(mut guard) = acc.lock()
            && guard.cgroup_peak_bytes.is_none()
        {
            let reason = if final_cgroup_dir.is_some() {
                "cgroup v2 memory.peak was not readable (memory controller not delegated or unsupported)"
            } else if scope_unit.is_some() {
                "systemd user scope cgroup exited before memory.peak could be observed"
            } else {
                "cgroup v2 memory.peak was not observed"
            };
            guard.downgrade_cgroup_unavailable(reason);
        }
    }

    fn spawn_sampler_thread(
        root_pid: u32,
        scope_unit: Option<Arc<str>>,
        skip_root_if_systemd_run: bool,
        shared_cgroup_dir: Arc<Mutex<Option<PathBuf>>>,
        acc: Arc<Mutex<TreeSampleAccumulator>>,
    ) -> (mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let started = Instant::now();
            loop {
                sample_once(
                    root_pid,
                    scope_unit.as_deref(),
                    skip_root_if_systemd_run,
                    &shared_cgroup_dir,
                    &acc,
                    None,
                );
                let interval = if started.elapsed() < FAST_WINDOW {
                    FAST_INTERVAL
                } else {
                    STEADY_INTERVAL
                };
                match stop_rx.recv_timeout(interval) {
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        (stop_tx, handle)
    }

    pub(super) fn measure_child(
        command: &mut Command,
        child_io: ChildIo,
        initial_phase: Phase,
        drive: impl FnOnce(&mut Child, &PhaseHandle) -> Result<()>,
    ) -> Result<Resident> {
        let SpawnedChild {
            mut child,
            owned_cgroup,
            scope_unit,
            mut initial_cgroup_dir,
            cgroup_state,
        } = spawn_measured_child(command, child_io)?;

        let root_pid = child.id();
        let scope_exec_observed = if let Some(unit) = scope_unit.as_deref() {
            let ready = wait_for_scope_exec(root_pid, unit);
            if ready.cgroup_dir.is_some() {
                initial_cgroup_dir = ready.cgroup_dir;
            }
            ready.exec_observed
        } else {
            true
        };
        let skip_root_if_systemd_run = scope_unit.is_some() && !scope_exec_observed;
        let shared_cgroup_dir = Arc::new(Mutex::new(initial_cgroup_dir));
        let scope_cleanup = ScopeCleanup {
            unit_name: scope_unit.clone(),
            shared_cgroup_dir: Arc::clone(&shared_cgroup_dir),
            root_pid,
        };

        let acc = Arc::new(Mutex::new({
            let mut a = TreeSampleAccumulator::new(root_pid, cgroup_state);
            a.set_active_phase(initial_phase);
            a
        }));

        let exec_sampler = scope_exec_observed.then(|| executable::Sampler::start(root_pid));
        let (stop_tx, sampler_thread) = spawn_sampler_thread(
            root_pid,
            scope_unit.clone(),
            skip_root_if_systemd_run,
            Arc::clone(&shared_cgroup_dir),
            Arc::clone(&acc),
        );

        let mark_acc = Arc::clone(&acc);
        let mark_cg = Arc::clone(&shared_cgroup_dir);
        let mark_unit = scope_unit.clone();
        let phase_handle = PhaseHandle {
            on_mark: Box::new(move |phase| {
                sample_once(
                    root_pid,
                    mark_unit.as_deref(),
                    skip_root_if_systemd_run,
                    &mark_cg,
                    &mark_acc,
                    Some(phase),
                );
            }),
        };

        let driven = drive(&mut child, &phase_handle);
        drop(phase_handle);
        if driven.is_err() {
            if let Some(cg) = &owned_cgroup {
                cg.kill_all();
            } else {
                scope_cleanup.kill_now();
            }
            let _ = child.kill();
        }

        let status = child.wait().context("waiting for the measured command");
        let _ = stop_tx.send(());
        let _ = sampler_thread.join();
        let executable_bytes = exec_sampler.and_then(executable::Sampler::finish);

        // Read final cgroup v2 counters while the leaf/scope cgroup is still open.
        record_post_exit_cgroup_metrics(&shared_cgroup_dir, scope_unit.as_deref(), &acc);

        // Explicitly drop cgroup/scope after reading final counters (kills any stray descendants).
        drop(owned_cgroup);
        drop(scope_cleanup);

        let status = status?;
        driven?;
        if !status.success() {
            bail!("the measured command exited with {status}");
        }

        let rusage_fallback = read_getrusage_max_rss().ok();
        let acc = Arc::try_unwrap(acc)
            .ok()
            .and_then(|mutex| mutex.into_inner().ok())
            .expect("invariant: sampler thread joined and PhaseHandle dropped before finalize");
        Ok(acc.finalize(executable_bytes, rusage_fallback))
    }

    fn resolve_live_cgroup_dir(
        root_pid: u32,
        scope_unit: Option<&str>,
        shared_cgroup_dir: &Mutex<Option<PathBuf>>,
    ) -> Option<PathBuf> {
        if let Ok(guard) = shared_cgroup_dir.lock()
            && let Some(dir) = guard.as_ref()
        {
            return Some(dir.clone());
        }
        let unit_name = scope_unit?;
        let discovered = discover_scope_cgroup(root_pid, unit_name)?;
        if let Ok(mut guard) = shared_cgroup_dir.lock() {
            *guard = Some(discovered.clone());
        }
        Some(discovered)
    }

    fn sample_once(
        root_pid: u32,
        scope_unit: Option<&str>,
        skip_root_if_systemd_run: bool,
        shared_cgroup_dir: &Mutex<Option<PathBuf>>,
        acc: &Mutex<TreeSampleAccumulator>,
        marker: Option<Phase>,
    ) {
        let cgroup_dir = resolve_live_cgroup_dir(root_pid, scope_unit, shared_cgroup_dir);
        let mut pid_set = BTreeSet::new();
        if let Some(cg) = cgroup_dir.as_deref() {
            for pid in read_cgroup_pids(cg) {
                pid_set.insert(pid);
            }
        }
        for pid in collect_proc_descendants(root_pid) {
            pid_set.insert(pid);
        }

        let mut per_pid = Vec::with_capacity(pid_set.len());
        let mut errors = TickErrors::default();
        for pid in pid_set {
            if skip_root_if_systemd_run && pid == root_pid && pid_is_systemd_run(pid) {
                continue;
            }
            match std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
                Ok(raw) => {
                    if let Some(sample) = parse_smaps_rollup_bytes(&raw) {
                        per_pid.push((pid, sample));
                    } else if is_pid_alive_not_zombie(pid) {
                        errors.malformed_smaps = errors.malformed_smaps.saturating_add(1);
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                    errors.permission_denied = errors.permission_denied.saturating_add(1);
                }
                Err(_) => {
                    // Process exited between PID enumeration and read; not an invalid sample.
                }
            }
        }

        let cgroup_ws = cgroup_dir.as_deref().and_then(read_cgroup_working_set);
        let cgroup_peak = cgroup_dir
            .as_deref()
            .and_then(|cg| read_cgroup_u64(cg, "memory.peak"));

        if let Ok(mut guard) = acc.lock() {
            guard.record_tick(marker, &per_pid, cgroup_ws, cgroup_peak, errors);
        }
    }

    fn read_cgroup_u64(cg: &Path, file: &str) -> Option<u64> {
        std::fs::read_to_string(cg.join(file))
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
    }

    fn read_cgroup_working_set(cg: &Path) -> Option<u64> {
        let current = read_cgroup_u64(cg, "memory.current")?;
        let inactive_file = std::fs::read_to_string(cg.join("memory.stat"))
            .ok()
            .and_then(|raw| parse_cgroup_memory_stat_inactive_file(&raw));
        Some(compute_cgroup_working_set_bytes(current, inactive_file))
    }

    fn read_cgroup_pids(cg: &Path) -> Vec<u32> {
        std::fs::read_to_string(cg.join("cgroup.procs"))
            .ok()
            .map(|raw| {
                raw.lines()
                    .filter_map(|line| line.trim().parse::<u32>().ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn parse_ppid_from_stat(stat: &str) -> Option<u32> {
        let after_comm = stat.rsplit_once(')')?.1;
        after_comm.split_whitespace().nth(1)?.parse::<u32>().ok()
    }

    fn collect_proc_descendants(root_pid: u32) -> Vec<u32> {
        let mut visited = BTreeSet::new();
        let mut stack = vec![root_pid];
        let mut out = Vec::new();
        let mut saw_task_children = false;

        while let Some(pid) = stack.pop() {
            if !visited.insert(pid) {
                continue;
            }
            if is_pid_alive_not_zombie(pid) {
                out.push(pid);
            }
            let task_dir = PathBuf::from(format!("/proc/{pid}/task"));
            if let Ok(entries) = std::fs::read_dir(task_dir) {
                for entry in entries.flatten() {
                    if let Ok(raw) = std::fs::read_to_string(entry.path().join("children")) {
                        saw_task_children = true;
                        stack.extend(
                            raw.split_whitespace()
                                .filter_map(|tok| tok.parse::<u32>().ok()),
                        );
                    }
                }
            }
        }

        if saw_task_children {
            return out;
        }

        let mut children_map: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        if let Ok(entries) = std::fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let Some(pid) = entry
                    .file_name()
                    .to_str()
                    .and_then(|s| s.parse::<u32>().ok())
                else {
                    continue;
                };
                if let Ok(stat) = std::fs::read_to_string(entry.path().join("stat"))
                    && let Some(ppid) = parse_ppid_from_stat(&stat)
                {
                    children_map.entry(ppid).or_default().push(pid);
                }
            }
        }

        let mut fallback_visited = BTreeSet::new();
        let mut fallback_stack = vec![root_pid];
        let mut fallback_out = Vec::new();
        while let Some(pid) = fallback_stack.pop() {
            if fallback_visited.insert(pid) {
                if is_pid_alive_not_zombie(pid) {
                    fallback_out.push(pid);
                }
                if let Some(kids) = children_map.get(&pid) {
                    fallback_stack.extend(kids.iter().copied());
                }
            }
        }
        fallback_out
    }

    fn is_pid_alive_not_zombie(pid: u32) -> bool {
        let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        if raw_pid <= 1 {
            return false;
        }
        // SAFETY: signal 0 queries process existence without delivering a signal.
        let exists = unsafe { libc::kill(raw_pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        if !exists {
            return false;
        }
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some((_, after)) = stat.rsplit_once(')')
            && after.split_whitespace().next() == Some("Z")
        {
            return false;
        }
        true
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::collections::BTreeSet;
    use std::ffi::{c_int, c_void};
    use std::process::{Child, Command};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    use anyhow::{Context as _, Result, bail};

    use super::{
        CgroupState, Phase, PhaseHandle, Resident, RssMetric, SmapsRollupSample, TickErrors,
        TreeSampleAccumulator, read_getrusage_max_rss,
    };

    const INTERVAL: Duration = Duration::from_millis(5);

    pub(super) fn measure_child(
        command: &mut Command,
        initial_phase: Phase,
        drive: impl FnOnce(&mut Child, &PhaseHandle) -> Result<()>,
    ) -> Result<Resident> {
        let mut child = command.spawn().context("starting the measured command")?;
        let root_pid = child.id();
        let acc = Arc::new(Mutex::new({
            let mut a = TreeSampleAccumulator::new(
                root_pid,
                CgroupState::Unavailable("macOS host".to_owned()),
            );
            a.set_active_phase(initial_phase);
            a
        }));

        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let sampler_acc = Arc::clone(&acc);
        let sampler_thread = std::thread::spawn(move || {
            loop {
                sample_once(root_pid, &sampler_acc, None);
                match stop_rx.recv_timeout(INTERVAL) {
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });

        let mark_acc = Arc::clone(&acc);
        let phase_handle = PhaseHandle {
            on_mark: Box::new(move |phase| sample_once(root_pid, &mark_acc, Some(phase))),
        };

        let driven = drive(&mut child, &phase_handle);
        drop(phase_handle);
        if driven.is_err() {
            let _ = child.kill();
        }
        let status = child.wait().context("waiting for the measured command");
        let _ = stop_tx.send(());
        let _ = sampler_thread.join();
        let status = status?;
        driven?;
        if !status.success() {
            bail!("the measured command exited with {status}");
        }

        let rusage_fallback = read_getrusage_max_rss().ok();
        let mut resident = Arc::try_unwrap(acc)
            .ok()
            .and_then(|mutex| mutex.into_inner().ok())
            .expect("invariant: sampler thread joined before finalize")
            .finalize(None, rusage_fallback);
        if resident.metric == RssMetric::SumPss {
            resident.metric = RssMetric::PhysFootprint;
            resident.fallback_metric = Some(RssMetric::PhysFootprint);
            resident.fallback_reason = Some(
                "macOS lacks Linux cgroup v2 sum_pss; measured recursive proc_pid_rusage phys_footprint"
                    .to_owned(),
            );
        }
        Ok(resident)
    }

    fn sample_once(root_pid: u32, acc: &Mutex<TreeSampleAccumulator>, marker: Option<Phase>) {
        let pids = collect_descendants(root_pid);
        let mut per_pid = Vec::with_capacity(pids.len());
        for pid in pids {
            if let Some(fp) = read_pid_phys_footprint(pid) {
                per_pid.push((pid, SmapsRollupSample::new(fp, Some(fp))));
            }
        }
        if let Ok(mut guard) = acc.lock() {
            guard.record_tick(marker, &per_pid, None, None, TickErrors::default());
        }
    }

    fn read_pid_phys_footprint(pid: u32) -> Option<u64> {
        let raw_pid = c_int::try_from(pid).ok()?;
        let mut info = std::mem::MaybeUninit::<libc::rusage_info_v4>::zeroed();
        // SAFETY: `info` is a writable `rusage_info_v4` matching `RUSAGE_INFO_V4`.
        let rc = unsafe {
            libc::proc_pid_rusage(
                raw_pid,
                libc::RUSAGE_INFO_V4,
                info.as_mut_ptr().cast::<libc::rusage_info_t>(),
            )
        };
        if rc != 0 {
            return None;
        }
        // SAFETY: `proc_pid_rusage` returned 0 so `info` is initialized.
        let info = unsafe { info.assume_init() };
        Some(info.ri_phys_footprint)
    }

    fn collect_descendants(root: u32) -> Vec<u32> {
        let mut visited = BTreeSet::new();
        let mut stack = vec![root];
        let mut out = Vec::new();
        while let Some(pid) = stack.pop() {
            if !visited.insert(pid) {
                continue;
            }
            out.push(pid);
            if let Ok(raw) = c_int::try_from(pid) {
                stack.extend(direct_children(raw));
            }
        }
        out
    }

    fn direct_children(pid: c_int) -> Vec<u32> {
        let mut pids = vec![0 as libc::pid_t; 256];
        loop {
            let Ok(size) = c_int::try_from(pids.len() * size_of::<libc::pid_t>()) else {
                return Vec::new();
            };
            // SAFETY: `pids` holds `size` writable bytes.
            let count =
                unsafe { libc::proc_listchildpids(pid, pids.as_mut_ptr().cast::<c_void>(), size) };
            let Ok(count) = usize::try_from(count) else {
                return Vec::new();
            };
            if count < pids.len() {
                return pids[..count]
                    .iter()
                    .filter_map(|child| u32::try_from(*child).ok())
                    .collect();
            }
            pids.resize(pids.len() * 2, 0);
        }
    }
}

#[cfg(target_os = "windows")]
mod windows {
    use std::collections::{BTreeMap, BTreeSet};
    use std::os::windows::io::AsRawHandle as _;
    use std::process::{Child, Command};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    use anyhow::{Context as _, Result, bail};
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    use super::{
        CgroupState, Phase, PhaseHandle, Resident, RssMetric, SmapsRollupSample, TickErrors,
        TreeSampleAccumulator,
    };

    const INTERVAL: Duration = Duration::from_millis(5);

    pub(super) fn measure_child(
        command: &mut Command,
        initial_phase: Phase,
        drive: impl FnOnce(&mut Child, &PhaseHandle) -> Result<()>,
    ) -> Result<Resident> {
        let mut child = command.spawn().context("starting the measured command")?;
        let root_pid = child.id();
        let acc = Arc::new(Mutex::new({
            let mut a = TreeSampleAccumulator::new(
                root_pid,
                CgroupState::Unavailable("Windows host".to_owned()),
            );
            a.set_active_phase(initial_phase);
            a
        }));

        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let sampler_acc = Arc::clone(&acc);
        let sampler_thread = std::thread::spawn(move || {
            loop {
                sample_once(root_pid, &sampler_acc, None);
                match stop_rx.recv_timeout(INTERVAL) {
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });

        let mark_acc = Arc::clone(&acc);
        let phase_handle = PhaseHandle {
            on_mark: Box::new(move |phase| sample_once(root_pid, &mark_acc, Some(phase))),
        };

        let driven = drive(&mut child, &phase_handle);
        drop(phase_handle);
        if driven.is_err() {
            let _ = child.kill();
        }
        let status = child.wait().context("waiting for the measured command");
        let _ = stop_tx.send(());
        let _ = sampler_thread.join();
        let status = status?;
        driven?;
        if !status.success() {
            bail!("the measured command exited with {status}");
        }

        let fallback_ws = read_child_peak_working_set(&child).ok();
        let mut resident = Arc::try_unwrap(acc)
            .ok()
            .and_then(|mutex| mutex.into_inner().ok())
            .expect("invariant: sampler thread joined before finalize")
            .finalize(None, fallback_ws);
        if resident.metric == RssMetric::SumPss {
            resident.metric = RssMetric::PrivateWorkingSet;
            resident.fallback_metric = Some(RssMetric::PrivateWorkingSet);
            resident.fallback_reason = Some(
                "Windows lacks Linux cgroup v2 sum_pss; measured process-tree working set via ToolHelp and GetProcessMemoryInfo"
                    .to_owned(),
            );
        } else if resident.metric == RssMetric::GetrusageMaxRss {
            resident.metric = RssMetric::GetProcessMemoryInfoPeakWorkingSet;
            resident.fallback_metric = Some(RssMetric::GetProcessMemoryInfoPeakWorkingSet);
            resident.fallback_reason = Some(
                "no live process-tree working-set sample collected before exit; fell back to root child GetProcessMemoryInfo PeakWorkingSetSize"
                    .to_owned(),
            );
        }
        Ok(resident)
    }

    fn read_child_peak_working_set(child: &Child) -> Result<u64> {
        let mut counters = PROCESS_MEMORY_COUNTERS::default();
        let size = u32::try_from(size_of::<PROCESS_MEMORY_COUNTERS>())
            .expect("invariant: the counters' size fits a u32");
        // SAFETY: the handle is the child's, open until `child` drops, and
        // `counters` is a valid, writable struct of the size passed.
        if unsafe { GetProcessMemoryInfo(child.as_raw_handle(), &raw mut counters, size) } == 0 {
            return Err(std::io::Error::last_os_error()).context("reading GetProcessMemoryInfo");
        }
        Ok(u64::try_from(counters.PeakWorkingSetSize).expect("invariant: a usize fits a u64"))
    }

    fn sample_once(root_pid: u32, acc: &Mutex<TreeSampleAccumulator>, marker: Option<Phase>) {
        let pids = collect_descendants(root_pid);
        let mut per_pid = Vec::with_capacity(pids.len());
        for pid in pids {
            if let Some(ws) = read_pid_working_set(pid) {
                per_pid.push((pid, SmapsRollupSample::new(ws, Some(ws))));
            }
        }
        if let Ok(mut guard) = acc.lock() {
            guard.record_tick(marker, &per_pid, None, None, TickErrors::default());
        }
    }

    fn read_pid_working_set(pid: u32) -> Option<u64> {
        // SAFETY: opening a read-only process handle for memory inspection.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return None;
        }
        let mut counters = PROCESS_MEMORY_COUNTERS::default();
        let size = u32::try_from(size_of::<PROCESS_MEMORY_COUNTERS>())
            .expect("invariant: the counters' size fits a u32");
        // SAFETY: `handle` is valid and `counters` is writable with matching `size`.
        let ok = unsafe { GetProcessMemoryInfo(handle, &raw mut counters, size) };
        // SAFETY: closing the handle opened above.
        unsafe {
            CloseHandle(handle);
        }
        if ok == 0 {
            return None;
        }
        u64::try_from(counters.WorkingSetSize).ok()
    }

    fn collect_descendants(root_pid: u32) -> Vec<u32> {
        // SAFETY: taking a read-only snapshot of running processes.
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return vec![root_pid];
        }
        let mut children_map: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        // SAFETY: zeroed `PROCESSENTRY32W` with `dwSize` initialized as required.
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = u32::try_from(size_of::<PROCESSENTRY32W>())
            .expect("invariant: PROCESSENTRY32W size fits a u32");
        // SAFETY: `snap` is a valid snapshot handle and `entry.dwSize` is set.
        if unsafe { Process32FirstW(snap, &raw mut entry) } != 0 {
            loop {
                children_map
                    .entry(entry.th32ParentProcessID)
                    .or_default()
                    .push(entry.th32ProcessID);
                // SAFETY: advancing iteration on the same valid snapshot.
                if unsafe { Process32NextW(snap, &raw mut entry) } == 0 {
                    break;
                }
            }
        }
        // SAFETY: closing the ToolHelp snapshot handle.
        unsafe {
            CloseHandle(snap);
        }

        let mut visited = BTreeSet::new();
        let mut stack = vec![root_pid];
        let mut out = Vec::new();
        while let Some(pid) = stack.pop() {
            if visited.insert(pid) {
                out.push(pid);
                if let Some(kids) = children_map.get(&pid) {
                    stack.extend(kids.iter().copied());
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn parses_smaps_rollup_and_flags_missing_pss_as_invalid() {
        let valid = "\
7f0000000000-7fff00000000 ---p 00000000 00:00 0                          [rollup]
Rss:               24576 kB
Pss:               16384 kB
Private_Clean:      2048 kB
Private_Dirty:     10240 kB
Anonymous:         10240 kB
";
        let sample = parse_smaps_rollup_bytes(valid).expect("valid smaps_rollup parses");
        assert_eq!(sample.pss, 16_384 * 1024);
        assert_eq!(sample.uss, Some(12_288 * 1024));

        let missing_pss = "Rss: 4096 kB\nAnonymous: 2048 kB\n";
        assert!(
            parse_smaps_rollup_bytes(missing_pss).is_none(),
            "smaps_rollup without Pss must be treated as invalid"
        );
    }

    #[test]
    fn parses_cgroup_v2_path_and_working_set_bytes() {
        let cgroup_file = "0::/user.slice/user-1000.slice/user@1000.service/app.slice\n";
        assert_eq!(
            parse_cgroup_v2_path(cgroup_file).as_deref(),
            Some("/user.slice/user-1000.slice/user@1000.service/app.slice")
        );

        let stat = "anon 12582912\nfile 8388608\ninactive_file 4194304\nactive_file 4194304\n";
        assert_eq!(
            parse_cgroup_memory_stat_inactive_file(stat),
            Some(4_194_304)
        );
        assert_eq!(
            compute_cgroup_working_set_bytes(20_971_520, Some(4_194_304)),
            16_777_216
        );
    }

    #[test]
    fn accumulator_sums_simultaneous_descendants_separates_phases_and_distinguishes_short_lived_child()
     {
        let mut acc = TreeSampleAccumulator::new(100, CgroupState::Active);

        // First protocol exchange: root alone holds 8 MiB.
        acc.record_tick(
            Some(Phase::FirstExchange),
            &[(100, SmapsRollupSample::pss_only(8 * MIB))],
            Some(9 * MIB),
            Some(9 * MIB),
            TickErrors::default(),
        );

        // Idle checkpoint: root settles at 10 MiB.
        acc.record_tick(
            Some(Phase::Idle),
            &[(100, SmapsRollupSample::pss_only(10 * MIB))],
            Some(11 * MIB),
            Some(11 * MIB),
            TickErrors::default(),
        );

        // First delivered result: root holds 14 MiB.
        acc.record_tick(
            Some(Phase::FirstDeliveredResult),
            &[(100, SmapsRollupSample::pss_only(14 * MIB))],
            Some(15 * MIB),
            Some(15 * MIB),
            TickErrors::default(),
        );

        // Workload burst: root (16 MiB) + short-lived forked child 201 (40 MiB) simultaneously = 56 MiB.
        acc.record_tick(
            Some(Phase::Workload),
            &[
                (100, SmapsRollupSample::pss_only(16 * MIB)),
                (201, SmapsRollupSample::pss_only(40 * MIB)),
            ],
            Some(58 * MIB),
            Some(60 * MIB),
            TickErrors::default(),
        );

        // A periodic tick after the child exits still belongs to the workload.
        acc.record_tick(
            None,
            &[(100, SmapsRollupSample::pss_only(16 * MIB))],
            Some(18 * MIB),
            Some(60 * MIB),
            TickErrors::default(),
        );

        // A final burst between ticks is visible only in the kernel high-water mark.
        acc.record_cgroup_post_exit(Some(96 * MIB), None);

        let resident = acc.finalize(None, None);
        assert_eq!(resident.metric, RssMetric::SumPss);
        assert_eq!(resident.peak_bytes, 56 * MIB);
        assert_eq!(resident.working_set_bytes, Some(58 * MIB));
        assert_eq!(resident.cgroup_peak_bytes, Some(96 * MIB));
        // The child's own peak remains distinct from both whole-tree readings.
        assert_eq!(resident.descendants_observed, 1);
        assert_eq!(resident.child_peak_bytes, Some(40 * MIB));
        assert!(resident.child_peak_bytes.unwrap() < resident.peak_bytes);
        // Phases cleanly separated.
        assert_eq!(resident.phases.first_exchange, Some(8 * MIB));
        assert_eq!(resident.phases.idle, Some(10 * MIB));
        assert_eq!(resident.phases.first_delivered_result, Some(14 * MIB));
        assert_eq!(resident.phases.workload_peak, Some(56 * MIB));
        // Clean Linux cgroup v2 sum(PSS) run has no fallback and zero invalid samples.
        assert_eq!(resident.fallback_metric, None);
        assert_eq!(resident.fallback_reason, None);
        assert_eq!(resident.invalid_samples, 0);
        assert_eq!(resident.invalid_sample_reason, None);
    }

    #[test]
    fn accumulator_discloses_fallback_metric_and_invalid_samples() {
        // Case 1: Sub-millisecond child exits before any smaps_rollup sample, cgroup v2 memory.peak catches it.
        let mut cgroup_only = TreeSampleAccumulator::new(100, CgroupState::Active);
        cgroup_only.record_cgroup_post_exit(Some(24 * MIB), Some(22 * MIB));
        let res = cgroup_only.finalize(None, Some(20 * MIB));
        assert_eq!(res.metric, RssMetric::CgroupMemoryPeak);
        assert_eq!(res.peak_bytes, 24 * MIB);
        assert_eq!(res.phases.workload_peak, Some(24 * MIB));
        assert_eq!(res.working_set_bytes, Some(22 * MIB));
        assert_eq!(res.fallback_metric, Some(RssMetric::CgroupMemoryPeak));
        assert!(
            res.fallback_reason
                .as_deref()
                .is_some_and(|r| r.contains("memory.peak")),
            "expected memory.peak fallback disclosure, got {:?}",
            res.fallback_reason
        );
        assert_eq!(res.invalid_samples, 1);
        assert!(
            res.invalid_sample_reason
                .as_deref()
                .is_some_and(|r| r.contains("exited before")),
            "expected exited-before-sample disclosure, got {:?}",
            res.invalid_sample_reason
        );

        // Case 2: PermissionDenied on a descendant is disclosed as an invalid sample alongside sum_pss.
        let mut partial = TreeSampleAccumulator::new(
            100,
            CgroupState::Unavailable("no memory controller in subtree_control".to_owned()),
        );
        partial.record_tick(
            Some(Phase::Workload),
            &[(100, SmapsRollupSample::new(12 * MIB, Some(10 * MIB)))],
            None,
            None,
            TickErrors {
                permission_denied: 1,
                malformed_smaps: 1,
            },
        );
        let res = partial.finalize(None, None);
        assert_eq!(res.metric, RssMetric::SumPss);
        assert_eq!(res.peak_bytes, 12 * MIB);
        assert_eq!(res.working_set_bytes, Some(10 * MIB));
        assert_eq!(res.fallback_metric, Some(RssMetric::SumPss));
        assert!(
            res.fallback_reason
                .as_deref()
                .is_some_and(|r| r.contains("cgroup v2 unavailable")),
            "expected cgroup fallback disclosure, got {:?}",
            res.fallback_reason
        );
        assert_eq!(res.invalid_samples, 2);
        let invalid_reason = res.invalid_sample_reason.as_deref().unwrap_or_default();
        assert!(
            invalid_reason.contains("permission_denied") && invalid_reason.contains("malformed"),
            "expected denied+malformed disclosure, got {invalid_reason:?}"
        );
    }

    #[test]
    fn a_phase_without_a_live_reading_never_borrows_a_previous_ticks_sample() {
        let mut acc = TreeSampleAccumulator::new(100, CgroupState::Active);
        acc.record_tick(
            Some(Phase::FirstExchange),
            &[(100, SmapsRollupSample::pss_only(8 * MIB))],
            None,
            Some(9 * MIB),
            TickErrors::default(),
        );

        acc.record_tick(
            Some(Phase::Idle),
            &[],
            None,
            Some(96 * MIB),
            TickErrors::default(),
        );
        acc.record_tick(
            Some(Phase::Workload),
            &[],
            None,
            Some(96 * MIB),
            TickErrors::default(),
        );

        let resident = acc.finalize(None, None);
        assert_eq!(resident.phases.first_exchange, Some(8 * MIB));
        assert_eq!(resident.phases.idle, None);
        assert_eq!(resident.phases.workload_peak, None);
        assert_eq!(resident.peak_bytes, 8 * MIB);
        assert_eq!(resident.cgroup_peak_bytes, Some(96 * MIB));
    }

    #[test]
    fn first_delivered_result_phase_is_not_overwritten_by_later_mark() {
        let mut acc = TreeSampleAccumulator::new(100, CgroupState::Active);

        acc.record_tick(
            Some(Phase::FirstDeliveredResult),
            &[(100, SmapsRollupSample::pss_only(14 * MIB))],
            Some(15 * MIB),
            Some(15 * MIB),
            TickErrors::default(),
        );

        // Simulate end-of-crawl peak memory followed by a stray second mark.
        acc.record_tick(
            Some(Phase::Workload),
            &[(100, SmapsRollupSample::pss_only(56 * MIB))],
            Some(58 * MIB),
            Some(60 * MIB),
            TickErrors::default(),
        );

        acc.record_tick(
            Some(Phase::FirstDeliveredResult),
            &[(100, SmapsRollupSample::pss_only(56 * MIB))],
            Some(58 * MIB),
            Some(60 * MIB),
            TickErrors::default(),
        );

        let resident = acc.finalize(None, None);
        assert_eq!(
            resident.phases.first_delivered_result,
            Some(14 * MIB),
            "subsequent FirstDeliveredResult mark must not overwrite the first measurement"
        );
        assert_eq!(resident.phases.workload_peak, Some(56 * MIB));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_pre_exec_attach_fallback_and_systemd_scope_command_preserve_contract() {
        use std::io::Write as _;

        assert!(linux::is_cgroup_attach_fallback_errno(libc::EACCES));
        assert!(linux::is_cgroup_attach_fallback_errno(libc::EBUSY));
        assert!(linux::is_cgroup_attach_fallback_errno(libc::EPERM));
        assert!(!linux::is_cgroup_attach_fallback_errno(libc::ENOENT));

        let (mut rx, mut tx) = std::io::pipe().expect("invariant: status pipe");
        tx.write_all(&libc::EACCES.to_ne_bytes())
            .expect("invariant: write errno");
        drop(tx);
        assert_eq!(
            linux::read_pre_exec_attach_errno(&mut rx),
            Some(libc::EACCES)
        );

        let (mut ok_rx, ok_tx) = std::io::pipe().expect("invariant: status pipe");
        drop(ok_tx);
        assert_eq!(linux::read_pre_exec_attach_errno(&mut ok_rx), None);

        let mut original = Command::new("/usr/bin/env");
        original
            .args(["--", "true"])
            .current_dir("/tmp")
            .env("GOODFETCH_TEST_KEEP", "1")
            .env_remove("GOODFETCH_TEST_DROP");
        let wrapped =
            linux::build_systemd_scope_command(&original, "goodfetch-test.scope", ChildIo::Piped);
        assert_eq!(wrapped.get_program(), "systemd-run");
        let args: Vec<&str> = wrapped
            .get_args()
            .map(|a| a.to_str().expect("utf-8 arg"))
            .collect();
        assert_eq!(
            args,
            vec![
                "--user",
                "--scope",
                "--quiet",
                "--unit=goodfetch-test.scope",
                "-p",
                "MemoryAccounting=yes",
                "--",
                "/usr/bin/env",
                "--",
                "true",
            ]
        );
        assert_eq!(
            wrapped.get_current_dir(),
            Some(std::path::Path::new("/tmp"))
        );
        let envs: Vec<_> = wrapped.get_envs().collect();
        assert!(envs.contains(&(
            std::ffi::OsStr::new("GOODFETCH_TEST_KEEP"),
            Some(std::ffi::OsStr::new("1"))
        )));
        assert!(envs.contains(&(std::ffi::OsStr::new("GOODFETCH_TEST_DROP"), None)));

        assert!(linux::exe_is_systemd_run(std::path::Path::new(
            "/usr/bin/systemd-run"
        )));
        assert!(linux::exe_is_systemd_run(std::path::Path::new(
            "/usr/bin/systemd-run (deleted)"
        )));
        assert!(!linux::exe_is_systemd_run(std::path::Path::new(
            "/usr/bin/gnusleep"
        )));
        assert!(!linux::exe_is_systemd_run(std::path::Path::new(
            "/usr/local/bin/systemd-run-helper"
        )));
    }

    #[test]
    fn accumulator_downgrades_active_cgroup_when_cgroup_peak_is_absent() {
        let mut acc = TreeSampleAccumulator::new(100, CgroupState::Active);
        acc.record_tick(
            Some(Phase::Workload),
            &[(100, SmapsRollupSample::new(8 * MIB, Some(6 * MIB)))],
            None,
            None,
            TickErrors::default(),
        );
        acc.record_cgroup_post_exit(None, None);
        let resident = acc.finalize(None, None);
        assert_eq!(resident.metric, RssMetric::SumPss);
        assert_eq!(resident.cgroup_peak_bytes, None);
        assert_eq!(resident.fallback_metric, Some(RssMetric::SumPss));
        assert!(
            resident
                .fallback_reason
                .as_deref()
                .is_some_and(|r| r.contains("memory.peak")),
            "expected explicit memory.peak fallback disclosure, got {:?}",
            resident.fallback_reason
        );

        let mut custom = TreeSampleAccumulator::new(100, CgroupState::Active);
        custom.record_tick(
            Some(Phase::Workload),
            &[(100, SmapsRollupSample::new(8 * MIB, Some(6 * MIB)))],
            None,
            None,
            TickErrors::default(),
        );
        custom.downgrade_cgroup_unavailable("memory controller not delegated");
        let resident = custom.finalize(None, None);
        assert_eq!(resident.fallback_metric, Some(RssMetric::SumPss));
        assert!(
            resident
                .fallback_reason
                .as_deref()
                .is_some_and(|r| r.contains("memory controller not delegated")),
            "expected custom downgrade disclosure, got {:?}",
            resident.fallback_reason
        );
    }
}
