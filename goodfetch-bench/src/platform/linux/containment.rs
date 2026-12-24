//! Contain a Linux workload from launch through its final sample and reap.
//!
//! Size: placement, accounting and cleanup must follow the same process
//! tree when a persistent cgroup, systemd scope or process group is used.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::parse::{
    CgroupCpuStat, ProcPidCpuTicks, format_allowed_cpus, parse_cgroup_v2_path, parse_cpu_stat,
    parse_proc_pid_stat_cpu_ticks, parse_psi_some_metrics, parse_smaps_rollup,
};
use super::proc_metrics::{
    accounting_ticks_per_second, is_zombie, parse_linux_proc_stat_start_time,
};
use super::psi::{
    BASELINE_ADVANCE_MIN_INTERVAL, MidBlockPsiStateLock, record_sut_scope_completion,
    refresh_sliding_psi_snapshot,
};
use super::{
    ConmonContainerTracker, LinuxSmapsAggregate, collect_proc_children_in_root,
    compute_cgroup_working_set_bytes, parse_cgroup_memory_stat_inactive_file,
};
use crate::platform::accumulate_ram_gb_seconds;
use crate::platform::unix::{is_pid_alive, isolate_process_group, send_sigkill, workload_pid};
use crate::types::{
    CommandSpec, CpuUsage, HostError, MemorySample, Metric, MissingReason, OptionalCapabilityState,
    ProcessTreeUsage, RunTermination, WorkloadRun,
};

#[derive(Default)]
struct SampleAccumulator {
    cpu_stat: CgroupCpuStat,
    saw_cgroup_cpu: bool,
    per_pid_cpu: BTreeMap<u32, ProcPidCpuTicks>,
    root_pid: u32,
    has_cgroup: bool,
    peak_memory_bytes: Option<u64>,
    cgroup_peak_bytes: Option<u64>,
    cgroup_working_set_bytes: Option<u64>,
    ram_gb_seconds: f64,
    memory_samples: u64,
    peak_pss_bytes: Option<u64>,
    peak_uss_bytes: Option<u64>,
    peak_anon_bytes: Option<u64>,
    smaps_denied: bool,
    smaps_partial_reason: Option<String>,
    max_processes: u32,
    max_cgroup_cpu_psi_total: u64,
    max_cgroup_io_psi_total: u64,
    conmon_containers: ConmonContainerTracker,
}

