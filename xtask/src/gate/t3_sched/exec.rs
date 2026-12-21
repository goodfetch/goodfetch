//! OS execution adapter for `xtask gate t3 schedule`:
//! - Linux `systemd-run --user --scope --slice=goodfetch-gate.slice` sibling
//!   scope isolation (probed up front; clean fallback to `serial` when
//!   unavailable — no `taskset -c` fallback).
//! - Own Unix process group per phase via `crate::child_cargo::set_own_process_group`.
//! - `SIGTERM`/`SIGINT` teardown signaling every active process group (with
//!   per-node grace windows — 360 s for fuzz phases, 5 s default — and
//!   `systemctl --user kill -s KILL --kill-who=all` scope escalation), removing
//!   `target/stress-base` and snapshotting JUnit XML strictly after child exit,
//!   flushing interrupted deferred records, and releasing the quiet-share lock.
//! - Live `perf` output tee detecting `goodfetch-perf-tail-active <=2` and
//!   narrowing `perf`'s scope via `systemctl --user set-property` at most once.
//! - Strictly serialized deferred `phase-record` (`subblocks.tsv`),
//!   `phase-checkpoint record` (`t3-checkpoints/*.tsv`), and
//!   `goodfetch-t3-timings.jsonl` appends inside `StepExecutor::record()`.
//!
//! Size: one cohesive concern — the OS process-group, cgroup v2 scope, signal
//! teardown, and serialized recording adapter for `xtask gate t3 schedule`.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use jiff::Timestamp;
use serde::Deserialize;

use super::{
    CpuSet, DEFAULT_MIN_TWO_LANE_MEM_GIB, DemandDowngradeEvent, FuzzScope, LANE_PSI_FRESHNESS,
    Lane, MemoryHighLimit, PERF_TAIL_ACTIVE_MARKER, PERF_TAIL_CORES, PerfScope, PhaseExecOutput,
    PhaseRunner, PlanInput, ResolvedNodeGrant, ResourceProbe, ResourceSample, ScheduleArguments,
    ScheduleMode, T3NodeSpec, T3SchedulePlan, T3ScheduledExecutor, build_t3_plan,
    check_print_plan_or_records, collect_per_phase_timeout_overrides, discover_fuzz_target_count,
    ensure_valid_commit_label, estimate_phase_duration_from_timings, execute_t3_plan,
    exit_code_from_status, format_realized_order, parse_mem_available_gib,
    parse_optional_pos_u64_env, parse_optional_u64_env, read_lane_m_override, read_memory_high_env,
    read_veto_policy, render_plan,
};
use crate::child_cargo;
use crate::environment::Environment;
use crate::gate::dag::{
    DagNode, FailureClass, FatalGateError, HaltKind, RawExecutionResult, RecordStatus,
    StepExecutionRequest,
};
use crate::gate::t3_common::{T3Mode, no_resume_enabled};
use crate::quiet_host::{HostLockGuard, QUIET_SHARE_LOCK_HELD_ENV};
use crate::{git, output, sweep_target};

const DEFAULT_SHUTDOWN_GRACE_MS: u64 = 5_000;
const HOST_PROBE_TTL: Duration = Duration::from_secs(1);
const PERF_TEE_SHUTDOWN_DRAIN: Duration = Duration::from_millis(250);

static STOP_SIGNAL: AtomicI32 = AtomicI32::new(0);
static UNIT_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(unix)]
#[expect(
    unsafe_code,
    reason = "install async-signal-safe SIGTERM/SIGINT handler and signal child process groups"
)]
mod signals {
    use super::{AtomicI32, Ordering, STOP_SIGNAL};

    extern "C" fn handle_signal(sig: libc::c_int) {
        let _ = STOP_SIGNAL.compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst);
    }

    pub(super) fn install() {
        STOP_SIGNAL.store(0, Ordering::SeqCst);
        // SAFETY: `handle_signal` performs only an atomic store on a static
        // `AtomicI32`, which is strictly async-signal-safe.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handle_signal as *const () as usize;
            libc::sigemptyset(&raw mut action.sa_mask);
            action.sa_flags = 0;
            libc::sigaction(libc::SIGTERM, &raw const action, std::ptr::null_mut());
            libc::sigaction(libc::SIGINT, &raw const action, std::ptr::null_mut());
        }
    }

    pub(super) fn read_stop(slot: &AtomicI32) -> Option<i32> {
        let sig = slot.load(Ordering::SeqCst);
        (sig != 0).then_some(sig)
    }

    pub(super) fn signal_group(pgid: i32, sig: i32) -> bool {
        if pgid <= 0 {
            return false;
        }
        // SAFETY: `pgid > 0` targets a child process group created by this
        // process via `child_cargo::set_own_process_group`.
        unsafe { libc::kill(-pgid, sig) == 0 }
    }
}

#[cfg(not(unix))]
mod signals {
    use super::{AtomicI32, Ordering, STOP_SIGNAL};
    pub(super) fn install() {
        STOP_SIGNAL.store(0, Ordering::SeqCst);
    }
    pub(super) fn read_stop(slot: &AtomicI32) -> Option<i32> {
        let sig = slot.load(Ordering::SeqCst);
        (sig != 0).then_some(sig)
    }
    pub(super) fn signal_group(_pgid: i32, _sig: i32) -> bool {
        false
    }
}

#[derive(Clone, Debug)]
struct ActiveNode {
    phase: String,
    pgid: i32,
    unit_name: Option<String>,
    is_fuzz: bool,
    grace: Duration,
}

struct ActiveNodeRegistry {
    nodes: Mutex<BTreeMap<String, ActiveNode>>,
    terminating: AtomicBool,
    terminated: AtomicBool,
    fuzz_user: String,
    grace_override: Option<Duration>,
}

impl ActiveNodeRegistry {
    fn new(grace_override: Option<Duration>) -> Self {
        let fuzz_user = match std::env::var("GOODFETCH_FUZZ_USER") {
            Ok(val) => val,
            Err(_) => "goodfetch-fuzz".to_owned(),
        };
        Self {
            nodes: Mutex::new(BTreeMap::new()),
            terminating: AtomicBool::new(false),
            terminated: AtomicBool::new(false),
            fuzz_user,
            grace_override,
        }
    }

    fn grace_for(&self, spec: &T3NodeSpec) -> Duration {
        if let Some(override_grace) = self.grace_override {
            return override_grace;
        }
        if is_fuzz_phase(&spec.name) {
            Duration::from_secs(spec.kill_after_s)
        } else {
            Duration::from_millis(DEFAULT_SHUTDOWN_GRACE_MS)
        }
    }

    fn register(&self, phase: &str, pgid: i32, unit_name: Option<String>, grace: Duration) {
        let is_fuzz = is_fuzz_phase(phase);
        let entry = ActiveNode {
            phase: phase.to_owned(),
            pgid,
            unit_name,
            is_fuzz,
            grace,
        };
        let (terminating, terminated) = {
            let mut map = self
                .nodes
                .lock()
                .expect("invariant: active nodes lock not poisoned");
            map.insert(phase.to_owned(), entry.clone());
            (
                self.terminating.load(Ordering::SeqCst),
                self.terminated.load(Ordering::SeqCst),
            )
        };
        if terminated {
            self.signal_entry(&entry, false);
        } else if terminating {
            self.signal_entry(&entry, true);
        }
    }

    fn unregister(&self, phase: &str) {
        self.nodes
            .lock()
            .expect("invariant: active nodes lock not poisoned")
            .remove(phase);
    }

    fn terminate_all(&self) {
        {
            let _guard = self
                .nodes
                .lock()
                .expect("invariant: active nodes lock not poisoned");
            self.terminating.store(true, Ordering::SeqCst);
        }
        let mut tracked: BTreeMap<String, (ActiveNode, Instant)> = BTreeMap::new();
        let mut handled: BTreeMap<String, i32> = BTreeMap::new();
        loop {
            let pending_new = self.collect_untracked_nodes(&tracked, &handled);
            for entry in pending_new {
                self.signal_entry(&entry, true);
                let deadline = Instant::now() + entry.grace;
                tracked.insert(entry.phase.clone(), (entry, deadline));
            }
            if tracked.is_empty() {
                let guard = self
                    .nodes
                    .lock()
                    .expect("invariant: active nodes lock not poisoned");
                let has_more = guard
                    .values()
                    .any(|node| handled.get(&node.phase) != Some(&node.pgid));
                if !has_more {
                    self.terminated.store(true, Ordering::SeqCst);
                    break;
                }
                drop(guard);
                continue;
            }
            let now = Instant::now();
            let mut finished = Vec::new();
            for (phase, (entry, deadline)) in &tracked {
                let pgid_alive = signals::signal_group(entry.pgid, 0);
                if !pgid_alive {
                    if entry.unit_name.as_deref().is_some_and(is_scope_active) {
                        self.signal_entry(entry, false);
                    }
                    finished.push((phase.clone(), entry.pgid));
                } else if now >= *deadline {
                    self.signal_entry(entry, false);
                    finished.push((phase.clone(), entry.pgid));
                }
            }
            for (phase, pgid) in finished {
                tracked.remove(&phase);
                handled.insert(phase, pgid);
            }
            if !tracked.is_empty() {
                let only_fuzz = tracked.values().all(|(entry, _)| entry.is_fuzz);
                std::thread::sleep(Duration::from_millis(if only_fuzz { 100 } else { 50 }));
            }
        }
    }

    fn collect_untracked_nodes(
        &self,
        tracked: &BTreeMap<String, (ActiveNode, Instant)>,
        handled: &BTreeMap<String, i32>,
    ) -> Vec<ActiveNode> {
        self.nodes
            .lock()
            .expect("invariant: active nodes lock not poisoned")
            .values()
            .filter(|node| {
                !tracked.contains_key(&node.phase) && handled.get(&node.phase) != Some(&node.pgid)
            })
            .cloned()
            .collect()
    }

    fn is_terminating(&self) -> bool {
        self.terminating.load(Ordering::SeqCst)
    }

    fn signal_entry(&self, entry: &ActiveNode, term: bool) {
        #[cfg(unix)]
        let sig = if term { libc::SIGTERM } else { libc::SIGKILL };
        #[cfg(not(unix))]
        let sig = if term { 15 } else { 9 };
        let _ = signals::signal_group(entry.pgid, sig);
        if !term {
            if let Some(ref unit) = entry.unit_name {
                kill_scope_unit(unit);
            }
            if entry.is_fuzz && !self.fuzz_user.is_empty() {
                if entry.pgid > 0 {
                    kill_fuzz_process_group(&self.fuzz_user, entry.pgid);
                }
                if let Some(ref unit) = entry.unit_name
                    && is_scope_active(unit)
                {
                    let remaining = scope_lingering_pids(unit);
                    if !remaining.is_empty() {
                        kill_fuzz_pids(&self.fuzz_user, &remaining);
                    }
                }
            }
        }
    }
}