impl SampleAccumulator {
    fn into_usage(self, wall_seconds: f64) -> ProcessTreeUsage {
        let cpu = if self.saw_cgroup_cpu && self.cpu_stat.usage_usec > 0 {
            Metric::Measured(self.cpu_stat.to_cpu_usage())
        } else if !self.per_pid_cpu.is_empty() {
            Metric::Measured(fallback_proc_cpu_usage(&self.per_pid_cpu, self.root_pid))
        } else if self.saw_cgroup_cpu {
            Metric::Measured(self.cpu_stat.to_cpu_usage())
        } else {
            Metric::Missing(MissingReason::ProcessExitedBeforeSample {})
        };

        let wrap_smaps = |val: Option<u64>| match (val, &self.smaps_partial_reason) {
            (Some(v), Some(reason)) => Metric::Partial {
                value: v,
                reason: reason.clone(),
            },
            (Some(v), None) => Metric::Measured(v),
            (None, _) if self.smaps_denied => Metric::Denied,
            (None, _) => Metric::Missing(MissingReason::ProcessExitedBeforeSample {}),
        };

        let cgroup_metric = |val: Option<u64>| {
            if self.has_cgroup {
                val.map_or(
                    Metric::Missing(MissingReason::ProcessExitedBeforeSample {}),
                    Metric::Measured,
                )
            } else {
                Metric::Unsupported
            }
        };

        let memory_sample = MemorySample {
            sum_pss_bytes: wrap_smaps(self.peak_pss_bytes),
            sum_uss_bytes: wrap_smaps(self.peak_uss_bytes),
            rss_anon_bytes: wrap_smaps(self.peak_anon_bytes),
            cgroup_working_set_bytes: cgroup_metric(self.cgroup_working_set_bytes),
            cgroup_peak_bytes: cgroup_metric(self.cgroup_peak_bytes),
            phys_footprint_bytes: Metric::Unsupported,
            private_working_set_bytes: Metric::Unsupported,
            max_rss_bytes: Metric::NotApplicable,
            idle_memory_bytes: Metric::NotApplicable,
        };

        let peak_memory_bytes = self.peak_memory_bytes.map_or(
            if self.smaps_denied && !self.has_cgroup {
                Metric::Denied
            } else {
                Metric::Missing(MissingReason::NoSamplesCollected {})
            },
            Metric::Measured,
        );

        let ram_gb_seconds = if self.memory_samples > 0 {
            Metric::Measured(self.ram_gb_seconds)
        } else if self.smaps_denied && !self.has_cgroup {
            Metric::Denied
        } else {
            Metric::Missing(MissingReason::NoSamplesCollected {})
        };

        ProcessTreeUsage {
            cpu,
            peak_memory_bytes,
            ram_gb_seconds,
            memory_samples: self.memory_samples,
            memory_sample,
            processes_observed: self.max_processes.max(1),
            wall_seconds,
        }
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "clock tick counts convert cleanly to CPU seconds as f64"
)]
fn fallback_proc_cpu_usage(per_pid: &BTreeMap<u32, ProcPidCpuTicks>, root_pid: u32) -> CpuUsage {
    let ticks_per_sec = accounting_ticks_per_second();
    let sum_user: u64 = per_pid.values().map(|t| t.utime).sum();
    let sum_sys: u64 = per_pid.values().map(|t| t.stime).sum();
    let (root_user, root_sys) = per_pid.get(&root_pid).map_or((0, 0), |r| {
        (
            r.utime.saturating_add(r.cutime),
            r.stime.saturating_add(r.cstime),
        )
    });
    CpuUsage {
        user_seconds: sum_user.max(root_user) as f64 / ticks_per_sec,
        system_seconds: sum_sys.max(root_sys) as f64 / ticks_per_sec,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootChildState {
    /// Child may still be running; its PID and PGID are pinned in the kernel
    /// PID namespace.
    Running,
    /// `waitid(P_PID, WEXITED | WNOWAIT)` observed exit; child is an unreaped
    /// zombie, keeping its PID and PGID pinned until `child.wait()` reaps it.
    ExitedUnreaped,
    /// `child.wait()` has reaped the child; its PID may be recycled once no
    /// member remains in its process group.
    Reaped,
}

impl RootChildState {
    const fn is_reaped(self) -> bool {
        matches!(self, Self::Reaped)
    }

    const fn is_root_exited(self) -> bool {
        matches!(self, Self::ExitedUnreaped | Self::Reaped)
    }
}

const SETTLE_TIMEOUT: Duration = Duration::from_secs(2);

/// Guard guaranteeing atomic termination of the entire process tree and
/// cgroup scope on timeout, cancellation, error, or panic drop.
struct ScopeGuard {
    child: Child,
    cgroup_dir: Option<PathBuf>,
    /// Direct persistent leaf cgroup v2 directory created by this runner (removed on drop).
    owned_cgroup_dir: Option<PathBuf>,
    use_systemd_scope: bool,
    has_dedicated_pgroup: bool,
    unit_name: String,
    seen_pids: BTreeMap<u32, u64>,
    root_state: RootChildState,
}

impl ScopeGuard {
    fn refresh_scope_cgroup(&mut self) {
        if self.use_systemd_scope && self.cgroup_dir.is_none() {
            self.cgroup_dir = discover_scope_cgroup(self.child.id(), &self.unit_name);
        }
    }

    fn mark_exited_unreaped(&mut self) {
        if matches!(self.root_state, RootChildState::Running) {
            self.root_state = RootChildState::ExitedUnreaped;
            self.seen_pids.remove(&self.child.id());
        }
    }

    fn wait_until_root_exited_unreaped(&mut self, deadline: Instant) {
        if !matches!(self.root_state, RootChildState::Running) {
            return;
        }
        let root_pid = self.child.id();
        loop {
            match poll_child_exited_unreaped(root_pid) {
                Ok(ChildExitPoll::ExitedUnreaped) => {
                    self.mark_exited_unreaped();
                    return;
                }
                Ok(ChildExitPoll::NoChild) => {
                    self.root_state = RootChildState::Reaped;
                    self.seen_pids.remove(&root_pid);
                    self.has_dedicated_pgroup = false;
                    return;
                }
                Ok(ChildExitPoll::Running) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return;
                    }
                    let sleep_for =
                        Duration::from_millis(5).min(deadline.saturating_duration_since(now));
                    std::thread::sleep(sleep_for);
                }
                Err(_) => return,
            }
        }
    }

    fn reap_pinned_child(&mut self) -> std::io::Result<ExitStatus> {
        let res = self.child.wait();
        self.root_state = RootChildState::Reaped;
        self.seen_pids.remove(&self.child.id());
        // Pgroup/descendant cleanup completed while `root_pid` was still
        // pinned unreaped, so never probe or signal PGID `root_pid` again.
        self.has_dedicated_pgroup = false;
        res
    }

    /// Records a currently discovered non-root workload member with its
    /// `/proc/<pid>/stat` start time. Returns `true` when `(pid, starttime)`
    /// is newly inserted or replaced with a newer process instance.
    fn record_seen_pid(&mut self, pid: u32) -> bool {
        if pid == self.child.id() {
            return false;
        }
        let Some(start_time) = live_pid_start_time(pid) else {
            self.seen_pids.remove(&pid);
            return false;
        };
        self.seen_pids.insert(pid, start_time) != Some(start_time)
    }

    fn prune_seen_pids(&mut self) {
        let root_pid = self.child.id();
        self.seen_pids.retain(|&pid, &mut recorded_start| {
            pid != root_pid && live_pid_start_time(pid) == Some(recorded_start)
        });
    }

    fn signal_seen_pids(&mut self) {
        let root_pid = self.child.id();
        self.seen_pids.retain(|&pid, &mut recorded_start| {
            if pid == root_pid || live_pid_start_time(pid) != Some(recorded_start) {
                return false;
            }
            send_sigkill(pid);
            true
        });
    }

    /// Returns whether the dedicated process group is still safe to inspect or
    /// signal. Once `root_pid` has been reaped and the kernel reports `ESRCH`
    /// for the process group, the group is permanently extinct and
    /// `has_dedicated_pgroup` latches to `false` so later PID/PGID reuse can
    /// never target an unrelated process group.
    fn pgroup_active(&mut self) -> bool {
        if !self.has_dedicated_pgroup {
            return false;
        }
        if self.root_state.is_reaped() && !is_pgroup_alive(self.child.id()) {
            self.has_dedicated_pgroup = false;
            return false;
        }
        true
    }

    fn signal_dedicated_pgroup(&mut self) {
        if !self.pgroup_active() {
            return;
        }
        let alive = try_send_sigkill_pgroup(self.child.id());
        if self.root_state.is_reaped() && !alive {
            self.has_dedicated_pgroup = false;
        }
    }

    fn collect_live_pgroup_members(&mut self) -> Vec<u32> {
        if !self.pgroup_active() {
            return Vec::new();
        }
        let root_pid = self.child.id();
        let members = collect_proc_pgroup_in_root(Path::new("/proc"), root_pid);
        if members.is_empty() && self.root_state.is_reaped() {
            let _ = self.pgroup_active();
        }
        members
    }

    fn record_live_members(&mut self) {
        self.refresh_scope_cgroup();
        let root_pid = self.child.id();
        if let Some(cg_pids) = self.cgroup_dir.as_deref().map(read_cgroup_pids) {
            for pid in cg_pids {
                let _ = self.record_seen_pid(pid);
            }
        }
        if !self.root_state.is_root_exited() {
            for pid in collect_proc_descendants(root_pid) {
                let _ = self.record_seen_pid(pid);
            }
        }
        for pid in self.collect_live_pgroup_members() {
            let _ = self.record_seen_pid(pid);
        }
    }

    fn send_kill_signals(&mut self) {
        // Snapshot live cgroup, descendant, and process-group members BEFORE
        // sending SIGKILL so processes entering PF_EXITING / cgroup_exit or
        // getting reparented on root exit remain tracked until settled.
        self.record_live_members();
        if let Some(cg) = self.cgroup_dir.as_deref() {
            let _ = std::fs::write(cg.join("cgroup.kill"), b"1");
            let cg_pids = read_cgroup_pids(cg);
            for pid in cg_pids {
                let _ = self.record_seen_pid(pid);
            }
        }
        self.signal_dedicated_pgroup();
        if !self.root_state.is_root_exited() {
            let _ = self.child.kill();
        }
        self.signal_seen_pids();
        for pid in self.collect_live_pgroup_members() {
            if self.record_seen_pid(pid) {
                send_sigkill(pid);
            }
        }
    }

    /// Kills and settles all non-root descendants while keeping `root_pid`
    /// pinned as an unreaped zombie (via `waitid(WNOWAIT)`) whenever
    /// `!self.root_state.is_reaped()`, eliminating PID/PGID recycling across
    /// teardown.
    fn kill_and_settle_pinned(&mut self) -> u32 {
        self.send_kill_signals();
        let settle_deadline = Instant::now() + SETTLE_TIMEOUT;
        self.wait_until_root_exited_unreaped(settle_deadline);
        self.settle_survivors(settle_deadline)
    }

    /// Cleans up any leaked descendants after `root_pid` has already exited
    /// (`ExitedUnreaped`) while keeping `root_pid` pinned unreaped so the
    /// caller can reap it and collect its `ExitStatus` afterwards.
    fn cleanup_after_root_exit_pinned(&mut self) -> u32 {
        // Snapshot live cgroup and process-group members BEFORE signaling so
        // descendants killed by `cgroup.kill` or `killpg` that leave
        // `cgroup.procs` during kernel `cgroup_exit()` while still mid-`do_exit()`
        // remain tracked in `seen_pids` until fully dead or zombie.
        self.record_live_members();
        // Atomically SIGKILL the pinned dedicated pgroup (and cgroup if any)
        // BEFORE scanning `/proc`. Because `root_pid` is still an unreaped
        // zombie, its PGID is pinned (cannot be recycled), zombie `root_pid`
        // ignores SIGKILL (preserving its exit status), and Linux
        // `tasklist_lock` closes the PID-wraparound double-fork race
        // (`C -> fork(G < C) -> C exits`) against an ascending `/proc` scan.
        self.signal_dedicated_pgroup();
        if let Some(cg) = &self.cgroup_dir {
            let _ = std::fs::write(cg.join("cgroup.kill"), b"1");
        }
        let survivors = self.collect_surviving_pids();
        if survivors.is_empty() {
            return 0;
        }
        self.kill_and_settle_pinned()
    }

    fn settle_survivors(&mut self, settle_deadline: Instant) -> u32 {
        loop {
            let survivors = self.collect_surviving_pids();
            let now = Instant::now();
            if survivors.is_empty() || now >= settle_deadline {
                return u32::try_from(survivors.len()).unwrap_or(u32::MAX);
            }
            if let Some(cg) = &self.cgroup_dir {
                let _ = std::fs::write(cg.join("cgroup.kill"), b"1");
            }
            self.signal_dedicated_pgroup();
            if !self.root_state.is_root_exited() && survivors.contains(&self.child.id()) {
                let _ = self.child.kill();
            }
            self.signal_seen_pids();
            let sleep_for =
                Duration::from_millis(10).min(settle_deadline.saturating_duration_since(now));
            std::thread::sleep(sleep_for);
        }
    }

    fn terminate_tree(&mut self) -> u32 {
        let surviving = self.kill_and_settle_pinned();
        match self.root_state {
            RootChildState::ExitedUnreaped => {
                let _ = self.reap_pinned_child();
            }
            RootChildState::Running => {
                let reaped = match self.child.try_wait() {
                    Ok(Some(_)) => true,
                    Ok(None) => false,
                    Err(err) => err.raw_os_error() == Some(libc::ECHILD),
                };
                if reaped {
                    self.root_state = RootChildState::Reaped;
                    self.seen_pids.remove(&self.child.id());
                    self.has_dedicated_pgroup = false;
                }
            }
            RootChildState::Reaped => {
                if surviving == 0 {
                    self.has_dedicated_pgroup = false;
                }
            }
        }
        surviving
    }

    fn collect_surviving_pids(&mut self) -> BTreeSet<u32> {
        let mut survivors = BTreeSet::new();
        let root_pid = self.child.id();
        self.prune_seen_pids();
        survivors.extend(self.seen_pids.keys().copied());

        if !self.root_state.is_root_exited() && is_pid_alive_not_zombie(root_pid) {
            survivors.insert(root_pid);
        }

        let mut discovered = self
            .cgroup_dir
            .as_deref()
            .map(read_cgroup_pids)
            .unwrap_or_default();
        if !self.root_state.is_root_exited() {
            discovered.extend(collect_proc_descendants(root_pid));
        }
        discovered.extend(self.collect_live_pgroup_members());

        for pid in discovered {
            if pid == root_pid || survivors.contains(&pid) {
                continue;
            }
            if self.record_seen_pid(pid) {
                survivors.insert(pid);
            }
        }
        survivors
    }
}

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        if !self.root_state.is_reaped() {
            let _ = self.terminate_tree();
        }
        if let Some(dir) = self.owned_cgroup_dir.take() {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChildExitPoll {
    Running,
    ExitedUnreaped,
    NoChild,
}

#[expect(
    unsafe_code,
    reason = "non-blocking process-exit poll without reaping requires libc::waitid(P_PID, WEXITED | WNOWAIT | WNOHANG) (STYLE.md)"
)]
fn poll_child_exited_unreaped(root_pid: u32) -> Result<ChildExitPoll, std::io::Error> {
    let id = libc::id_t::from(root_pid);
    loop {
        // SAFETY: zeroed `siginfo_t` is valid for `waitid` output and zeroes
        // `si_pid` so POSIX/Linux `WNOHANG` no-event (`si_pid == 0`) is
        // distinguishable from a waitable exited child when `waitid` returns 0.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `WEXITED | WNOWAIT | WNOHANG` polls whether `root_pid` has
        // exited without blocking or reaping it, writing exit info into `info`.
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                id,
                &raw mut info,
                libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
            )
        };
        if rc == 0 {
            // SAFETY: `info` was zero-initialized before `waitid` and populated
            // by the kernel on `rc == 0`; `si_pid()` is valid for both zeroed
            // `WNOHANG` no-event and `SIGCHLD` waitable-child results.
            let si_pid = unsafe { info.si_pid() };
            return Ok(if si_pid != 0 {
                ChildExitPoll::ExitedUnreaped
            } else {
                ChildExitPoll::Running
            });
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if err.raw_os_error() == Some(libc::ECHILD) {
            return Ok(ChildExitPoll::NoChild);
        }
        return Err(err);
    }
}

#[expect(
    unsafe_code,
    reason = "blocking process-exit wait without reaping requires libc::waitid(P_PID, WEXITED | WNOWAIT) (STYLE.md)"
)]
fn wait_for_child_blocking(root_pid: u32) -> Result<Instant, std::io::Error> {
    let id = libc::id_t::from(root_pid);
    loop {
        // SAFETY: zeroed `siginfo_t` is valid for `waitid` output.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `WNOWAIT` blocks until `root_pid` exits without reaping it so
        // the parent reads final cgroup/proc counters before calling `child.wait()`.
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                id,
                &raw mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if rc == 0 {
            return Ok(Instant::now());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

struct ContainedLaunch {
    child: Child,
    cgroup_dir: Option<PathBuf>,
    owned_cgroup_dir: Option<PathBuf>,
    use_systemd_scope: bool,
    has_dedicated_pgroup: bool,
}

fn launch_contained_child(
    spec: &CommandSpec,
    leaf_name: &str,
    unit_name: &str,
) -> Result<ContainedLaunch, HostError> {
    if let Some((dir, procs_file)) = try_create_persistent_cgroup(spec, leaf_name) {
        return match spawn_in_persistent_cgroup(spec, procs_file) {
            Ok(child) => Ok(ContainedLaunch {
                child,
                cgroup_dir: Some(dir.clone()),
                owned_cgroup_dir: Some(dir),
                use_systemd_scope: false,
                has_dedicated_pgroup: true,
            }),
            Err(err) => {
                let _ = std::fs::remove_dir(&dir);
                Err(err)
            }
        };
    }
    let use_systemd_scope = matches!(probe_cgroup_v2(), OptionalCapabilityState::Available { .. });
    if !use_systemd_scope && !spec.pinned_cores.is_empty() {
        return Err(HostError::UnsupportedOnOs {
            capability: "core pinning (AllowedCPUs)".to_owned(),
            os: "linux".to_owned(),
            detail: "rootless cgroup v2 scope is unavailable, so hard core pinning cannot be enforced; enable user cgroup v2 delegation or run without pinned cores".to_owned(),
        });
    }
    let child = if use_systemd_scope {
        spawn_in_systemd_scope(spec, unit_name)?
    } else {
        spawn_in_process_group(spec)?
    };
    Ok(ContainedLaunch {
        child,
        cgroup_dir: None,
        owned_cgroup_dir: None,
        use_systemd_scope,
        has_dedicated_pgroup: true,
    })
}

pub(super) fn run_in_rootless_cgroup(
    spec: &CommandSpec,
    psi_state: &MidBlockPsiStateLock,
) -> Result<WorkloadRun, HostError> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let leaf_name = format!("goodfetch-bench-{}-{stamp}", std::process::id());
    let unit_name = format!("{leaf_name}.scope");
    let launch = launch_contained_child(spec, &leaf_name, &unit_name)?;

    let started = Instant::now();
    let root_pid = launch.child.id();
    let mut guard = ScopeGuard {
        child: launch.child,
        cgroup_dir: launch.cgroup_dir,
        owned_cgroup_dir: launch.owned_cgroup_dir,
        use_systemd_scope: launch.use_systemd_scope,
        has_dedicated_pgroup: launch.has_dedicated_pgroup,
        unit_name,
        seen_pids: BTreeMap::new(),
        root_state: RootChildState::Running,
    };

    let deadline = started + spec.timeout;
    let sample_interval = spec
        .sample_interval
        .clamp(Duration::from_millis(5), Duration::from_millis(250));
    let mut last_tick = started;
    let mut last_psi_refresh = started;
    let mut acc = SampleAccumulator {
        root_pid,
        has_cgroup: guard.cgroup_dir.is_some(),
        ..SampleAccumulator::default()
    };

    // Decouple wall-clock exit detection (blocking `waitid(WNOWAIT)` on a
    // dedicated waiter thread) from the periodic memory-sampler loop so
    // sub-25ms workloads are never quantized to `sample_interval` (#4697).
    let (wait_tx, wait_rx) = mpsc::sync_channel::<Result<Instant, std::io::Error>>(1);
    let mut wait_result: Option<Result<Instant, std::io::Error>> = None;
    let mut timed_out = false;

    std::thread::scope(|scope| {
        scope.spawn(move || {
            let _ = wait_tx.send(wait_for_child_blocking(root_pid));
        });

        loop {
            guard.refresh_scope_cgroup();
            let now = Instant::now();
            let dt = now.saturating_duration_since(last_tick).as_secs_f64();
            last_tick = now;
            sample_linux_tree(&mut guard, dt, &mut acc);
            if now.saturating_duration_since(last_psi_refresh) >= BASELINE_ADVANCE_MIN_INTERVAL {
                last_psi_refresh = now;
                acc.conmon_containers.flush_exited(|dir, cpu, io| {
                    record_sut_scope_completion(
                        psi_state,
                        Some(dir),
                        guard.use_systemd_scope,
                        cpu,
                        io,
                    );
                });
                refresh_sliding_psi_snapshot(psi_state);
            }

            let now = Instant::now();
            if now >= deadline {
                timed_out = true;
                guard.send_kill_signals();
                break;
            }
            let sleep_for = sample_interval.min(deadline.saturating_duration_since(now));
            match wait_rx.recv_timeout(sleep_for) {
                Ok(res) => {
                    wait_result = Some(res);
                    break;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    });

    finalize_linux_run(
        &mut guard,
        &mut acc,
        started,
        timed_out,
        wait_result,
        psi_state,
    )
}

fn finalize_linux_run(
    guard: &mut ScopeGuard,
    acc: &mut SampleAccumulator,
    started: Instant,
    timed_out: bool,
    wait_result: Option<Result<Instant, std::io::Error>>,
    psi_state: &MidBlockPsiStateLock,
) -> Result<WorkloadRun, HostError> {
    // Retry scope discovery right before reaping (`waitid(WNOWAIT)` keeps
    // `/proc/<root_pid>/cgroup` readable even for fast `<25ms` runs).
    guard.refresh_scope_cgroup();

    if timed_out {
        let surviving_children = guard.terminate_tree();
        read_final_cgroup_counters(guard, acc);
        let wall_seconds = started.elapsed().as_secs_f64();
        record_sut_scope_completion(
            psi_state,
            guard.cgroup_dir.as_deref(),
            guard.use_systemd_scope,
            acc.max_cgroup_cpu_psi_total,
            acc.max_cgroup_io_psi_total,
        );
        acc.conmon_containers.drain_all(|dir, cpu, io| {
            record_sut_scope_completion(psi_state, Some(dir), guard.use_systemd_scope, cpu, io);
        });
        return Ok(WorkloadRun {
            termination: RunTermination::TimedOut,
            usage: std::mem::take(acc).into_usage(wall_seconds),
            surviving_children,
        });
    }

    let finished_at = match wait_result {
        Some(Ok(ts)) => {
            guard.mark_exited_unreaped();
            ts
        }
        Some(Err(source)) => {
            return Err(HostError::Io {
                context: "waiting for workload exit status via waitid".to_owned(),
                source,
            });
        }
        None => {
            guard.wait_until_root_exited_unreaped(Instant::now() + SETTLE_TIMEOUT);
            Instant::now()
        }
    };

    let root_pid = acc.root_pid;
    if let Ok(raw) = std::fs::read_to_string(format!("/proc/{root_pid}/stat"))
        && let Some(ticks) = parse_proc_pid_stat_cpu_ticks(&raw)
    {
        acc.per_pid_cpu
            .entry(root_pid)
            .and_modify(|prev| {
                prev.utime = prev.utime.max(ticks.utime);
                prev.stime = prev.stime.max(ticks.stime);
                prev.cutime = prev.cutime.max(ticks.cutime);
                prev.cstime = prev.cstime.max(ticks.cstime);
            })
            .or_insert(ticks);
    }
    read_final_cgroup_counters(guard, acc);

    // Pin `root_pid` as an unreaped zombie throughout pgroup/cgroup orphan
    // teardown before reaping it so the kernel cannot recycle `root_pid`.
    let surviving_children = guard.cleanup_after_root_exit_pinned();

    let status = guard.reap_pinned_child().map_err(|source| HostError::Io {
        context: "reaping exited workload child".to_owned(),
        source,
    })?;
    read_final_cgroup_counters(guard, acc);
    let wall_seconds = finished_at.saturating_duration_since(started).as_secs_f64();
    record_sut_scope_completion(
        psi_state,
        guard.cgroup_dir.as_deref(),
        guard.use_systemd_scope,
        acc.max_cgroup_cpu_psi_total,
        acc.max_cgroup_io_psi_total,
    );
    acc.conmon_containers.drain_all(|dir, cpu, io| {
        record_sut_scope_completion(psi_state, Some(dir), guard.use_systemd_scope, cpu, io);
    });
    Ok(WorkloadRun {
        termination: RunTermination::Exited {
            code: status.code(),
        },
        usage: std::mem::take(acc).into_usage(wall_seconds),
        surviving_children,
    })
}

fn read_final_cgroup_counters(guard: &ScopeGuard, acc: &mut SampleAccumulator) {
    if let Some(cg) = &guard.cgroup_dir {
        acc.has_cgroup = true;
        if let Ok(raw) = std::fs::read_to_string(cg.join("cpu.stat")) {
            let parsed = parse_cpu_stat(&raw);
            acc.saw_cgroup_cpu = true;
            if parsed.usage_usec >= acc.cpu_stat.usage_usec {
                acc.cpu_stat = parsed;
            }
        }
        if let Ok(raw) = std::fs::read_to_string(cg.join("memory.peak"))
            && let Ok(peak) = raw.trim().parse::<u64>()
        {
            acc.cgroup_peak_bytes = Some(acc.cgroup_peak_bytes.map_or(peak, |p| p.max(peak)));
            acc.peak_memory_bytes = Some(acc.peak_memory_bytes.map_or(peak, |p| p.max(peak)));
        }
        if let Ok(raw) = std::fs::read_to_string(cg.join("cpu.pressure"))
            && let Some(m) = parse_psi_some_metrics(&raw)
        {
            acc.max_cgroup_cpu_psi_total = acc.max_cgroup_cpu_psi_total.max(m.total_usec);
        }
        if let Ok(raw) = std::fs::read_to_string(cg.join("io.pressure"))
            && let Some(m) = parse_psi_some_metrics(&raw)
        {
            acc.max_cgroup_io_psi_total = acc.max_cgroup_io_psi_total.max(m.total_usec);
        }
    }
    acc.conmon_containers.sample_totals();
}

fn sample_linux_tree(guard: &mut ScopeGuard, dt: f64, acc: &mut SampleAccumulator) {
    let pids: Vec<u32> = if let Some(cg) = &guard.cgroup_dir {
        acc.has_cgroup = true;
        if let Ok(raw) = std::fs::read_to_string(cg.join("memory.current"))
            && let Ok(current) = raw.trim().parse::<u64>()
        {
            acc.cgroup_working_set_bytes = Some(
                acc.cgroup_working_set_bytes
                    .map_or(current, |prev| prev.max(current)),
            );
            acc.peak_memory_bytes = Some(acc.peak_memory_bytes.map_or(current, |p| p.max(current)));
            acc.ram_gb_seconds += accumulate_ram_gb_seconds(current, dt);
            acc.memory_samples = acc.memory_samples.saturating_add(1);
        }
        let cg_pids = read_cgroup_pids(cg);
        acc.conmon_containers.track_pids(cg, &cg_pids);
        read_final_cgroup_counters(guard, acc);
        for &pid in &cg_pids {
            let _ = guard.record_seen_pid(pid);
        }
        cg_pids
    } else {
        let tree = collect_proc_descendants(guard.child.id());
        for &pid in &tree {
            let _ = guard.record_seen_pid(pid);
        }
        tree
    };

    let proc_count = u32::try_from(pids.len()).unwrap_or(u32::MAX);
    acc.max_processes = acc.max_processes.max(proc_count);

    for &pid in &pids {
        if let Ok(raw) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some(ticks) = parse_proc_pid_stat_cpu_ticks(&raw)
        {
            acc.per_pid_cpu
                .entry(pid)
                .and_modify(|prev| {
                    prev.utime = prev.utime.max(ticks.utime);
                    prev.stime = prev.stime.max(ticks.stime);
                    prev.cutime = prev.cutime.max(ticks.cutime);
                    prev.cstime = prev.cstime.max(ticks.cstime);
                })
                .or_insert(ticks);
        }
    }

    let mut total_pss = 0u64;
    let mut unique_set_total = 0u64;
    let mut total_anon = 0u64;
    let mut saw_any = false;
    let mut denied_in_sample = 0usize;
    for pid in &pids {
        match std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
            Ok(raw) => {
                let sample = parse_smaps_rollup(&raw);
                if let Some(pss) = sample.sum_pss_bytes.copied_value() {
                    total_pss = total_pss.saturating_add(pss);
                    saw_any = true;
                }
                if let Some(uss) = sample.sum_uss_bytes.copied_value() {
                    unique_set_total = unique_set_total.saturating_add(uss);
                }
                if let Some(anon) = sample.rss_anon_bytes.copied_value() {
                    total_anon = total_anon.saturating_add(anon);
                }
            }
            Err(err) => {
                if err.kind() == std::io::ErrorKind::PermissionDenied {
                    acc.smaps_denied = true;
                    denied_in_sample += 1;
                }
            }
        }
    }
    if saw_any {
        if guard.cgroup_dir.is_none() {
            acc.peak_memory_bytes = Some(
                acc.peak_memory_bytes
                    .map_or(total_pss, |p| p.max(total_pss)),
            );
            acc.ram_gb_seconds += accumulate_ram_gb_seconds(total_pss, dt);
            acc.memory_samples = acc.memory_samples.saturating_add(1);
        }
        if total_pss >= acc.peak_pss_bytes.unwrap_or(0) {
            acc.peak_pss_bytes = Some(total_pss);
            acc.peak_uss_bytes = Some(unique_set_total);
            acc.peak_anon_bytes = Some(total_anon);
            acc.smaps_partial_reason = (denied_in_sample > 0)
                .then(|| format!("{denied_in_sample} child process(es) denied smaps_rollup read"));
        }
    }
}

/// Attempts to create a persistent rootless leaf cgroup v2 directory under
/// the current process's delegated cgroup so cold trials run without
/// `systemd-run` wrapper startup latency and counters remain readable after
/// child exit until `ScopeGuard` drops.
fn try_create_persistent_cgroup(spec: &CommandSpec, leaf_name: &str) -> Option<(PathBuf, File)> {
    let raw = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let rel = parse_cgroup_v2_path(&raw)?;
    let parent = PathBuf::from(format!("/sys/fs/cgroup{rel}"));
    let subtree = std::fs::read_to_string(parent.join("cgroup.subtree_control")).ok()?;
    let has_cpu = subtree.split_whitespace().any(|c| c == "cpu");
    let has_memory = subtree.split_whitespace().any(|c| c == "memory");
    let has_cpuset = subtree.split_whitespace().any(|c| c == "cpuset");
    if !has_cpu || !has_memory {
        return None;
    }
    if !spec.pinned_cores.is_empty() && !has_cpuset {
        return None;
    }
    let leaf = parent.join(leaf_name);
    std::fs::create_dir(&leaf).ok()?;
    if !spec.pinned_cores.is_empty() {
        let cpus = format_allowed_cpus(&spec.pinned_cores);
        if std::fs::write(leaf.join("cpuset.cpus"), cpus.as_bytes()).is_err() {
            let _ = std::fs::remove_dir(&leaf);
            return None;
        }
    }
    if let Ok(procs_file) = OpenOptions::new()
        .write(true)
        .open(leaf.join("cgroup.procs"))
    {
        Some((leaf, procs_file))
    } else {
        let _ = std::fs::remove_dir(&leaf);
        None
    }
}

#[expect(
    unsafe_code,
    reason = "placing a child directly into a persistent leaf cgroup v2 and dedicated process group requires setpgid and write(cgroup.procs) in pre_exec (STYLE.md)"
)]
fn spawn_in_persistent_cgroup(spec: &CommandSpec, procs_file: File) -> Result<Child, HostError> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::process::CommandExt as _;

    let procs_fd = procs_file.as_raw_fd();
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args);
    if let Some(cwd) = &spec.cwd {
        cmd.current_dir(cwd);
    }
    cmd.envs(&spec.env);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: `setpgid(0, 0)` and `write(procs_fd, "0\n", 2)` are both
    // async-signal-safe POSIX syscalls; `procs_file` stays open across `spawn`.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let self_pid = b"0\n";
            let written = libc::write(
                procs_fd,
                self_pid.as_ptr().cast::<libc::c_void>(),
                self_pid.len(),
            );
            if written < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().map_err(|source| HostError::Io {
        context: format!("spawning `{}` in persistent cgroup", spec.program.display()),
        source,
    })?;
    drop(procs_file);
    Ok(child)
}