fn is_fuzz_phase(phase: &str) -> bool {
    matches!(phase, "fuzz-build" | "fuzz-run" | "fuzz-32")
}

fn kill_fuzz_process_group(fuzz_user: &str, pgid: i32) {
    if fuzz_user.is_empty() || pgid <= 0 {
        return;
    }
    let target = format!("-{pgid}");
    let _ = Command::new("sudo")
        .args(["-n", "-u", fuzz_user, "kill", "-KILL", "--", &target])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn kill_fuzz_pids(fuzz_user: &str, pids: &[u32]) {
    if fuzz_user.is_empty() || pids.is_empty() {
        return;
    }
    let mut cmd = Command::new("sudo");
    cmd.args(["-n", "-u", fuzz_user, "kill", "-KILL", "--"]);
    for pid in pids {
        cmd.arg(pid.to_string());
    }
    let _ = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn kill_scope_unit(unit: &str) {
    let _ = Command::new("systemctl")
        .args(["--user", "kill", "-s", "KILL", "--kill-who=all", unit])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn is_scope_active(unit: &str) -> bool {
    Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", unit])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Extracts the leaf `--user` systemd `.scope` unit name from a Linux
/// `/proc/self/cgroup` snapshot (`0::.../user@<uid>.service/.../<name>.scope`).
///
/// Rejects system-manager scopes such as `session-*.scope` (no `/user@`
/// ancestor) and non-scope units so `BindsTo=` is never attached to a unit
/// unknown to `systemd --user`.
#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_user_scope_unit_from_proc_cgroup(text: &str) -> Option<String> {
    let path = text
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(str::trim)?;
    if !path.contains("/user@") {
        return None;
    }
    let leaf = path.rsplit('/').find(|seg| !seg.is_empty())?;
    if !Path::new(leaf)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("scope"))
        || leaf.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some(leaf.to_owned())
}

fn detect_parent_user_scope_unit() -> Option<String> {
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
    #[cfg(target_os = "linux")]
    {
        let proc_cg = std::env::var_os("GATE_PROC_CGROUP")
            .map_or_else(|| PathBuf::from("/proc/self/cgroup"), PathBuf::from);
        let text = std::fs::read_to_string(&proc_cg).ok()?;
        let unit = parse_user_scope_unit_from_proc_cgroup(&text)?;
        is_scope_active(&unit).then_some(unit)
    }
}

fn scope_lingering_pids(unit: &str) -> Vec<u32> {
    let Ok(out) = Command::new("systemctl")
        .args(["--user", "show", "--property=ControlGroup", "--value", unit])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let rel = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if rel.is_empty() {
        return Vec::new();
    }
    let cg_root = std::env::var_os("GATE_CGROUP_ROOT")
        .map_or_else(|| PathBuf::from("/sys/fs/cgroup"), PathBuf::from);
    let cg_procs = cg_root
        .join(rel.trim_start_matches('/'))
        .join("cgroup.procs");
    std::fs::read_to_string(&cg_procs)
        .ok()
        .map(|text| {
            text.lines()
                .filter_map(|line| line.trim().parse::<u32>().ok())
                .collect()
        })
        .unwrap_or_default()
}

fn reap_lingering_scope_after_exit(phase: &str, unit: &str, fuzz_user: &str) {
    if !is_scope_active(unit) {
        return;
    }
    let pids = scope_lingering_pids(unit);
    if !pids.is_empty() {
        let pid_summary = pids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        output::error(&format!(
            "warning: T3 scope {unit} for phase {phase} still active after exit (lingering PIDs: {pid_summary}); killing scope"
        ));
    }
    kill_scope_unit(unit);
    if is_fuzz_phase(phase) && !fuzz_user.is_empty() && is_scope_active(unit) {
        let remaining = scope_lingering_pids(unit);
        if !remaining.is_empty() {
            kill_fuzz_pids(fuzz_user, &remaining);
        }
    }
}

type CachedHostMetrics = (Instant, Option<u64>, Option<u64>, Option<u64>);

struct HostResourceProbe {
    started: Instant,
    target_root: PathBuf,
    mem_available_gib_override: Option<u64>,
    lane_psi_cache: Mutex<BTreeMap<Lane, (Instant, u32)>>,
    cached_host_sample: Mutex<Option<CachedHostMetrics>>,
}

impl HostResourceProbe {
    fn new(
        started: Instant,
        target_root: PathBuf,
        mem_available_gib_override: Option<u64>,
    ) -> Self {
        Self {
            started,
            target_root,
            mem_available_gib_override,
            lane_psi_cache: Mutex::new(BTreeMap::new()),
            cached_host_sample: Mutex::new(None),
        }
    }

    fn read_lane_psi(&self, lane: Lane) -> Option<u32> {
        // Only consult this lane's own recently observed scope cgroup PSI —
        // NEVER fall back to system-wide `/proc/pressure/memory`.
        let guard = self
            .lane_psi_cache
            .lock()
            .expect("invariant: lane_psi_cache lock not poisoned");
        guard
            .get(&lane)
            .filter(|(at, _)| at.elapsed() <= LANE_PSI_FRESHNESS)
            .map(|(_, val)| *val)
    }

    fn read_host_metrics(&self) -> (Option<u64>, Option<u64>, Option<u64>) {
        let mut guard = self
            .cached_host_sample
            .lock()
            .expect("invariant: cached_host_sample lock not poisoned");
        if let Some((at, mem, root_gb, target_gb)) = *guard
            && at.elapsed() < HOST_PROBE_TTL
        {
            return (mem, root_gb, target_gb);
        }
        let mem_available_gib = self.mem_available_gib_override.or_else(|| {
            std::fs::read_to_string("/proc/meminfo")
                .ok()
                .and_then(|text| parse_mem_available_gib(&text))
        });
        let free_root_disk_gb = free_disk_gib(Path::new("/"));
        let free_target_disk_gb = free_disk_gib(&existing_ancestor(&self.target_root));
        *guard = Some((
            Instant::now(),
            mem_available_gib,
            free_root_disk_gb,
            free_target_disk_gb,
        ));
        (mem_available_gib, free_root_disk_gb, free_target_disk_gb)
    }
}

impl ResourceProbe for HostResourceProbe {
    fn sample(&self, lane: Lane) -> ResourceSample {
        let (mem_available_gib, free_root_disk_gb, free_target_disk_gb) = self.read_host_metrics();
        let lane_psi_some_avg10_hundredths = self.read_lane_psi(lane);
        ResourceSample {
            mem_available_gib,
            lane_psi_some_avg10_hundredths,
            free_root_disk_gb,
            free_target_disk_gb,
        }
    }

    fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    fn observe_lane_psi(&self, lane: Lane, psi_hundredths: Option<u32>) {
        if let Some(val) = psi_hundredths {
            self.lane_psi_cache
                .lock()
                .expect("invariant: lane_psi_cache lock not poisoned")
                .insert(lane, (Instant::now(), val));
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
enum DeferredRecord {
    PhaseRecord {
        phase: String,
        exit_status: i32,
        #[serde(default)]
        interrupted: bool,
        #[serde(default)]
        junit_dir: Option<PathBuf>,
        #[serde(default)]
        crates: Option<String>,
        #[serde(default)]
        targets: Option<String>,
        #[serde(default)]
        stress_base: Option<String>,
    },
    PhaseCheckpoint {
        phase: String,
        #[serde(default)]
        junit_dir: Option<PathBuf>,
        #[serde(default)]
        extra_env: Option<String>,
    },
}

impl DeferredRecord {
    fn phase(&self) -> &str {
        match self {
            Self::PhaseRecord { phase, .. } | Self::PhaseCheckpoint { phase, .. } => phase,
        }
    }
}

/// Returns whether a deferred record's `phase` belongs to the T3 scheduler
/// phase currently being flushed (`E4` defense-in-depth against foreign-phase
/// records written by nested `ci/t3-run.sh` invocations).
///
/// Exact phase matches are always accepted, plus the three multi-record
/// sub-phase mappings emitted by `ci/t3-run.sh`:
/// - `visual-docs` -> `visual`, `lint-docs` (`run_visual_docs`)
/// - `fuzz-run` -> `fuzz-32` (`checkpoint_name_for_phase`)
fn deferred_record_belongs_to_phase(executed_phase: &str, record_phase: &str) -> bool {
    if record_phase == executed_phase {
        return true;
    }
    matches!(
        (executed_phase, record_phase),
        ("visual-docs", "visual" | "lint-docs") | ("fuzz-run", "fuzz-32")
    )
}

#[derive(Clone, Debug, Default)]
struct PhaseMetaFile {
    reused: bool,
    skipped: bool,
    cgroup_json: String,
    memory_stat_json: String,
    lane_psi_avg10: Option<u32>,
}

struct TimingRecord<'a> {
    phase: &'a str,
    start_utc: &'a str,
    end_utc: &'a str,
    duration_s: u64,
    exit_code: i32,
    log_file: Option<&'a Path>,
    meta: &'a PhaseMetaFile,
}

#[derive(Clone, Debug)]
struct TimingSummaryRow {
    phase: String,
    duration_s: u64,
    exit_code: i32,
    reused: bool,
    skipped: bool,
}

struct PhaseTimingState {
    start_utc: String,
    end_utc: String,
    elapsed_secs: u64,
    exit_code: i32,
    log_file: PathBuf,
    defer_record_file: PathBuf,
    meta_file: PathBuf,
    meta: PhaseMetaFile,
}

struct SystemdPhaseRunner {
    root: PathBuf,
    target_dir: PathBuf,
    target_root: PathBuf,
    records: PathBuf,
    commit: String,
    mode: T3Mode,
    fuzz_mode: FuzzScope,
    perf_mode: PerfScope,
    effective_schedule: ScheduleMode,
    slice: String,
    parent_scope_unit: Option<String>,
    no_resume: bool,
    last_green: Option<String>,
    gate_vars: String,
    gate_key: Option<String>,
    phase_runner: PathBuf,
    xtask_bin: PathBuf,
    logs_dir: PathBuf,
    junit_dir: PathBuf,
    meta_dir: PathBuf,
    timings_file: PathBuf,
    active: ActiveNodeRegistry,
    phase_states: Mutex<BTreeMap<String, PhaseTimingState>>,
    summary_rows: Mutex<Vec<TimingSummaryRow>>,
}

/// Returns `true` when `perf` is running unexpanded on Lane M beside other
/// Lane T phases that can claim narrowed CPUs at phase boundaries.
///
/// Both solo expanded (`expanded=true, folded=false`) and folded `perf`
/// alongside `constrained-shuffled` (`expanded=true, folded=true`, `8..C-1`)
/// have zero DAG nodes able to claim `8..C-3`, so narrowing to 2 cores only
/// throttles `size-limit` and any in-target new-bench `admit()`.
pub(super) fn should_narrow_perf_scope(grant: &ResolvedNodeGrant) -> bool {
    !grant.expanded && grant.cores > PERF_TAIL_CORES
}

impl SystemdPhaseRunner {
    fn uses_systemd_scope(&self) -> bool {
        self.effective_schedule != ScheduleMode::Serial
    }

    fn build_command(
        &self,
        request: &StepExecutionRequest,
        spec: &T3NodeSpec,
        grant: &ResolvedNodeGrant,
        defer_file: &Path,
        meta_file: &Path,
    ) -> (Command, Option<String>) {
        let mut runner_args = vec![
            "--run-phase".to_owned(),
            spec.name.clone(),
            "--mode".to_owned(),
            self.mode.as_str().to_owned(),
            "--fuzz".to_owned(),
            self.fuzz_mode.as_str().to_owned(),
            "--perf".to_owned(),
            self.perf_mode.as_str().to_owned(),
            "--records".to_owned(),
            self.records.display().to_string(),
            "--target-dir".to_owned(),
            self.target_dir.display().to_string(),
        ];
        if self.no_resume {
            runner_args.push("--no-resume".to_owned());
        }
        let (mut cmd, unit_name) = if self.uses_systemd_scope() {
            let seq = UNIT_SEQ.fetch_add(1, Ordering::Relaxed);
            let unit = format!(
                "goodfetch-t3-{}-{seq}-{}.scope",
                std::process::id(),
                spec.name
            );
            let mut c = Command::new("systemd-run");
            c.args([
                "--user",
                "--scope",
                "--quiet",
                "--same-dir",
                &format!("--slice={}", self.slice),
                &format!("--unit={unit}"),
                "-p",
                "CollectMode=inactive-or-failed",
                "-p",
                &format!("AllowedCPUs={}", grant.cpus.format_spec()),
                "-p",
                "MemoryAccounting=yes",
                "-p",
                &format!("MemoryHigh={}", grant.memory_high.systemd_value()),
            ]);
            if let Some(ref parent) = self.parent_scope_unit {
                c.args([
                    "-p",
                    &format!("BindsTo={parent}"),
                    "-p",
                    &format!("After={parent}"),
                ]);
            }
            c.arg("--");
            c.arg(&self.phase_runner);
            c.args(&runner_args);
            (c, Some(unit))
        } else {
            let mut c = Command::new(&self.phase_runner);
            c.args(&runner_args);
            (c, None)
        };
        cmd.current_dir(&self.root);
        cmd.stdin(Stdio::null());
        child_cargo::set_own_process_group(&mut cmd);
        cmd.env("GOODFETCH_XTASK_BIN", &self.xtask_bin);
        cmd.env(QUIET_SHARE_LOCK_HELD_ENV, "1");
        cmd.env("GOODFETCH_GATE_IN_CGROUP", "1");
        cmd.env("GOODFETCH_GATE_RUNTIME_T3_DEFER_RECORD_FILE", defer_file);
        cmd.env("GOODFETCH_GATE_RUNTIME_T3_PHASE_META_FILE", meta_file);
        cmd.env("GOODFETCH_GATE_RUNTIME_T3_COMMIT", &self.commit);
        cmd.env("GOODFETCH_GATE_RUNTIME_T3_JUNIT_DIR", &self.junit_dir);
        cmd.env("GOODFETCH_GATE_RUNTIME_T3_META_DIR", &self.meta_dir);
        cmd.env("GOODFETCH_GATE_RUNTIME_T3_LOGS_DIR", &self.logs_dir);
        if let Some(ref unit) = unit_name {
            cmd.env("GOODFETCH_GATE_RUNTIME_T3_SCOPE_UNIT", unit);
        }
        if let Some(ref lg) = self.last_green {
            cmd.env("GOODFETCH_GATE_RUNTIME_T3_LAST_GREEN", lg);
        }
        for (k, v) in &request.node.env_overrides {
            cmd.env(k, v);
        }
        (cmd, unit_name)
    }

    fn narrow_perf_scope(unit: Option<&str>, grant: &ResolvedNodeGrant) -> Option<CpuSet> {
        let unit = unit?;
        if !should_narrow_perf_scope(grant) {
            return None;
        }
        let top = grant.cpus.top_n(PERF_TAIL_CORES)?;
        let ok = Command::new("systemctl")
            .args([
                "--user",
                "set-property",
                unit,
                &format!("AllowedCPUs={}", top.format_spec()),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        ok.then_some(top)
    }

    fn flush_deferred_records(&self, defer_file: &Path, phase: &str) {
        let Ok(raw) = std::fs::read_to_string(defer_file) else {
            return;
        };
        let mut all_ok = true;
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<DeferredRecord>(trimmed) {
                Ok(entry) => {
                    if !deferred_record_belongs_to_phase(phase, entry.phase()) {
                        all_ok = false;
                        output::error(&format!(
                            "warning: ignoring foreign-phase deferred record '{}' while flushing T3 phase {phase}",
                            entry.phase()
                        ));
                        continue;
                    }
                    if !self.apply_deferred_record(phase, &entry) {
                        all_ok = false;
                    }
                }
                Err(err) => {
                    all_ok = false;
                    output::error(&format!(
                        "warning: ignoring malformed deferred record line for {phase}: {err}"
                    ));
                }
            }
        }
        if all_ok {
            let _ = std::fs::remove_file(defer_file);
        } else {
            output::error(&format!(
                "warning: retaining deferred record file {} for {phase} after record failure",
                defer_file.display()
            ));
        }
    }

    fn apply_deferred_record(&self, phase: &str, entry: &DeferredRecord) -> bool {
        let mut cmd = self.build_deferred_record_command(entry);
        match cmd.output() {
            Ok(out) if out.status.success() => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let recorded = kv_output_value(&stdout, "recorded");
                let reason = kv_output_value(&stdout, "reason");
                match recorded {
                    Some("true") => true,
                    Some(other) => {
                        if !self.no_resume {
                            let detail = reason.unwrap_or("unknown reason");
                            output::error(&format!(
                                "warning: serialized record skipped for T3 phase {phase} (recorded={other}): {detail}"
                            ));
                            return false;
                        }
                        true
                    }
                    None => {
                        if !self.no_resume {
                            output::error(&format!(
                                "warning: serialized record for T3 phase {phase} returned unexpected output: {}",
                                stdout.trim()
                            ));
                        }
                        false
                    }
                }
            }
            Ok(out) => {
                let code = out.status.code().unwrap_or(1);
                let stderr = String::from_utf8_lossy(&out.stderr);
                output::error(&format!(
                    "warning: serialized record for T3 phase {phase} failed (exit {code}): {}",
                    stderr.trim()
                ));
                false
            }
            Err(err) => {
                output::error(&format!(
                    "warning: failed spawning xtask for serialized record of {phase}: {err}"
                ));
                false
            }
        }
    }

    fn flush_unrecorded_phases(&self) {
        let leftover: BTreeMap<String, PhaseTimingState> = {
            let mut guard = self
                .phase_states
                .lock()
                .expect("invariant: phase_states lock not poisoned");
            std::mem::take(&mut *guard)
        };
        for (phase, state) in leftover {
            self.flush_deferred_records(&state.defer_record_file, &phase);
            let _ = std::fs::remove_file(&state.meta_file);
            self.append_timing_line(&TimingRecord {
                phase: &phase,
                start_utc: &state.start_utc,
                end_utc: &state.end_utc,
                duration_s: state.elapsed_secs,
                exit_code: state.exit_code,
                log_file: Some(&state.log_file),
                meta: &state.meta,
            });
        }
    }

    fn build_deferred_record_command(&self, entry: &DeferredRecord) -> Command {
        let mut cmd = Command::new(&self.xtask_bin);
        cmd.current_dir(&self.root);
        match entry {
            DeferredRecord::PhaseRecord {
                phase: rec_phase,
                exit_status,
                interrupted,
                junit_dir,
                crates,
                targets,
                stress_base,
            } => {
                cmd.args([
                    "gate",
                    "t3",
                    "phase-record",
                    "--records",
                    &self.records.display().to_string(),
                    "--head",
                    &self.commit,
                    "--phase",
                    rec_phase,
                    "--exit-status",
                    &exit_status.to_string(),
                    "--environment",
                    &self.gate_vars,
                    "--target-dir",
                    &self.target_dir.display().to_string(),
                ]);
                if *interrupted {
                    cmd.arg("--interrupted");
                }
                if let Some(dir) = junit_dir
                    && dir.is_dir()
                {
                    cmd.arg("--junit-dir").arg(dir);
                }
                if let Some(c) = crates
                    && !c.is_empty()
                {
                    cmd.args(["--crates", c]);
                }
                if let Some(t) = targets
                    && !t.is_empty()
                {
                    cmd.args(["--targets", t]);
                }
                if let Some(base) = stress_base
                    && !base.is_empty()
                {
                    cmd.args(["--stress-base", base]);
                }
            }
            DeferredRecord::PhaseCheckpoint {
                phase: ck_phase,
                junit_dir,
                extra_env,
            } => {
                let ck_env = merge_checkpoint_env(&self.gate_vars, extra_env.as_deref());
                cmd.args([
                    "gate",
                    "phase-checkpoint",
                    "record",
                    "--records",
                    &self.records.display().to_string(),
                    "--head",
                    &self.commit,
                    "--mode",
                    self.mode.as_str(),
                    "--phase",
                    ck_phase,
                    "--environment",
                    &ck_env,
                ]);
                if let Some(dir) = junit_dir
                    && dir.is_dir()
                {
                    cmd.arg("--junit-dir").arg(dir);
                }
            }
        }
        if self.no_resume {
            cmd.arg("--no-resume");
        }
        if let Some(ref key) = self.gate_key {
            cmd.args(["--key", key]);
        }
        cmd
    }
}

/// Merges `extra_env` over `gate_vars`, stripping any key in `gate_vars` that
/// `extra_env` overrides so explicit default values (such as `PROPTEST_CASES=256`
/// vs unset) produce byte-identical checkpoint environment strings matching
/// `ci/t3-run.sh#checkpoint_env` (`X-03`).
fn merge_checkpoint_env(gate_vars: &str, extra_env: Option<&str>) -> String {
    let Some(extra) = extra_env.filter(|e| !e.is_empty()) else {
        return gate_vars.to_owned();
    };
    if gate_vars.is_empty() {
        return format!("{extra}\n");
    }
    let extra_keys: std::collections::BTreeSet<&str> = extra
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| line.split_once('=').map_or(line, |(k, _)| k))
        .collect();
    let filtered: Vec<&str> = gate_vars
        .lines()
        .filter(|line| {
            !line.is_empty() && {
                let key = line.split_once('=').map_or(*line, |(k, _)| k);
                !extra_keys.contains(key)
            }
        })
        .collect();
    if filtered.is_empty() {
        format!("{extra}\n")
    } else {
        format!("{}\n{extra}\n", filtered.join("\n"))
    }
}

impl SystemdPhaseRunner {
    fn append_timing_line(&self, rec: &TimingRecord<'_>) {
        let cgroup = serde_json::from_str::<serde_json::Value>(&rec.meta.cgroup_json)
            .unwrap_or(serde_json::Value::Null);
        let memory_stat = serde_json::from_str::<serde_json::Value>(&rec.meta.memory_stat_json)
            .unwrap_or(serde_json::Value::Null);
        let payload = serde_json::json!({
            "phase": rec.phase,
            "commit": self.commit,
            "start_utc": rec.start_utc,
            "end_utc": rec.end_utc,
            "duration_s": rec.duration_s,
            "exit_code": rec.exit_code,
            "reused": rec.meta.reused,
            "skipped": rec.meta.skipped,
            "log_file": rec.log_file.map(|path| path.display().to_string()),
            "cgroup": cgroup,
            "memory_stat": memory_stat,
        });
        let line = format!("{payload}\n");
        if let Some(parent) = self.timings_file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = output::append(&self.timings_file, &line);
        self.summary_rows
            .lock()
            .expect("invariant: summary_rows lock not poisoned")
            .push(TimingSummaryRow {
                phase: rec.phase.to_owned(),
                duration_s: rec.duration_s,
                exit_code: rec.exit_code,
                reused: rec.meta.reused,
                skipped: rec.meta.skipped,
            });
    }

    fn print_summary_table(&self, verdict: i32) {
        let rows = self
            .summary_rows
            .lock()
            .expect("invariant: summary_rows lock not poisoned");
        if rows.is_empty() {
            return;
        }
        let mut total_s: u64 = 0;
        output::line("");
        output::line(&format!(
            "=== T3 Phase Summary ({} @ {}) ===",
            self.mode.as_str(),
            ensure_valid_commit_label(&self.commit)
        ));
        output::line(&format!(
            "{:<22} {:>10} {:>8} {:>8}",
            "Phase", "Duration", "Exit", "Reused"
        ));
        output::line(&format!(
            "{:<22} {:>10} {:>8} {:>8}",
            "----------------------", "----------", "--------", "--------"
        ));
        for row in rows.iter() {
            total_s = total_s.saturating_add(row.duration_s);
            let status_label = if row.skipped {
                "skipped".to_owned()
            } else {
                row.exit_code.to_string()
            };
            let reused_label = if row.reused && !row.skipped {
                "yes"
            } else {
                "no"
            };
            output::line(&format!(
                "{:<22} {:>9}s {:>8} {:>8}",
                row.phase, row.duration_s, status_label, reused_label
            ));
        }
        output::line(&format!(
            "{:<22} {:>10} {:>8} {:>8}",
            "----------------------", "----------", "--------", "--------"
        ));
        output::line(&format!(
            "{:<22} {:>9}s {:>8} {:>8}",
            "TOTAL", total_s, verdict, "-"
        ));
        output::line(&format!("Timings JSONL: {}", self.timings_file.display()));
    }
    fn recorded_phase_exits(&self) -> BTreeMap<String, i32> {
        let rows = self
            .summary_rows
            .lock()
            .expect("invariant: summary_rows lock not poisoned");
        let mut exits = BTreeMap::new();
        for row in rows.iter() {
            if !row.skipped && row.phase != "junit-scan" {
                exits.insert(row.phase.clone(), row.exit_code);
            }
        }
        exits
    }

    fn snapshot_and_record_phase_env(
        &self,
        request: &StepExecutionRequest,
        spec: &T3NodeSpec,
        grant: &ResolvedNodeGrant,
    ) -> Result<()> {
        snapshot_phase_junit_files(&spec.name, &self.root, &self.target_root, &self.junit_dir)?;
        let order_seed = request
            .node
            .env_overrides
            .iter()
            .find_map(|(k, v)| (k == "GOODFETCH_ORDER_SEED").then_some(v.as_str()))
            .and_then(|raw| raw.parse::<u64>().ok())
            .or_else(|| {
                std::env::var("GOODFETCH_ORDER_SEED")
                    .ok()
                    .and_then(|raw| raw.parse::<u64>().ok())
            });
        let detect_async_leaks = request
            .node
            .env_overrides
            .iter()
            .find_map(|(k, v)| (k == "GOODFETCH_DETECT_ASYNC_LEAKS").then_some(v.as_str()))
            .and_then(parse_bool_flag)
            .or_else(|| {
                std::env::var("GOODFETCH_DETECT_ASYNC_LEAKS")
                    .ok()
                    .and_then(|raw| parse_bool_flag(&raw))
            });
        write_phase_env_json(
            &self.junit_dir.join(&spec.name),
            &grant.cpus.format_spec(),
            &grant.memory_high.systemd_value(),
            self.uses_systemd_scope(),
            order_seed,
            detect_async_leaks,
        );
        Ok(())
    }

    fn log_phase_start(
        spec: &T3NodeSpec,
        grant: &ResolvedNodeGrant,
        start_utc: &str,
        log_file: &Path,
    ) {
        let fuzz_note = grant
            .fuzz_target_seconds
            .map_or_else(String::new, |s| format!(", fuzz_target_s={s}"));
        let mode_note = if grant.folded {
            ", folded"
        } else if grant.expanded {
            ", expanded"
        } else {
            ""
        };
        output::line(&format!(
            "=== T3 phase {} (lane={}, cpus={}, cores={}, timeout={}s{fuzz_note}{mode_note}): started at {start_utc} (log: {}) ===",
            spec.name,
            spec.lane.as_str(),
            grant.cpus,
            grant.cores,
            grant.timeout_s,
            log_file.display()
        ));
    }

    fn finalize_phase_artifacts(
        &self,
        request: &StepExecutionRequest,
        spec: &T3NodeSpec,
        grant: &ResolvedNodeGrant,
        meta_file: &Path,
        raw_exit_status: &mut i32,
    ) -> PhaseMetaFile {
        if spec.name == "heavy-stress" {
            let _ = std::fs::remove_dir_all(self.target_root.join("stress-base"));
        }
        if spec.name != "junit-scan"
            && let Err(err) = self.snapshot_and_record_phase_env(request, spec, grant)
        {
            output::error(&format!(
                "error: failed to snapshot JUnit files for T3 phase {}: {err:#}",
                spec.name
            ));
            if *raw_exit_status == 0 {
                *raw_exit_status = 1;
            }
        }
        let meta = read_phase_meta_file(meta_file);
        let _ = std::fs::remove_file(meta_file);
        if spec.name != "junit-scan"
            && !meta.skipped
            && let Err(err) = crate::junit::manifest::write_phase_exit(
                &self.junit_dir.join(&spec.name),
                &spec.name,
                *raw_exit_status,
            )
        {
            output::error(&format!(
                "error: failed to write phase exit receipt for T3 phase {}: {err:#}",
                spec.name
            ));
            if *raw_exit_status == 0 {
                *raw_exit_status = 1;
            }
        }
        meta
    }

    fn spawn_phase_process(
        &self,
        cmd: &mut Command,
        spec: &T3NodeSpec,
        grant: &ResolvedNodeGrant,
        unit_name: Option<&str>,
        log_file: &Path,
        on_perf_tail: &(dyn Fn(Option<CpuSet>) + Send + Sync),
    ) -> Result<i32, FatalGateError> {
        let grace = self.active.grace_for(spec);
        if spec.name == "perf" && should_narrow_perf_scope(grant) {
            spawn_and_tee_perf(
                cmd,
                log_file,
                &spec.name,
                unit_name,
                grace,
                &self.active,
                || {
                    let narrowed = Self::narrow_perf_scope(unit_name, grant);
                    on_perf_tail(narrowed);
                },
            )
        } else {
            spawn_logged(cmd, log_file, &spec.name, unit_name, grace, &self.active)
        }
    }
}

impl PhaseRunner for SystemdPhaseRunner {
    fn run_phase(
        &self,
        request: &StepExecutionRequest,
        spec: &T3NodeSpec,
        grant: &ResolvedNodeGrant,
        on_perf_tail: &(dyn Fn(Option<CpuSet>) + Send + Sync),
    ) -> Result<PhaseExecOutput, FatalGateError> {
        let start_utc = utc_now_iso();
        let started = Instant::now();
        let log_file = self.logs_dir.join(format!("{}.log", spec.name));
        let defer_file = self.meta_dir.join(format!("defer-{}.jsonl", spec.name));
        let meta_file = self.meta_dir.join(format!("meta-{}.kv", spec.name));
        let _ = std::fs::remove_file(&defer_file);
        let _ = std::fs::remove_file(&meta_file);

        Self::log_phase_start(spec, grant, &start_utc, &log_file);

        let (mut cmd, unit_name) =
            self.build_command(request, spec, grant, &defer_file, &meta_file);
        let mut raw_exit_status = self.spawn_phase_process(
            &mut cmd,
            spec,
            grant,
            unit_name.as_deref(),
            &log_file,
            on_perf_tail,
        )?;

        let interrupted = self.active.is_terminating() || self.stop_signal().is_some();
        let meta =
            self.finalize_phase_artifacts(request, spec, grant, &meta_file, &mut raw_exit_status);
        let elapsed_secs = started.elapsed().as_secs();
        let end_utc = utc_now_iso();
        let lane_psi = meta.lane_psi_avg10;

        output::line(&format!(
            "=== T3 phase {}: ended after {elapsed_secs}s with exit status {raw_exit_status} ===",
            spec.name
        ));
        if raw_exit_status != 0
            && !interrupted
            && let Ok(text) = std::fs::read_to_string(&log_file)
            && !text.is_empty()
        {
            output::error(text.trim_end_matches('\n'));
        }

        self.phase_states
            .lock()
            .expect("invariant: phase_states lock not poisoned")
            .insert(
                spec.name.clone(),
                PhaseTimingState {
                    start_utc,
                    end_utc,
                    elapsed_secs,
                    exit_code: raw_exit_status,
                    log_file: log_file.clone(),
                    defer_record_file: defer_file,
                    meta_file,
                    meta,
                },
            );

        let record_status = if raw_exit_status == 0 {
            RecordStatus::Pass
        } else {
            RecordStatus::Fail
        };
        Ok(PhaseExecOutput {
            result: RawExecutionResult {
                raw_exit_status,
                effective_status: raw_exit_status,
                record_status,
                elapsed_secs,
                failure_class: if raw_exit_status == 0 {
                    FailureClass::None
                } else {
                    FailureClass::StepFailed
                },
                log_path: Some(log_file),
                junit_path: Some(self.junit_dir.join(&spec.name)),
                halt_kind: HaltKind::None,
                breaker_reason: None,
                record_evidence: Vec::new(),
                ran_test_step: true,
                interrupted,
            },
            lane_psi_some_avg10_hundredths: lane_psi,
        })
    }

    fn record_phase(
        &self,
        _node: &DagNode,
        spec: &T3NodeSpec,
        _grant: &ResolvedNodeGrant,
        result: &RawExecutionResult,
    ) -> Result<(), FatalGateError> {
        let state = self
            .phase_states
            .lock()
            .expect("invariant: phase_states lock not poisoned")
            .remove(&spec.name);
        let Some(state) = state else {
            return Ok(());
        };
        self.flush_deferred_records(&state.defer_record_file, &spec.name);
        let _ = std::fs::remove_file(&state.meta_file);
        self.append_timing_line(&TimingRecord {
            phase: &spec.name,
            start_utc: &state.start_utc,
            end_utc: &state.end_utc,
            duration_s: result.elapsed_secs,
            exit_code: result.raw_exit_status,
            log_file: Some(&state.log_file),
            meta: &state.meta,
        });
        Ok(())
    }

    fn on_skipped_phase(&self, spec: &T3NodeSpec, reason: &str) {
        let now = utc_now_iso();
        output::line(&format!("PARTIAL T3: {reason}"));
        let meta = PhaseMetaFile {
            reused: false,
            skipped: true,
            cgroup_json: "null".to_owned(),
            memory_stat_json: "null".to_owned(),
            lane_psi_avg10: None,
        };
        self.append_timing_line(&TimingRecord {
            phase: &spec.name,
            start_utc: &now,
            end_utc: &now,
            duration_s: 0,
            exit_code: 0,
            log_file: None,
            meta: &meta,
        });
    }

    fn terminate_all(&self) {
        self.active.terminate_all();
    }

    fn stop_signal(&self) -> Option<i32> {
        signals::read_stop(&STOP_SIGNAL)
    }
}

fn spawn_logged(
    cmd: &mut Command,
    log_file: &Path,
    phase: &str,
    unit_name: Option<&str>,
    grace: Duration,
    active: &ActiveNodeRegistry,
) -> Result<i32, FatalGateError> {
    if active.is_terminating() {
        return Ok(143);
    }
    let out_file = File::create(log_file).map_err(|err| FatalGateError {
        exit_code: 1,
        message: format!("creating log file {}: {err}", log_file.display()),
    })?;
    let err_file = out_file.try_clone().map_err(|err| FatalGateError {
        exit_code: 1,
        message: format!("cloning log handle {}: {err}", log_file.display()),
    })?;
    cmd.stdout(Stdio::from(out_file));
    cmd.stderr(Stdio::from(err_file));
    if active.is_terminating() {
        return Ok(143);
    }
    let mut child = cmd.spawn().map_err(|err| FatalGateError {
        exit_code: 1,
        message: format!("spawning T3 phase {phase}: {err}"),
    })?;
    let pgid = i32::try_from(child.id()).unwrap_or(0);
    active.register(phase, pgid, unit_name.map(str::to_owned), grace);
    let waited = wait_child(&mut child, phase);
    active.unregister(phase);
    if let Some(unit) = unit_name {
        reap_lingering_scope_after_exit(phase, unit, &active.fuzz_user);
    }
    waited
}

enum TeeSignal {
    Marker,
    ChildExited,
}

fn spawn_tee_thread<R: std::io::Read + Send + 'static>(
    reader: R,
    log: &Arc<Mutex<File>>,
    seen: &Arc<AtomicBool>,
    tx: &mpsc::Sender<TeeSignal>,
    done: &Arc<(Mutex<usize>, Condvar)>,
) -> std::thread::JoinHandle<()> {
    let log = Arc::clone(log);
    let seen = Arc::clone(seen);
    let tx = tx.clone();
    let done = Arc::clone(done);
    std::thread::spawn(move || {
        tee_stream(reader, &log, &seen, &tx);
        let (lock, cv) = &*done;
        let mut count = lock.lock().expect("invariant: tee done lock not poisoned");
        *count += 1;
        cv.notify_all();
    })
}

fn drain_tee_threads(
    handles: Vec<std::thread::JoinHandle<()>>,
    done: &Arc<(Mutex<usize>, Condvar)>,
    expected: usize,
    terminating: bool,
) {
    if !terminating {
        for handle in handles {
            let _ = handle.join();
        }
        return;
    }
    let (lock, cv) = &**done;
    let deadline = Instant::now() + PERF_TEE_SHUTDOWN_DRAIN;
    let mut count = lock.lock().expect("invariant: tee done lock not poisoned");
    while *count < expected {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        let (guard, timeout) = cv
            .wait_timeout(count, remaining)
            .expect("invariant: tee done lock not poisoned");
        count = guard;
        if timeout.timed_out() {
            break;
        }
    }
    if *count >= expected {
        drop(count);
        for handle in handles {
            let _ = handle.join();
        }
    }
}

fn spawn_and_tee_perf<F: Fn() + Send + Sync>(
    cmd: &mut Command,
    log_file: &Path,
    phase: &str,
    unit_name: Option<&str>,
    grace: Duration,
    active: &ActiveNodeRegistry,
    on_marker: F,
) -> Result<i32, FatalGateError> {
    if active.is_terminating() {
        return Ok(143);
    }
    let file = Arc::new(Mutex::new(File::create(log_file).map_err(|err| {
        FatalGateError {
            exit_code: 1,
            message: format!("creating log file {}: {err}", log_file.display()),
        }
    })?));
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    if active.is_terminating() {
        return Ok(143);
    }
    let mut child = cmd.spawn().map_err(|err| FatalGateError {
        exit_code: 1,
        message: format!("spawning T3 phase {phase}: {err}"),
    })?;
    let pgid = i32::try_from(child.id()).unwrap_or(0);
    active.register(phase, pgid, unit_name.map(str::to_owned), grace);

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let seen = Arc::new(AtomicBool::new(false));
    let done = Arc::new((Mutex::new(0usize), Condvar::new()));
    let (tx, rx) = mpsc::channel::<TeeSignal>();
    let mut handles = Vec::new();
    let mut spawned = 0usize;
    if let Some(out) = stdout {
        spawned += 1;
        handles.push(spawn_tee_thread(out, &file, &seen, &tx, &done));
    }
    if let Some(err) = stderr {
        spawned += 1;
        handles.push(spawn_tee_thread(err, &file, &seen, &tx, &done));
    }
    let status = std::thread::scope(|scope| {
        let on_marker = &on_marker;
        scope.spawn(move || {
            while let Ok(sig) = rx.recv() {
                match sig {
                    TeeSignal::Marker => on_marker(),
                    TeeSignal::ChildExited => break,
                }
            }
        });
        let waited = wait_child(&mut child, phase);
        active.unregister(phase);
        if let Some(unit) = unit_name {
            reap_lingering_scope_after_exit(phase, unit, &active.fuzz_user);
        }
        drain_tee_threads(handles, &done, spawned, active.is_terminating());
        let _ = tx.send(TeeSignal::ChildExited);
        waited
    })?;
    Ok(status)
}

fn tee_stream<R: std::io::Read>(
    reader: R,
    log: &Mutex<File>,
    seen: &AtomicBool,
    tx: &mpsc::Sender<TeeSignal>,
) {
    let mut buf = BufReader::new(reader);
    let mut bytes = Vec::new();
    let marker = PERF_TAIL_ACTIVE_MARKER.as_bytes();
    loop {
        bytes.clear();
        match buf.read_until(b'\n', &mut bytes) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if let Ok(mut fh) = log.lock() {
                    let _ = fh.write_all(&bytes);
                }
                if !marker.is_empty()
                    && bytes.windows(marker.len()).any(|w| w == marker)
                    && !seen.swap(true, Ordering::SeqCst)
                {
                    let _ = tx.send(TeeSignal::Marker);
                }
            }
        }
    }
}