fn spawn_in_systemd_scope(spec: &CommandSpec, unit_name: &str) -> Result<Child, HostError> {
    let mut cmd = Command::new("systemd-run");
    cmd.args([
        "--user",
        "--scope",
        "--quiet",
        &format!("--unit={unit_name}"),
        "-p",
        "MemoryAccounting=yes",
    ]);
    if !spec.pinned_cores.is_empty() {
        cmd.args([
            "-p",
            &format!("AllowedCPUs={}", format_allowed_cpus(&spec.pinned_cores)),
        ]);
    }
    cmd.arg("--").arg(&spec.program).args(&spec.args);
    if let Some(cwd) = &spec.cwd {
        cmd.current_dir(cwd);
    }
    cmd.envs(&spec.env);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    isolate_process_group(&mut cmd);
    cmd.spawn().map_err(|source| HostError::Io {
        context: format!(
            "spawning `{}` in rootless cgroup v2 scope `{unit_name}`",
            spec.program.display()
        ),
        source,
    })
}

fn spawn_in_process_group(spec: &CommandSpec) -> Result<Child, HostError> {
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args);
    if let Some(cwd) = &spec.cwd {
        cmd.current_dir(cwd);
    }
    cmd.envs(&spec.env);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    isolate_process_group(&mut cmd);
    cmd.spawn().map_err(|source| HostError::Io {
        context: format!("spawning `{}`", spec.program.display()),
        source,
    })
}

pub(crate) fn read_cgroup_cpu_stat(cg: &Path) -> Option<CgroupCpuStat> {
    std::fs::read_to_string(cg.join("cpu.stat"))
        .ok()
        .map(|raw| parse_cpu_stat(&raw))
}

pub(crate) fn read_cgroup_working_set_bytes(cg: &Path) -> Option<u64> {
    let current = std::fs::read_to_string(cg.join("memory.current"))
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?;
    let inactive_file = std::fs::read_to_string(cg.join("memory.stat"))
        .ok()
        .and_then(|raw| parse_cgroup_memory_stat_inactive_file(&raw));
    Some(compute_cgroup_working_set_bytes(current, inactive_file))
}

pub(crate) fn read_cgroup_memory_peak_bytes(cg: &Path) -> Option<u64> {
    std::fs::read_to_string(cg.join("memory.peak"))
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

pub(crate) fn kill_cgroup_unit(cg: &Path) {
    let _ = std::fs::write(cg.join("cgroup.kill"), b"1");
    for pid in read_cgroup_pids(cg) {
        send_sigkill(pid);
    }
}

pub(crate) fn sample_pids_smaps(pids: &[u32]) -> LinuxSmapsAggregate {
    let mut agg = LinuxSmapsAggregate::default();
    for &pid in pids {
        match std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
            Ok(raw) => {
                let sample = parse_smaps_rollup(&raw);
                if let Some(pss) = sample.sum_pss_bytes.copied_value() {
                    agg.total_pss_bytes = agg.total_pss_bytes.saturating_add(pss);
                    agg.saw_any = true;
                }
                if let Some(uss) = sample.sum_uss_bytes.copied_value() {
                    agg.total_uss_bytes = agg.total_uss_bytes.saturating_add(uss);
                }
                if let Some(anon) = sample.rss_anon_bytes.copied_value() {
                    agg.total_anon_bytes = agg.total_anon_bytes.saturating_add(anon);
                }
            }
            Err(err) => {
                if err.kind() == std::io::ErrorKind::PermissionDenied {
                    agg.denied_count += 1;
                }
            }
        }
    }
    agg
}

pub(crate) fn sample_pids_cpu_ticks(pids: &[u32]) -> BTreeMap<u32, ProcPidCpuTicks> {
    let mut out = BTreeMap::new();
    for &pid in pids {
        if let Ok(raw) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some(ticks) = parse_proc_pid_stat_cpu_ticks(&raw)
        {
            out.insert(pid, ticks);
        }
    }
    out
}

#[expect(
    clippy::cast_precision_loss,
    reason = "clock tick deltas convert cleanly to CPU seconds as f64"
)]
pub(crate) fn proc_ticks_delta_to_cpu_usage(
    before: &BTreeMap<u32, ProcPidCpuTicks>,
    after: &BTreeMap<u32, ProcPidCpuTicks>,
    root_pid: u32,
) -> CpuUsage {
    let ticks_per_sec = accounting_ticks_per_second();
    let mut sum_user = 0u64;
    let mut sum_sys = 0u64;
    for (&pid, &aft) in after {
        let bef = before.get(&pid).copied().unwrap_or_default();
        sum_user = sum_user.saturating_add(aft.utime.saturating_sub(bef.utime));
        sum_sys = sum_sys.saturating_add(aft.stime.saturating_sub(bef.stime));
    }
    let bef_root = before.get(&root_pid).copied().unwrap_or_default();
    let aft_root = after.get(&root_pid).copied().unwrap_or_default();
    let root_user = aft_root
        .utime
        .saturating_add(aft_root.cutime)
        .saturating_sub(bef_root.utime.saturating_add(bef_root.cutime));
    let root_sys = aft_root
        .stime
        .saturating_add(aft_root.cstime)
        .saturating_sub(bef_root.stime.saturating_add(bef_root.cstime));
    CpuUsage {
        user_seconds: sum_user.max(root_user) as f64 / ticks_per_sec,
        system_seconds: sum_sys.max(root_sys) as f64 / ticks_per_sec,
    }
}

pub(crate) fn discover_scope_cgroup(pid: u32, unit_name: &str) -> Option<PathBuf> {
    if let Ok(raw) = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
        && let Some(rel) = parse_cgroup_v2_path(&raw)
        && rel.ends_with(unit_name)
    {
        let full = PathBuf::from(format!("/sys/fs/cgroup{rel}"));
        if full.is_dir() {
            return Some(full);
        }
    }
    None
}