fn wait_child(child: &mut Child, phase: &str) -> Result<i32, FatalGateError> {
    let status = child.wait().map_err(|err| FatalGateError {
        exit_code: 1,
        message: format!("waiting for T3 phase {phase}: {err}"),
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if let Some(code) = status.code() {
            return Ok(code);
        }
        if let Some(sig) = status.signal() {
            return Ok(128 + sig);
        }
        Ok(1)
    }
    #[cfg(not(unix))]
    {
        Ok(status.code().unwrap_or(1))
    }
}

/// Probes Linux rootless `systemd-run --user --scope` `cpuset` delegation
/// under `slice` (matching `ci/gate-host.sh:824-829`). Never falls back to
/// `taskset -c`.
pub(super) fn probe_systemd_cpuset_delegation(
    slice: &str,
    probe_cpus: &CpuSet,
    mem_high: MemoryHighLimit,
) -> std::result::Result<(), String> {
    if !cfg!(target_os = "linux") {
        return Err("cgroup v2 cpuset delegation is Linux-only".to_owned());
    }
    if std::env::var("GOODFETCH_GATE_CGROUP")
        .ok()
        .as_deref()
        .is_some_and(|v| v == "off")
    {
        return Err("GOODFETCH_GATE_CGROUP=off".to_owned());
    }
    let test_cpu = probe_cpus
        .top_n(1)
        .unwrap_or_else(|| probe_cpus.clone())
        .format_spec();
    let out = Command::new("systemd-run")
        .args([
            "--user",
            "--scope",
            "--quiet",
            &format!("--slice={slice}"),
            "-p",
            &format!("AllowedCPUs={test_cpu}"),
            "-p",
            "MemoryAccounting=yes",
            "-p",
            &format!("MemoryHigh={}", mem_high.systemd_value()),
            "--",
            "true",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output();
    match out {
        Ok(result) if result.status.success() => Ok(()),
        Ok(result) => {
            let err = String::from_utf8_lossy(&result.stderr).trim().to_owned();
            if err.is_empty() {
                Err(format!(
                    "systemd-run cpuset delegation probe failed under {slice} (exit {})",
                    result.status.code().unwrap_or(1)
                ))
            } else {
                Err(format!(
                    "systemd-run cpuset delegation probe failed under {slice}: {err}"
                ))
            }
        }
        Err(err) => Err(format!("systemd-run unavailable: {err}")),
    }
}

/// Snapshots transient runner JUnit XML files produced by `phase` into
/// `<t3_junit_dir>/<phase>/` and deletes the transient originals (exact parity
/// with `snapshot_phase_junit` in `ci/t3-run.sh`), failing closed on directory
/// creation, directory read, or file move errors (`X-07`).
pub(super) fn snapshot_phase_junit_files(
    phase: &str,
    root: &Path,
    target_root: &Path,
    t3_junit_dir: &Path,
) -> Result<()> {
    let dest = t3_junit_dir.join(phase);
    match phase {
        "nextest-t3" | "daemon-soak" => {
            move_nextest_profile_junit(root, target_root, "t3", &dest)?;
        }
        "docker-sinks" => {
            move_nextest_profile_junit(root, target_root, "container", &dest)?;
        }
        "lazyfs-smoke" => {
            move_nextest_profile_junit(root, target_root, "ci", &dest)?;
        }
        "ts-python" => {
            move_dir_junits(&root.join("target/junit"), &dest)?;
        }
        "visual-docs" => {
            move_dir_junits(&root.join("target/visual-image/junit"), &dest)?;
            move_dir_junits(&root.join("target/junit"), &dest)?;
        }
        "swarm-dst-proptest" => {
            for profile in ["t3", "quick", "default", "ci"] {
                move_nextest_profile_junit(root, target_root, profile, &dest)?;
            }
            for base in [target_root.join("nextest"), root.join("target/nextest")] {
                if !base.exists() {
                    continue;
                }
                let entries = std::fs::read_dir(&base).with_context(|| {
                    format!("reading nextest JUnit directory {}", base.display())
                })?;
                let mut profiles = Vec::new();
                for entry in entries {
                    let entry = entry.with_context(|| {
                        format!("iterating nextest JUnit directory {}", base.display())
                    })?;
                    if let Ok(name) = entry.file_name().into_string()
                        && name.starts_with("simulation-seed-")
                    {
                        profiles.push(name);
                    }
                }
                profiles.sort();
                for profile in profiles {
                    move_nextest_profile_junit(root, target_root, &profile, &dest)?;
                }
            }
            move_dir_junits(&root.join("target/junit"), &dest)?;
        }
        "heavy-stress" => {
            move_nextest_profile_junit(root, target_root, "ci", &dest)?;
            move_dir_junits(&root.join("target/junit"), &dest)?;
        }
        "constrained-shuffled" => {
            for base in [target_root.join("nextest"), root.join("target/nextest")] {
                if !base.exists() {
                    continue;
                }
                let entries = std::fs::read_dir(&base).with_context(|| {
                    format!("reading nextest JUnit directory {}", base.display())
                })?;
                let mut profiles = Vec::new();
                for entry in entries {
                    let entry = entry.with_context(|| {
                        format!("iterating nextest JUnit directory {}", base.display())
                    })?;
                    if let Ok(name) = entry.file_name().into_string() {
                        profiles.push(name);
                    }
                }
                profiles.sort();
                for profile in profiles {
                    move_nextest_profile_junit(root, target_root, &profile, &dest)?;
                }
            }
            move_dir_junits(&root.join("target/junit"), &dest)?;
        }
        "counts-deep" | "perf" => {
            move_dir_junits(&target_root.join("junit").join(phase), &dest)?;
            move_dir_junits(&root.join("target/junit").join(phase), &dest)?;
        }
        _ => {}
    }
    Ok(())
}

fn parse_bool_flag(raw: &str) -> Option<bool> {
    match raw.trim() {
        "1" | "true" => Some(true),
        "0" | "false" => Some(false),
        _ => None,
    }
}

/// Persists `<t3_junit_dir>/<phase>/phase-env.json` with the phase's
/// effective enforced cgroup CPU/memory limits, enforcement status, optional
/// `order_seed`, and `detect_async_leaks` (`F-11`, `X-16`), preserving inner
/// enforced limits only when the phase explicitly confirmed enforcement
/// (`systemctl-set-property` or `systemd-run-scope`) and never mistaking
/// intended or unenforced limits for enforced limits.
pub(super) fn write_phase_env_json(
    phase_junit_dir: &Path,
    allowed_cpus: &str,
    memory_high: &str,
    scope_enforced: bool,
    order_seed: Option<u64>,
    detect_async_leaks: Option<bool>,
) {
    use crate::phase_env::{CgroupEnforcement, PhaseEnv};

    let env_path = phase_junit_dir.join("phase-env.json");
    let existing = std::fs::read_to_string(&env_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<PhaseEnv>(&raw).ok())
        .map(|mut env| {
            env.normalize();
            env
        });
    let grant_cpus =
        (scope_enforced && !allowed_cpus.trim().is_empty()).then(|| allowed_cpus.trim().to_owned());
    let grant_mem =
        (scope_enforced && !memory_high.trim().is_empty()).then(|| memory_high.trim().to_owned());
    let payload = match existing.as_ref().and_then(|env| env.cgroup_enforcement) {
        Some(
            enforcement @ (CgroupEnforcement::SystemctlSetProperty
            | CgroupEnforcement::SystemdRunScope),
        ) => {
            let prev = existing.unwrap_or_default();
            PhaseEnv {
                allowed_cpus: prev.allowed_cpus.or(grant_cpus),
                memory_high: prev.memory_high.or(grant_mem),
                cpu_quota: prev.cpu_quota,
                cgroup_enforcement: Some(enforcement),
                order_seed: order_seed.or(prev.order_seed),
                detect_async_leaks: prev.detect_async_leaks.or(detect_async_leaks),
            }
        }
        Some(CgroupEnforcement::Unenforced) => {
            let prev = existing.unwrap_or_default();
            PhaseEnv {
                allowed_cpus: None,
                memory_high: None,
                cpu_quota: None,
                cgroup_enforcement: Some(CgroupEnforcement::Unenforced),
                order_seed: order_seed.or(prev.order_seed),
                detect_async_leaks: prev.detect_async_leaks.or(detect_async_leaks),
            }
        }
        None => {
            let prev_order = existing.as_ref().and_then(|env| env.order_seed);
            let prev_leaks = existing.as_ref().and_then(|env| env.detect_async_leaks);
            let enforcement = if scope_enforced && (grant_cpus.is_some() || grant_mem.is_some()) {
                Some(CgroupEnforcement::SystemdRunScope)
            } else {
                Some(CgroupEnforcement::Unenforced)
            };
            PhaseEnv {
                allowed_cpus: grant_cpus,
                memory_high: grant_mem,
                cpu_quota: None,
                cgroup_enforcement: enforcement,
                order_seed: order_seed.or(prev_order),
                detect_async_leaks: prev_leaks.or(detect_async_leaks),
            }
        }
    };
    if std::fs::create_dir_all(phase_junit_dir).is_ok()
        && let Ok(text) = serde_json::to_string_pretty(&payload)
    {
        let _ = std::fs::write(&env_path, format!("{text}\n"));
    }
}

fn move_file_atomic(src: &Path, dst: &Path) -> std::io::Result<()> {
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    let tmp = dst.with_extension(format!(
        "tmp.{}.{}",
        std::process::id(),
        UNIT_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::copy(src, &tmp)?;
    if let Err(err) = std::fs::rename(&tmp, dst) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    let _ = std::fs::remove_file(src);
    Ok(())
}

fn move_nextest_profile_junit(
    root: &Path,
    target_root: &Path,
    profile: &str,
    dest: &Path,
) -> Result<()> {
    let candidates = [
        target_root.join("nextest").join(profile).join("junit.xml"),
        root.join("target/nextest").join(profile).join("junit.xml"),
    ];
    for report in candidates {
        if !report.is_file() {
            continue;
        }
        std::fs::create_dir_all(dest)
            .with_context(|| format!("creating T3 phase JUnit directory {}", dest.display()))?;
        let target_path = dest.join(format!("nextest-{profile}.xml"));
        move_file_atomic(&report, &target_path).with_context(|| {
            format!(
                "moving JUnit report {} to {}",
                report.display(),
                target_path.display()
            )
        })?;
    }
    Ok(())
}

fn move_dir_junits(src_dir: &Path, dest: &Path) -> Result<()> {
    if !src_dir.is_dir() {
        return Ok(());
    }
    let mut files = Vec::new();
    collect_xml_files(src_dir, &mut files)?;
    files.sort();
    for report in files {
        let rel = report.strip_prefix(src_dir).with_context(|| {
            format!(
                "computing relative JUnit path for {} under {}",
                report.display(),
                src_dir.display()
            )
        })?;
        let target = dest.join(rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("creating T3 phase JUnit directory {}", parent.display())
            })?;
        }
        move_file_atomic(&report, &target).with_context(|| {
            format!(
                "moving JUnit report {} to {}",
                report.display(),
                target.display()
            )
        })?;
    }
    Ok(())
}

fn collect_xml_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let entries = std::fs::read_dir(dir)
        .with_context(|| format!("reading JUnit source directory {}", dir.display()))?;
    for entry in entries {
        let entry =
            entry.with_context(|| format!("iterating JUnit source directory {}", dir.display()))?;
        let path = entry.path();
        if path.is_dir() {
            collect_xml_files(&path, out)?;
        } else if path.extension().is_some_and(|e| e == "xml") {
            out.push(path);
        }
    }
    Ok(())
}

fn read_phase_meta_file(path: &Path) -> PhaseMetaFile {
    let mut meta = PhaseMetaFile {
        cgroup_json: "null".to_owned(),
        memory_stat_json: "null".to_owned(),
        ..PhaseMetaFile::default()
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return meta;
    };
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("reused=") {
            meta.reused = v.trim() == "true";
        } else if let Some(v) = line.strip_prefix("skipped=") {
            meta.skipped = v.trim() == "true";
        } else if let Some(v) = line.strip_prefix("cgroup_json=") {
            let t = v.trim();
            if !t.is_empty() {
                t.clone_into(&mut meta.cgroup_json);
            }
        } else if let Some(v) = line.strip_prefix("memory_stat_json=") {
            let t = v.trim();
            if !t.is_empty() {
                t.clone_into(&mut meta.memory_stat_json);
            }
        } else if let Some(v) = line.strip_prefix("lane_psi_avg10=") {
            meta.lane_psi_avg10 = super::parse_hundredths(v);
        }
    }
    meta
}

fn detect_granted_cpus(cli_cpus: Option<&str>) -> Result<CpuSet> {
    if let Some(raw) = cli_cpus {
        return CpuSet::parse(raw);
    }
    if let Ok(raw) = std::env::var("GOODFETCH_GATE_RUNTIME_LAUNCHER_ALLOWED_CPUS")
        && !raw.trim().is_empty()
    {
        return CpuSet::parse(&raw);
    }
    if let Ok(raw) = std::env::var("GOODFETCH_GATE_CPUS")
        && !raw.trim().is_empty()
    {
        return CpuSet::parse(&raw);
    }
    if let Some(count) = parse_optional_pos_u64_env("GOODFETCH_T3_CORES")?
        .or(parse_optional_pos_u64_env("GOODFETCH_GATE_CORES")?)
    {
        return CpuSet::zero_to(usize::try_from(count).unwrap_or(1));
    }
    if let Some(effective) = read_self_cgroup_effective_cpus() {
        return Ok(effective);
    }
    let count = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    CpuSet::zero_to(count.max(1))
}

fn kv_output_value<'a>(stdout: &'a str, key: &str) -> Option<&'a str> {
    stdout.lines().find_map(|line| {
        let (k, v) = line.split_once('=')?;
        (k.trim() == key).then_some(v.trim())
    })
}

fn read_self_cgroup_effective_cpus() -> Option<CpuSet> {
    let raw = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let limits = crate::gate::budget::read_linux_cgroup_limits(Path::new("/sys/fs/cgroup"), &raw);
    CpuSet::from_cpus(limits.effective_cpus?)
}

fn detect_mem_available_gib(cli_override: Option<u64>) -> u64 {
    if let Some(v) = cli_override {
        return v;
    }
    if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
        if let Some(gib) = parse_mem_available_gib(&text) {
            return gib;
        }
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:")
                && let Some(kib) = rest
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
            {
                return kib / 1_048_576;
            }
        }
    }
    0
}

fn free_disk_gib(path: &Path) -> Option<u64> {
    sweep_target::free_bytes(path)
        .ok()
        .map(|bytes| bytes / 1_073_741_824)
}

fn existing_ancestor(path: &Path) -> PathBuf {
    let mut probe = path.to_path_buf();
    while !probe.exists() {
        let Some(parent) = probe.parent() else {
            return PathBuf::from("/");
        };
        probe = parent.to_path_buf();
    }
    probe
}

fn utc_now_iso() -> String {
    Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn resolve_plan_input(args: &ScheduleArguments, root: &Path) -> Result<PlanInput> {
    let requested_schedule = if args.serial {
        ScheduleMode::Serial
    } else {
        args.schedule
    };
    let universe = detect_granted_cpus(args.cpus.as_deref())?;
    let mem_available_gib = detect_mem_available_gib(args.mem_available_gib);
    let min_two_lane_mem_gib =
        parse_optional_u64_env("GOODFETCH_GATE_RUNTIME_T3_MIN_TWO_LANE_MEM_GIB")?
            .unwrap_or(DEFAULT_MIN_TWO_LANE_MEM_GIB);
    let lane_m_override = read_lane_m_override()?;
    let mem_high_lane_t = read_memory_high_env("GOODFETCH_GATE_RUNTIME_T3_LANE_T_MEMORY_HIGH_GB")?;
    let mem_high_lane_m = read_memory_high_env("GOODFETCH_GATE_RUNTIME_T3_LANE_M_MEMORY_HIGH_GB")?;
    let caller_fuzz_target_seconds = parse_optional_pos_u64_env("GOODFETCH_FUZZ_TARGET_SECONDS")?;
    let caller_fuzz_seconds = parse_optional_pos_u64_env("GOODFETCH_FUZZ_SECONDS")?;
    let global_timeout_override_s = parse_optional_pos_u64_env("GOODFETCH_T3_PHASE_TIMEOUT_S")?;
    let per_phase_timeout_overrides_s = collect_per_phase_timeout_overrides()?;

    let (cgroup_cpuset_available, cgroup_unavailable_reason) =
        if requested_schedule == ScheduleMode::Serial {
            (true, None)
        } else {
            match probe_systemd_cpuset_delegation(&args.slice, &universe, mem_high_lane_m) {
                Ok(()) => (true, None),
                Err(reason) => (false, Some(reason)),
            }
        };

    Ok(PlanInput {
        mode: args.mode,
        requested_schedule,
        fuzz_mode: args.fuzz_mode,
        perf_mode: args.perf_mode,
        universe,
        mem_available_gib,
        min_two_lane_mem_gib,
        cgroup_cpuset_available,
        cgroup_unavailable_reason,
        lane_m_override,
        lane_t_memory_high: mem_high_lane_t,
        lane_m_memory_high: mem_high_lane_m,
        caller_fuzz_target_seconds,
        caller_fuzz_seconds,
        fuzz_target_count: discover_fuzz_target_count(root),
        global_timeout_override_s,
        per_phase_timeout_overrides_s,
        slice: args.slice.clone(),
    })
}

pub(super) fn run_schedule_cli(
    args: &ScheduleArguments,
    environment: &Environment,
    started: Instant,
) -> Result<ExitCode> {
    check_print_plan_or_records(args)?;
    let input = resolve_plan_input(args, &environment.root)?;
    let plan = build_t3_plan(&input)?;
    if args.print_plan {
        output::line(render_plan(&plan).trim_end_matches('\n'));
        return Ok(ExitCode::SUCCESS);
    }

    let root = environment.root.clone();
    let records = environment.path(
        args.records
            .as_deref()
            .expect("invariant: checked by check_print_plan_or_records"),
    );
    let lock_held = std::env::var(QUIET_SHARE_LOCK_HELD_ENV).ok();
    let _lock_guard = acquire_schedule_lock(
        args.quiet_share_lock.as_deref(),
        lock_held.as_deref(),
        &root,
        args.mode,
    )?;

    for note in &plan.fallback_notes {
        output::line(&format!("T3 schedule notice: {note}"));
    }
    if let Some(ref split) = plan.split {
        output::line(&format!(
            "T3 schedule active: {} (slice={}, Lane T={} [{} cores, MemoryHigh={}], Lane M={} [{} cores, MemoryHigh={}], fold={})",
            plan.effective_schedule.as_str(),
            plan.slice,
            split.lane_t,
            split.lane_t.len(),
            plan.lane_t_memory_high.display_value(),
            split.lane_m,
            split.lane_m.len(),
            plan.lane_m_memory_high.display_value(),
            plan.fold_active,
        ));
    }

    let executor = build_scheduled_executor(args, environment, started, &root, &records, &plan)?;
    signals::install();
    let summary = match execute_t3_plan(&plan, Arc::clone(&executor)) {
        Ok(s) => s,
        Err(fatal) => {
            executor.runner.flush_unrecorded_phases();
            output::error(&format!("error: T3 scheduler aborted: {}", fatal.message));
            return Ok(exit_code_from_status(fatal.exit_code));
        }
    };
    executor.runner.flush_unrecorded_phases();

    let realized = executor.realized_order();
    output::line(&format!(
        "Realized schedule order: {}",
        format_realized_order(&realized)
    ));
    let mut verdict = if let Some(sig) = summary.interrupted_signal {
        128 + sig
    } else {
        summary.first_red_status.unwrap_or(0)
    };
    let phase_exits = executor.runner.recorded_phase_exits();
    if let Err(err) = write_t3_junit_manifest(&executor.runner.junit_dir, verdict, &phase_exits) {
        output::error(&format!(
            "error: failed to write canonical T3 JUnit manifest: {err:#}"
        ));
        if verdict == 0 {
            verdict = 1;
        }
    }
    executor.runner.print_summary_table(verdict);
    if !summary.red.is_empty() {
        let failed: Vec<String> = summary
            .red
            .iter()
            .map(|(name, code)| format!("{name}:{code}"))
            .collect();
        output::error(&format!(
            "T3 scheduled failing phases: {}",
            failed.join(" ")
        ));
    }
    Ok(exit_code_from_status(verdict))
}

fn build_scheduled_executor(
    args: &ScheduleArguments,
    environment: &Environment,
    started: Instant,
    root: &Path,
    records: &Path,
    plan: &T3SchedulePlan,
) -> Result<Arc<T3ScheduledExecutor<SystemdPhaseRunner, HostResourceProbe>>> {
    let runner = build_systemd_runner(args, environment, root, records, plan)?;
    let expected_constrained_duration = std::fs::read_to_string(&runner.timings_file)
        .ok()
        .and_then(|raw| estimate_phase_duration_from_timings(&raw, "constrained-shuffled"));
    let probe = HostResourceProbe::new(started, runner.target_root.clone(), args.mem_available_gib);
    let veto_policy = read_veto_policy(args.min_free_gb)?;
    let downgrade_cb = Arc::new(|ev: &DemandDowngradeEvent| {
        let narrowed = ev
            .narrowed_cpus
            .as_ref()
            .map_or_else(|| "unchanged".to_owned(), CpuSet::format_spec);
        output::line(&format!(
            "=== T3 demand downgrade: {} emitted '{}' ({} -> {} cores, scope AllowedCPUs={narrowed}) ===",
            ev.phase, PERF_TAIL_ACTIVE_MARKER, ev.from_cores, ev.to_cores
        ));
    });
    Ok(Arc::new(
        T3ScheduledExecutor::new(
            plan.clone(),
            runner,
            probe,
            veto_policy,
            Some(downgrade_cb),
            true,
        )
        .with_expected_constrained_duration(expected_constrained_duration),
    ))
}

fn write_t3_junit_manifest(
    junit_dir: &Path,
    verdict: i32,
    phase_exits: &BTreeMap<String, i32>,
) -> Result<()> {
    crate::junit::manifest::write_canonical_t3_manifest_with_phases(
        junit_dir,
        verdict,
        phase_exits,
    )?;
    Ok(())
}

fn build_systemd_runner(
    args: &ScheduleArguments,
    environment: &Environment,
    root: &Path,
    records: &Path,
    plan: &T3SchedulePlan,
) -> Result<SystemdPhaseRunner> {
    let commit = match &args.commit {
        Some(c) if !c.trim().is_empty() => c.trim().to_owned(),
        _ => git::line(root, &["rev-parse", "--verify", "HEAD"])?,
    };
    let target_root = match std::env::var("CARGO_TARGET_DIR") {
        Ok(raw) if !raw.trim().is_empty() => environment.path(Path::new(&raw)),
        _ => environment.path(&args.target_dir),
    };
    let common_dir = git::line(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .map_or_else(|_| target_root.clone(), PathBuf::from);
    let timings_file = args.timings_file.as_deref().map_or_else(
        || common_dir.join("goodfetch-t3-timings.jsonl"),
        |p| environment.path(p),
    );
    let logs_dir = args.logs_dir.as_deref().map_or_else(
        || records.join("t3-logs").join(&commit),
        |p| environment.path(p),
    );
    let junit_dir = args
        .junit_dir
        .as_deref()
        .map_or_else(|| root.join("target/t3-junit"), |p| environment.path(p));
    let meta_dir = args.meta_dir.as_deref().map_or_else(
        || root.join("target/t3-nextest-metadata"),
        |p| environment.path(p),
    );
    std::fs::create_dir_all(&logs_dir)
        .with_context(|| format!("creating T3 logs folder {}", logs_dir.display()))?;
    std::fs::create_dir_all(&junit_dir)
        .with_context(|| format!("creating T3 JUnit folder {}", junit_dir.display()))?;
    std::fs::create_dir_all(&meta_dir)
        .with_context(|| format!("creating T3 metadata folder {}", meta_dir.display()))?;
    let phase_runner = args
        .phase_runner
        .as_deref()
        .map_or_else(|| root.join("ci/t3-run.sh"), |p| environment.path(p));
    let xtask_bin = match &args.xtask_bin {
        Some(p) => environment.path(p),
        None => std::env::current_exe().context("resolving current xtask executable")?,
    };
    let gate_vars = match &args.gate_vars_file {
        Some(path) => {
            let resolved = environment.path(path);
            std::fs::read_to_string(&resolved)
                .with_context(|| format!("reading gate vars file {}", resolved.display()))?
        }
        None => String::new(),
    };
    let gate_key = std::env::var("GOODFETCH_GATE_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let grace_override = parse_optional_u64_env("GOODFETCH_GATE_RUNTIME_T3_SHUTDOWN_GRACE_MS")?
        .map(Duration::from_millis);

    let parent_scope_unit = (plan.effective_schedule != ScheduleMode::Serial)
        .then(detect_parent_user_scope_unit)
        .flatten();

    Ok(SystemdPhaseRunner {
        root: root.to_path_buf(),
        target_dir: args.target_dir.clone(),
        target_root,
        records: records.to_path_buf(),
        commit,
        mode: plan.mode,
        fuzz_mode: plan.fuzz_mode,
        perf_mode: plan.perf_mode,
        effective_schedule: plan.effective_schedule,
        slice: plan.slice.clone(),
        parent_scope_unit,
        no_resume: no_resume_enabled(args.no_resume, environment),
        last_green: args.last_green.clone(),
        gate_vars,
        gate_key,
        phase_runner,
        xtask_bin,
        logs_dir,
        junit_dir,
        meta_dir,
        timings_file,
        active: ActiveNodeRegistry::new(grace_override),
        phase_states: Mutex::new(BTreeMap::new()),
        summary_rows: Mutex::new(Vec::new()),
    })
}

fn acquire_schedule_lock(
    lock_path: Option<&Path>,
    lock_held_env: Option<&str>,
    root: &Path,
    mode: T3Mode,
) -> Result<Option<HostLockGuard>> {
    let Some(path) = lock_path else {
        return Ok(None);
    };
    if !lock_held_env.is_none_or(str::is_empty) {
        return Ok(None);
    }
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    HostLockGuard::acquire(&resolved, &format!("t3-schedule:{}", mode.as_str())).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquire_schedule_lock_uses_unified_host_lock_and_respects_held_env() {
        let dir = tempfile::tempdir().unwrap();
        let lock_rel = Path::new("locks/host.lock");
        let lock_abs = dir.path().join(lock_rel);

        let guard = acquire_schedule_lock(Some(lock_rel), None, dir.path(), T3Mode::QuietWindow)
            .expect("initial lock acquisition must succeed")
            .expect("lock guard must be returned when not already held");
        let holder = std::fs::read_to_string(format!("{}.holder", lock_abs.display())).unwrap();
        assert!(
            holder.contains("owner=t3-schedule:quiet-window"),
            "unexpected holder metadata: {holder}"
        );

        let err = acquire_schedule_lock(Some(lock_rel), Some(""), dir.path(), T3Mode::QuietWindow)
            .expect_err("contended lock must fail closed");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("exclusive host lock at") && msg.contains("t3-schedule:quiet-window"),
            "expected unified quiet_host contention error with holder, got: {msg}"
        );

        let inherited =
            acquire_schedule_lock(Some(lock_rel), Some("1"), dir.path(), T3Mode::QuietWindow)
                .expect("inherited lock must not contend");
        assert!(inherited.is_none());

        drop(guard);
        assert!(
            !PathBuf::from(format!("{}.holder", lock_abs.display())).exists(),
            "dropping guard must clean up .holder metadata"
        );
    }

    #[test]
    fn deferred_record_phase_ownership_allows_exact_and_known_subphases_only() {
        for (executed, record) in [
            ("nextest-t3", "nextest-t3"),
            ("ts-python", "ts-python"),
            ("docker-sinks", "docker-sinks"),
            ("heavy-stress", "heavy-stress"),
            ("counts-deep", "counts-deep"),
            ("perf", "perf"),
            ("daemon-soak", "daemon-soak"),
            ("fuzz-32", "fuzz-32"),
            ("swarm-dst-proptest", "swarm-dst-proptest"),
            ("constrained-shuffled", "constrained-shuffled"),
            ("visual-docs", "visual"),
            ("visual-docs", "lint-docs"),
            ("fuzz-run", "fuzz-32"),
        ] {
            assert!(
                deferred_record_belongs_to_phase(executed, record),
                "expected ({executed}, {record}) to be accepted"
            );
        }

        for (executed, record) in [
            ("nextest-t3", "ts-python"),
            ("nextest-t3", "visual"),
            ("nextest-t3", "lint-docs"),
            ("nextest-t3", "fuzz-32"),
            ("nextest-t3", "heavy-stress"),
            ("fuzz-build", "fuzz-32"),
            ("visual-docs", "nextest-t3"),
            ("fuzz-run", "ts-python"),
        ] {
            assert!(
                !deferred_record_belongs_to_phase(executed, record),
                "expected foreign ({executed}, {record}) to be rejected"
            );
        }
    }

    #[cfg(unix)]
    fn make_stub_phase_runner(dir: &Path) -> (SystemdPhaseRunner, PathBuf) {
        use std::os::unix::fs::PermissionsExt as _;

        let root = dir.join("repo");
        let records = dir.join("records");
        let logs_dir = dir.join("logs");
        let junit_dir = dir.join("junit");
        let meta_dir = dir.join("meta");
        for p in [&root, &records, &logs_dir, &junit_dir, &meta_dir] {
            std::fs::create_dir_all(p).unwrap();
        }
        let calls_log = dir.join("xtask-calls.log");
        let stub_xtask = dir.join("stub-xtask");
        std::fs::write(
            &stub_xtask,
            format!(
                "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> '{}'\nprintf 'recorded=true\\n'\n",
                calls_log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stub_xtask, std::fs::Permissions::from_mode(0o755)).unwrap();

        let runner = SystemdPhaseRunner {
            root: root.clone(),
            target_dir: root.join("target"),
            target_root: root.join("target"),
            records,
            commit: "1111111111111111111111111111111111111111".to_owned(),
            mode: T3Mode::QuietWindow,
            fuzz_mode: FuzzScope::Deep,
            perf_mode: PerfScope::Full,
            effective_schedule: ScheduleMode::LanesFold,
            slice: "goodfetch-gate.slice".to_owned(),
            parent_scope_unit: None,
            no_resume: false,
            last_green: None,
            gate_vars: String::new(),
            gate_key: None,
            phase_runner: root.join("ci/t3-run.sh"),
            xtask_bin: stub_xtask,
            logs_dir,
            junit_dir,
            meta_dir,
            timings_file: dir.join("timings.jsonl"),
            active: ActiveNodeRegistry::new(None),
            phase_states: Mutex::new(BTreeMap::new()),
            summary_rows: Mutex::new(Vec::new()),
        };
        (runner, calls_log)
    }

    #[cfg(unix)]
    #[test]
    fn flush_deferred_records_rejects_foreign_phase_and_accepts_legitimate_subphases() {
        let dir = tempfile::tempdir().unwrap();
        let (runner, calls_log) = make_stub_phase_runner(dir.path());

        // 1. Foreign records during `nextest-t3` are skipped; own `nextest-t3` record applies.
        let mixed = dir.path().join("mixed.jsonl");
        std::fs::write(
            &mixed,
            concat!(
                r#"{"kind":"phase-record","phase":"ts-python","exit_status":0}"#,
                "\n",
                r#"{"kind":"phase-checkpoint","phase":"fuzz-32"}"#,
                "\n",
                r#"{"kind":"phase-record","phase":"nextest-t3","exit_status":0}"#,
                "\n",
            ),
        )
        .unwrap();
        runner.flush_deferred_records(&mixed, "nextest-t3");
        let calls = std::fs::read_to_string(&calls_log).unwrap();
        assert!(
            calls.contains("--phase nextest-t3"),
            "own phase record must apply:\n{calls}"
        );
        assert!(
            !calls.contains("--phase ts-python") && !calls.contains("--phase fuzz-32"),
            "foreign phase records must be rejected:\n{calls}"
        );
        assert!(
            mixed.exists(),
            "defer file with rejected foreign records should be retained for inspection"
        );

        // 2. Legitimate `visual-docs` sub-phases (`visual`, `lint-docs`) apply and clean up.
        let _ = std::fs::remove_file(&calls_log);
        let vdocs = dir.path().join("visual-docs.jsonl");
        std::fs::write(
            &vdocs,
            concat!(
                r#"{"kind":"phase-record","phase":"visual","exit_status":0}"#,
                "\n",
                r#"{"kind":"phase-record","phase":"lint-docs","exit_status":0}"#,
                "\n",
            ),
        )
        .unwrap();
        runner.flush_deferred_records(&vdocs, "visual-docs");
        let vcalls = std::fs::read_to_string(&calls_log).unwrap();
        assert!(
            vcalls.contains("--phase visual") && vcalls.contains("--phase lint-docs"),
            "visual-docs sub-phases must apply:\n{vcalls}"
        );
        assert!(!vdocs.exists(), "clean defer file must be removed");

        // 3. Legitimate `fuzz-run` -> `fuzz-32` checkpoint applies and cleans up.
        let _ = std::fs::remove_file(&calls_log);
        let fuzz = dir.path().join("fuzz-run.jsonl");
        std::fs::write(&fuzz, r#"{"kind":"phase-checkpoint","phase":"fuzz-32"}"#).unwrap();
        runner.flush_deferred_records(&fuzz, "fuzz-run");
        let fcalls = std::fs::read_to_string(&calls_log).unwrap();
        assert!(
            fcalls.contains("phase-checkpoint record") && fcalls.contains("--phase fuzz-32"),
            "fuzz-run -> fuzz-32 checkpoint must apply:\n{fcalls}"
        );
        assert!(!fuzz.exists(), "clean defer file must be removed");
    }

    #[test]
    fn host_resource_probe_uses_mem_available_gib_override_instead_of_proc_meminfo() {
        let dir = tempfile::tempdir().unwrap();
        let probe = HostResourceProbe::new(Instant::now(), dir.path().to_path_buf(), Some(128));
        let (mem_gib, _, _) = probe.read_host_metrics();
        assert_eq!(mem_gib, Some(128));
    }
}