pub(crate) fn read_cgroup_pids(cg: &Path) -> Vec<u32> {
    std::fs::read_to_string(cg.join("cgroup.procs"))
        .ok()
        .map(|raw| {
            raw.lines()
                .filter_map(|line| line.trim().parse::<u32>().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Parses `(state, pgrp)` from `/proc/<pid>/stat`, handling process names
/// containing whitespace or parentheses via the last `)`.
fn parse_proc_stat_state_and_pgrp(stat: &str) -> Option<(char, u32)> {
    let (_, rest) = stat.rsplit_once(')')?;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let _ppid = fields.next()?;
    let pgrp = fields.next()?.parse::<u32>().ok()?;
    Some((state, pgrp))
}

/// Scans `proc_root` (typically `/proc`) for non-zombie processes belonging to
/// process group `target_pgrp`.
fn collect_proc_pgroup_in_root(proc_root: &Path, target_pgrp: u32) -> Vec<u32> {
    if target_pgrp <= 1 {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let stat_path = entry.path().join("stat");
        if let Ok(raw) = std::fs::read_to_string(stat_path)
            && let Some((state, pgrp)) = parse_proc_stat_state_and_pgrp(&raw)
            && pgrp == target_pgrp
            && state != 'Z'
        {
            out.push(pid);
        }
    }
    out
}

#[expect(
    unsafe_code,
    reason = "fast zero-signal process-group liveness check requires libc::killpg(pgid, 0) (STYLE.md)"
)]
fn is_pgroup_alive(pgid: u32) -> bool {
    let Some(raw) = workload_pid(pgid) else {
        return false;
    };
    // SAFETY: `workload_pid` guarantees `raw > 1`, and signal 0 checks
    // existence of any process in group `raw` without delivering a signal.
    let rc = unsafe { libc::killpg(raw, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[expect(
    unsafe_code,
    reason = "atomic SIGKILL to dedicated process group with ESRCH detection requires libc::killpg (STYLE.md)"
)]
fn try_send_sigkill_pgroup(pgid: u32) -> bool {
    let Some(raw) = workload_pid(pgid) else {
        return false;
    };
    // SAFETY: `workload_pid` guarantees `raw > 1`, so `killpg` targets only
    // the dedicated workload process group and never the caller's group.
    let rc = unsafe { libc::killpg(raw, libc::SIGKILL) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

pub(crate) fn collect_proc_descendants(root: u32) -> Vec<u32> {
    collect_proc_children_in_root(Path::new("/proc"), root)
        .into_iter()
        .filter(|&pid| is_pid_alive_not_zombie(pid))
        .collect()
}

pub(crate) fn is_pid_alive_not_zombie(pid: u32) -> bool {
    is_pid_alive(pid)
        && !std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| is_zombie(&stat))
}

fn live_pid_start_time(pid: u32) -> Option<u64> {
    if !is_pid_alive(pid) {
        return None;
    }
    let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    if is_zombie(&raw) {
        return None;
    }
    parse_linux_proc_stat_start_time(&raw)
}

pub(super) fn probe_cgroup_v2() -> OptionalCapabilityState {
    if !Path::new("/sys/fs/cgroup/cgroup.controllers").is_file() {
        return OptionalCapabilityState::Unavailable {
            reason: "cgroup v2 unified hierarchy not mounted".to_owned(),
        };
    }
    match Command::new("systemd-run")
        .args([
            "--user",
            "--scope",
            "--quiet",
            "-p",
            "MemoryAccounting=yes",
            "--",
            "true",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(status) if status.success() => OptionalCapabilityState::Available {
            detail: "rootless systemd-run user scope".to_owned(),
        },
        Ok(status) => OptionalCapabilityState::Unavailable {
            reason: format!("systemd-run --user --scope exited {status}"),
        },
        Err(err) => OptionalCapabilityState::Unavailable {
            reason: format!("systemd-run unavailable: {err}"),
        },
    }
}

// Pre-exec pinning rejects invalid cores. The explicitly partial
// dev-isolated fallback applies the representable subset after spawn.
#[derive(Clone, Copy)]
enum Affinity {
    Required,
    BestEffort,
}

#[expect(
    unsafe_code,
    reason = "initialize the native Linux CPU bitset after checking libc's bitset bounds (STYLE.md)"
)]
fn affinity_set(pinned_cores: &[u32], policy: Affinity) -> std::io::Result<libc::cpu_set_t> {
    // SAFETY: Linux cpu_set_t is an integer bitset. All-zero bits
    // represent a valid empty set.
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    let max_cpus = usize::try_from(libc::CPU_SETSIZE).unwrap_or(0);
    for &core in pinned_cores {
        let Some(idx) = usize::try_from(core).ok().filter(|&idx| idx < max_cpus) else {
            if matches!(policy, Affinity::BestEffort) {
                continue;
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("core index {core} exceeds Linux CPU_SETSIZE ({max_cpus})"),
            ));
        };
        // SAFETY: the initialized set is exclusively borrowed and the
        // index is strictly below this target's CPU_SETSIZE.
        unsafe { libc::CPU_SET(idx, &mut set) };
    }
    Ok(set)
}

#[expect(
    unsafe_code,
    reason = "Linux sched_setaffinity requires a native CPU bitset (STYLE.md)"
)]
fn set_affinity(pid: libc::pid_t, set: &libc::cpu_set_t) -> std::io::Result<()> {
    // SAFETY: the initialized mask stays readable for exactly the
    // supplied byte count. The kernel copies it during this call.
    if unsafe { libc::sched_setaffinity(pid, std::mem::size_of_val(set), set) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn apply_warm_child_affinity(pid: u32, pinned_cores: &[u32]) {
    if let Some(raw_pid) = workload_pid(pid)
        && let Ok(set) = affinity_set(pinned_cores, Affinity::BestEffort)
    {
        let _ = set_affinity(raw_pid, &set);
    }
}

/// Applies hard Linux CPU affinity (`sched_setaffinity`) to `cmd` via
/// `CommandExt::pre_exec` so the spawned child and all of its worker
/// threads execute strictly on `pinned_cores`.
///
/// # Errors
///
/// Returns an `InvalidInput` I/O error if any core index exceeds `CPU_SETSIZE`.
#[expect(
    unsafe_code,
    reason = "hard Linux CPU affinity for spawned benchmark processes requires libc::sched_setaffinity in pre_exec (STYLE.md)"
)]
pub fn apply_linux_core_affinity_pre_exec(
    cmd: &mut Command,
    pinned_cores: &[u32],
) -> Result<(), std::io::Error> {
    use std::os::unix::process::CommandExt as _;

    if pinned_cores.is_empty() {
        return Ok(());
    }

    let set = affinity_set(pinned_cores, Affinity::Required)?;
    // SAFETY: the closure owns its initialized mask. Between fork and
    // exec it only asks the kernel to pin the child itself (PID 0)
    // and reads errno on failure.
    unsafe { cmd.pre_exec(move || set_affinity(0, &set)) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PageCacheMode;

    fn wait_for_pid_file(path: &Path) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(raw) = std::fs::read_to_string(path)
                && raw.ends_with('\n')
                && let Ok(pid) = raw.trim().parse::<u32>()
            {
                return pid;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for PID file `{}`", path.display());
    }

    fn sh_spec(script: &str, pid_file: &Path) -> CommandSpec {
        CommandSpec {
            program: PathBuf::from("/bin/sh"),
            args: vec![
                "-c".to_owned(),
                script.to_owned(),
                "sh".to_owned(),
                pid_file.to_string_lossy().into_owned(),
            ],
            cwd: None,
            env: BTreeMap::new(),
            timeout: Duration::from_secs(5),
            page_cache: PageCacheMode::Unchanged,
            pinned_cores: Vec::new(),
            sample_interval: Duration::from_millis(20),
        }
    }

    #[test]
    fn collects_non_zombie_pgroup_members_from_proc_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (pid, stat) in [
            ("100", "100 (parent) S 1 100 100 0 -1 0\n"),
            ("101", "101 (child (worker) 1) R 100 100 100 0 -1 0\n"),
            ("102", "102 (exited) Z 100 100 100 0 -1 0\n"),
            ("103", "103 (other-pgroup) S 100 103 100 0 -1 0\n"),
            ("104", "malformed stat line\n"),
        ] {
            let pdir = dir.path().join(pid);
            std::fs::create_dir_all(&pdir).expect("mkdir pid");
            std::fs::write(pdir.join("stat"), stat).expect("write stat");
        }
        std::fs::create_dir_all(dir.path().join("non_numeric")).expect("mkdir non_numeric");

        let mut members = collect_proc_pgroup_in_root(dir.path(), 100);
        members.sort_unstable();
        assert_eq!(members, vec![100, 101]);
        assert_eq!(collect_proc_pgroup_in_root(dir.path(), 0), [] as [u32; 0]);
        assert_eq!(collect_proc_pgroup_in_root(dir.path(), 1), [] as [u32; 0]);
    }

    #[test]
    fn process_group_terminate_tree_tracks_and_settles_unseen_descendant() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("unseen-child.pid");
        let spec = sh_spec("sleep 30 & echo $! > \"$1\"; wait", &pid_file);
        let child = spawn_in_process_group(&spec).expect("spawn in process group");
        let root_pid = child.id();

        let child_pid = wait_for_pid_file(&pid_file);
        assert!(
            is_pid_alive_not_zombie(child_pid),
            "spawned child PID {child_pid} must be alive before terminate_tree"
        );

        // Deliberately omit `child_pid` from `seen_pids` to reproduce a child
        // spawned after the last 20ms `sample_linux_tree` tick.
        let mut guard = ScopeGuard {
            child,
            cgroup_dir: None,
            owned_cgroup_dir: None,
            use_systemd_scope: false,
            has_dedicated_pgroup: true,
            unit_name: String::new(),
            seen_pids: BTreeMap::new(),
            root_state: RootChildState::Running,
        };

        let survivors = guard.terminate_tree();
        assert_eq!(survivors, 0, "terminate_tree must settle to 0 survivors");
        assert_eq!(
            guard.root_state,
            RootChildState::Reaped,
            "terminate_tree must reap root_pid after settlement"
        );
        assert!(
            !guard.has_dedicated_pgroup,
            "terminate_tree must latch has_dedicated_pgroup false after reaping"
        );
        assert!(
            !guard.seen_pids.contains_key(&child_pid),
            "terminate_tree must prune dead descendant PID {child_pid} once settled (pgroup {root_pid})"
        );
        assert!(
            !is_pid_alive_not_zombie(child_pid),
            "descendant PID {child_pid} must be fully dead or zombie before terminate_tree returns"
        );
    }

    #[test]
    fn process_group_reaped_root_still_detects_and_kills_reparented_pgroup_orphan() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("reparented-orphan.pid");
        let spec = sh_spec("sleep 30 & echo $! > \"$1\"", &pid_file);
        let mut child = spawn_in_process_group(&spec).expect("spawn in process group");
        let root_pid = child.id();

        let orphan_pid = wait_for_pid_file(&pid_file);
        let _ = child.wait().expect("reap exited parent shell");
        assert!(
            is_pid_alive_not_zombie(orphan_pid),
            "reparented orphan PID {orphan_pid} must still be alive after parent exits"
        );

        let mut guard = ScopeGuard {
            child,
            cgroup_dir: None,
            owned_cgroup_dir: None,
            use_systemd_scope: false,
            has_dedicated_pgroup: true,
            unit_name: String::new(),
            seen_pids: BTreeMap::new(),
            root_state: RootChildState::Reaped,
        };

        let detected = guard.collect_surviving_pids().len();
        let survivors = guard.terminate_tree();
        assert!(
            detected >= 1,
            "collect_surviving_pids must detect reparented orphan PID {orphan_pid} in pgroup {root_pid}"
        );
        assert_eq!(survivors, 0, "terminate_tree must settle to 0 survivors");
        assert!(
            !guard.has_dedicated_pgroup,
            "has_dedicated_pgroup must latch false once reaped pgroup reaches ESRCH"
        );
        assert!(
            !is_pid_alive_not_zombie(orphan_pid),
            "reparented orphan PID {orphan_pid} must be dead after terminate_tree"
        );
    }

    #[test]
    fn reaped_pgroup_latches_disabled_on_esrch_while_other_survivor_remains() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dead_pid_file = dir.path().join("dead.pid");
        let dead_spec = sh_spec("echo $$ > \"$1\"", &dead_pid_file);
        let mut dead_child = spawn_in_process_group(&dead_spec).expect("spawn short-lived child");
        let dead_root_pid = dead_child.id();
        let _ = dead_child.wait().expect("reap short-lived child");
        assert!(
            !is_pgroup_alive(dead_root_pid),
            "reaped solo child pgroup {dead_root_pid} must report ESRCH"
        );

        let survivor_pid_file = dir.path().join("other-survivor.pid");
        let survivor_spec = sh_spec("echo $$ > \"$1\"; exec sleep 30", &survivor_pid_file);
        let mut other_survivor =
            spawn_in_process_group(&survivor_spec).expect("spawn separate survivor");
        let other_pid = wait_for_pid_file(&survivor_pid_file);

        let mut guard = ScopeGuard {
            child: dead_child,
            cgroup_dir: None,
            owned_cgroup_dir: None,
            use_systemd_scope: false,
            has_dedicated_pgroup: true,
            unit_name: String::new(),
            seen_pids: BTreeMap::new(),
            root_state: RootChildState::Reaped,
        };
        assert!(
            guard.record_seen_pid(other_pid),
            "live survivor {other_pid} must record its starttime in seen_pids"
        );

        let survivors = guard.collect_surviving_pids();
        assert!(
            survivors.contains(&other_pid),
            "unrelated survivor {other_pid} keeps teardown loop active"
        );
        let latched_disabled = !guard.has_dedicated_pgroup;

        // Always settle and reap the separate survivor even if assertion fails.
        let remaining = guard.terminate_tree();
        let _ = other_survivor.wait();
        assert_eq!(remaining, 0, "separate survivor must settle to 0");
        assert!(
            latched_disabled,
            "has_dedicated_pgroup must latch false on first ESRCH once root_pid is reaped"
        );
        assert!(
            !guard.has_dedicated_pgroup,
            "has_dedicated_pgroup must stay latched false after terminate_tree"
        );

        // Once latched false on a reaped guard, continuing teardown must never
        // probe or signal a live process group at `child.id()` (simulating
        // OS PID/PGID reuse after ESRCH).
        let recycled_pid_file = dir.path().join("recycled-pgroup.pid");
        let recycled_spec = sh_spec("echo $$ > \"$1\"; exec sleep 30", &recycled_pid_file);
        let recycled = spawn_in_process_group(&recycled_spec).expect("spawn live unrelated pgroup");
        let recycled_pid = wait_for_pid_file(&recycled_pid_file);
        assert!(
            is_pgroup_alive(recycled_pid),
            "unrelated pgroup {recycled_pid} must be alive before latched guard runs"
        );

        let mut latched_guard = ScopeGuard {
            child: recycled,
            cgroup_dir: None,
            owned_cgroup_dir: None,
            use_systemd_scope: false,
            has_dedicated_pgroup: false,
            unit_name: String::new(),
            seen_pids: BTreeMap::new(),
            root_state: RootChildState::Reaped,
        };
        let latched_survivors = latched_guard.terminate_tree();
        let still_alive = is_pid_alive_not_zombie(recycled_pid);
        // Clean up the unrelated process explicitly (Drop will not reap it since Reaped).
        let _ = latched_guard.child.kill();
        let _ = latched_guard.child.wait();
        assert_eq!(
            latched_survivors, 0,
            "latched guard must not ingest unrelated pgroup members"
        );
        assert!(
            still_alive,
            "latched guard must never signal recycled pgroup {recycled_pid}"
        );
    }

    #[test]
    fn teardown_pins_root_pid_unreaped_until_pgroup_settles_and_preserves_exit_status() {
        let dir = tempfile::tempdir().expect("tempdir");

        // 1. Timeout/kill teardown: `kill_and_settle_pinned` must keep `root_pid`
        //    as an unreaped zombie until all pgroup descendants settle, and only
        //    `reap_pinned_child` reaps it.
        let kill_pid_file = dir.path().join("pinned-kill-child.pid");
        let kill_spec = sh_spec("sleep 30 & echo $! > \"$1\"; wait", &kill_pid_file);
        let kill_child = spawn_in_process_group(&kill_spec).expect("spawn pgroup parent");
        let kill_root_pid = kill_child.id();
        let kill_child_pid = wait_for_pid_file(&kill_pid_file);

        let mut kill_guard = ScopeGuard {
            child: kill_child,
            cgroup_dir: None,
            owned_cgroup_dir: None,
            use_systemd_scope: false,
            has_dedicated_pgroup: true,
            unit_name: String::new(),
            seen_pids: BTreeMap::new(),
            root_state: RootChildState::Running,
        };

        let survivors = kill_guard.kill_and_settle_pinned();
        assert_eq!(
            survivors, 0,
            "pinned kill/settle must settle to 0 survivors"
        );
        assert!(
            !is_pid_alive_not_zombie(kill_child_pid),
            "pgroup child {kill_child_pid} must be dead after kill_and_settle_pinned"
        );
        assert_eq!(
            kill_guard.root_state,
            RootChildState::ExitedUnreaped,
            "root_pid must remain ExitedUnreaped across pgroup settlement"
        );
        let stat_while_pinned = std::fs::read_to_string(format!("/proc/{kill_root_pid}/stat"))
            .expect("unreaped zombie root_pid must still exist in /proc");
        assert_eq!(
            parse_proc_stat_state_and_pgrp(&stat_while_pinned),
            Some(('Z', kill_root_pid)),
            "root_pid {kill_root_pid} must stay pinned as zombie in its pgroup until reaped"
        );
        let _ = kill_guard
            .reap_pinned_child()
            .expect("reap pinned root_pid after settlement");
        assert_eq!(kill_guard.root_state, RootChildState::Reaped);
        assert!(!kill_guard.has_dedicated_pgroup);
        assert!(
            !is_pid_alive(kill_root_pid),
            "root_pid {kill_root_pid} must be reaped after reap_pinned_child"
        );

        // 2. Clean exit with leaked background orphan: `cleanup_after_root_exit_pinned`
        //    atomically SIGKILLs the pinned pgroup before scanning `/proc` while
        //    leaving zombie `root_pid` unreaped with its original exit code intact.
        let clean_pid_file = dir.path().join("pinned-clean-orphan.pid");
        let clean_spec = sh_spec("sleep 30 & echo $! > \"$1\"; exit 42", &clean_pid_file);
        let clean_child = spawn_in_process_group(&clean_spec).expect("spawn clean-exit parent");
        let clean_root_pid = clean_child.id();
        let clean_orphan_pid = wait_for_pid_file(&clean_pid_file);
        let _ = wait_for_child_blocking(clean_root_pid).expect("waitid(WNOWAIT) for clean exit");

        let mut clean_guard = ScopeGuard {
            child: clean_child,
            cgroup_dir: None,
            owned_cgroup_dir: None,
            use_systemd_scope: false,
            has_dedicated_pgroup: true,
            unit_name: String::new(),
            seen_pids: BTreeMap::new(),
            root_state: RootChildState::Running,
        };
        clean_guard.mark_exited_unreaped();

        let clean_survivors = clean_guard.cleanup_after_root_exit_pinned();
        assert_eq!(
            clean_survivors, 0,
            "clean-exit pinned cleanup must settle orphan to 0 survivors"
        );
        assert!(
            !is_pid_alive_not_zombie(clean_orphan_pid),
            "background orphan {clean_orphan_pid} must be dead after cleanup_after_root_exit_pinned"
        );
        let clean_stat = std::fs::read_to_string(format!("/proc/{clean_root_pid}/stat"))
            .expect("unreaped clean-exit zombie must still exist in /proc");
        assert_eq!(
            parse_proc_stat_state_and_pgrp(&clean_stat),
            Some(('Z', clean_root_pid)),
            "clean-exit root_pid {clean_root_pid} must remain pinned zombie across orphan cleanup"
        );

        let status = clean_guard
            .reap_pinned_child()
            .expect("reap clean-exit root_pid");
        assert_eq!(
            status.code(),
            Some(42),
            "SIGKILL on pinned pgroup must preserve zombie root_pid exit status 42"
        );
        assert_eq!(clean_guard.root_state, RootChildState::Reaped);
        assert!(!clean_guard.has_dedicated_pgroup);
    }

    #[test]
    fn seen_pids_prunes_recycled_pid_with_mismatched_starttime_without_counting_or_signaling() {
        let dir = tempfile::tempdir().expect("tempdir");

        let root_pid_file = dir.path().join("root-done.pid");
        let root_spec = sh_spec("echo $$ > \"$1\"", &root_pid_file);
        let mut root_child = spawn_in_process_group(&root_spec).expect("spawn short-lived root");
        let _ = root_child.wait().expect("reap short-lived root");

        let unrelated_pid_file = dir.path().join("unrelated.pid");
        let unrelated_spec = sh_spec("echo $$ > \"$1\"; exec sleep 30", &unrelated_pid_file);
        let mut unrelated =
            spawn_in_process_group(&unrelated_spec).expect("spawn unrelated process");
        let unrelated_pid = wait_for_pid_file(&unrelated_pid_file);
        let actual_start =
            live_pid_start_time(unrelated_pid).expect("unrelated live process must have starttime");
        let stale_start = actual_start.wrapping_add(1);

        let mut guard = ScopeGuard {
            child: root_child,
            cgroup_dir: None,
            owned_cgroup_dir: None,
            use_systemd_scope: false,
            has_dedicated_pgroup: false,
            unit_name: String::new(),
            seen_pids: BTreeMap::from([(unrelated_pid, stale_start)]),
            root_state: RootChildState::Reaped,
        };

        let survivors = guard.collect_surviving_pids();
        let counted_recycled = survivors.contains(&unrelated_pid);
        let retained_after_collect = guard.seen_pids.contains_key(&unrelated_pid);

        // Re-seed the recycled PID entry to prove `send_kill_signals` (direct
        // timeout path) also prunes on starttime mismatch without signaling.
        guard.seen_pids.insert(unrelated_pid, stale_start);
        guard.send_kill_signals();
        let retained_after_signal = guard.seen_pids.contains_key(&unrelated_pid);
        let unrelated_still_alive = is_pid_alive_not_zombie(unrelated_pid);

        let _ = unrelated.kill();
        let _ = unrelated.wait();

        assert!(
            !counted_recycled,
            "recycled PID {unrelated_pid} with mismatched starttime must not be counted as a survivor"
        );
        assert!(
            !retained_after_collect,
            "recycled PID {unrelated_pid} must be pruned from seen_pids during collect_surviving_pids"
        );
        assert!(
            !retained_after_signal,
            "recycled PID {unrelated_pid} must be pruned from seen_pids during send_kill_signals"
        );
        assert!(
            unrelated_still_alive,
            "recycled PID {unrelated_pid} with mismatched starttime must never receive SIGKILL"
        );
    }

    #[test]
    fn wait_until_root_exited_unreaped_respects_deadline_and_latches_reaped_on_echild() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("bounded-wait.pid");
        let spec = sh_spec("echo $$ > \"$1\"; exec sleep 30", &pid_file);
        let child = spawn_in_process_group(&spec).expect("spawn running child");
        let _ = wait_for_pid_file(&pid_file);

        let mut guard = ScopeGuard {
            child,
            cgroup_dir: None,
            owned_cgroup_dir: None,
            use_systemd_scope: false,
            has_dedicated_pgroup: true,
            unit_name: String::new(),
            seen_pids: BTreeMap::new(),
            root_state: RootChildState::Running,
        };

        let started = Instant::now();
        guard.wait_until_root_exited_unreaped(started + Duration::from_millis(25));
        let elapsed = started.elapsed();
        let still_running_after_deadline = guard.root_state == RootChildState::Running;

        // Kill and reap out-of-band so `waitid` observes `ECHILD` while
        // `root_state` is still `Running`.
        let _ = guard.child.kill();
        let _ = guard.child.wait();

        guard.wait_until_root_exited_unreaped(Instant::now() + Duration::from_millis(50));

        assert!(
            elapsed < Duration::from_secs(1),
            "bounded wait_until_root_exited_unreaped must return near deadline, took {elapsed:?}"
        );
        assert!(
            still_running_after_deadline,
            "running child must remain RootChildState::Running when wait deadline expires"
        );
        assert_eq!(
            guard.root_state,
            RootChildState::Reaped,
            "ECHILD from waitid must mark root_state Reaped"
        );
        assert!(
            !guard.has_dedicated_pgroup,
            "ECHILD from waitid must latch has_dedicated_pgroup false"
        );
    }
}
