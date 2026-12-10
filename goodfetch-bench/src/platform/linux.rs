//! Native Linux [`crate::HostBackend`] backed by rootless user `cgroup v2`
//! scopes, Linux PSI, `/proc` accounting, and `POSIX_FADV_DONTNEED` (#4153).

pub mod parse;

pub use parse::{
    CgroupCpuStat, ProcPidCpuTicks, ProcStatCpuTicks, classify_thermal_millicelsius,
    compute_cpu_idle_percent, compute_disk_busy_percent, compute_reserved_cores_idle_percent,
    format_allowed_cpus, parse_cgroup_v2_path, parse_cpu_stat, parse_diskstats_io_ms,
    parse_meminfo, parse_proc_pid_stat_cpu_ticks, parse_proc_stat_cpu, parse_proc_stat_per_cpu,
    parse_psi_some_avg10, parse_smaps_rollup,
};

#[cfg(target_os = "linux")]
#[expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench Linux backend is synchronous and reads /proc, /sys, and cgroup v2 files with blocking I/O and clocks (STYLE.md)"
)]
mod native {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs::File;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use crate::backend::{HostBackend, IdentityContext};
    use crate::identity::{HostIdentity, HostSystemMetadata};
    use crate::platform::linux::parse::{
        CgroupCpuStat, ProcPidCpuTicks, classify_thermal_millicelsius, compute_cpu_idle_percent,
        compute_disk_busy_percent, compute_reserved_cores_idle_percent, format_allowed_cpus,
        parse_cgroup_v2_path, parse_cpu_stat, parse_diskstats_io_ms, parse_meminfo,
        parse_proc_pid_stat_cpu_ticks, parse_proc_stat_cpu, parse_proc_stat_per_cpu,
        parse_psi_some_avg10, parse_smaps_rollup,
    };
    use crate::platform::{accumulate_ram_gb_seconds, read_through_file};
    use crate::types::{
        CommandSpec, CoreIsolationMode, CpuUsage, HostCapabilities, HostError, HostProbe,
        MemorySample, Metric, MissingReason, OptionalCapabilities, OptionalCapabilityState,
        PageCacheMode, ProcessTreeUsage, RunTermination, TransparentHugePagesState, WorkloadRun,
    };

    /// Native Linux [`HostBackend`] backed by rootless user `cgroup v2` scopes,
    /// Linux PSI, `/proc` accounting, and `POSIX_FADV_DONTNEED`.
    #[derive(Clone, Debug, Default)]
    pub struct LinuxHostBackend;

    impl LinuxHostBackend {
        /// Creates a new native Linux host backend.
        pub const fn new() -> Self {
            Self
        }
    }

    impl HostBackend for LinuxHostBackend {
        fn capabilities(&self) -> HostCapabilities {
            let cgroup_v2 = probe_cgroup_v2();
            let tc_netem = probe_tc_netem();
            let can_use_tc_netem = matches!(tc_netem, OptionalCapabilityState::Available { .. });
            let core_isolation = if matches!(cgroup_v2, OptionalCapabilityState::Available { .. }) {
                CoreIsolationMode::LinuxCgroupCpuset
            } else {
                CoreIsolationMode::Unsupported
            };

            HostCapabilities {
                os: "linux".to_owned(),
                core_isolation,
                can_evict_executable_page_cache: true,
                can_use_tc_netem,
                supports_uncached_data_reads: true,
                optional: OptionalCapabilities {
                    perf_event_paranoid: probe_perf_event_paranoid(),
                    cgroup_v2,
                    tc_netem,
                    valgrind: probe_cli_tool("valgrind", &["--version"]),
                    samply: probe_cli_tool("samply", &["--version"]),
                },
            }
        }

        fn probe(&self) -> Result<HostProbe, HostError> {
            Ok(probe_linux(&[]))
        }

        fn probe_reserved_cores(&self, reserved_cores: &[u32]) -> Result<HostProbe, HostError> {
            Ok(probe_linux(reserved_cores))
        }

        fn build_identity(&self, ctx: &IdentityContext) -> Result<HostIdentity, HostError> {
            let caps = self.capabilities();
            let probe = self.probe()?;
            let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
            let (physical_memory_bytes, _) = parse_meminfo(&meminfo);
            let cpu_model = read_cpu_model();
            let kernel =
                read_trimmed("/proc/sys/kernel/osrelease").unwrap_or_else(|| "unknown".to_owned());
            let os = read_os_pretty_name().unwrap_or_else(|| "Linux".to_owned());
            let hardware = read_dmi_product_name().unwrap_or_else(|| cpu_model.clone());
            let smt_enabled = read_trimmed("/sys/devices/system/cpu/smt/active")
                .and_then(|s| s.parse::<u8>().ok())
                .map(|v| v != 0);
            let turbo_enabled = read_turbo_enabled();

            Ok(HostIdentity::from_parts(
                HostSystemMetadata {
                    hardware,
                    os,
                    kernel,
                    arch: std::env::consts::ARCH.to_owned(),
                    cpu_model,
                    logical_cpus: std::thread::available_parallelism()
                        .map_or(1, std::num::NonZero::get),
                    physical_memory_bytes,
                    smt_enabled,
                    turbo_enabled,
                },
                caps,
                probe.thp_state,
                ctx.to_build_params(),
            ))
        }

        fn prepare_page_cache(
            &self,
            executable: &Path,
            mode: PageCacheMode,
        ) -> Result<(), HostError> {
            match mode {
                PageCacheMode::Cold => drop_page_cache_linux(executable),
                PageCacheMode::Warm => read_through_file(executable),
                PageCacheMode::Unchanged => Ok(()),
            }
        }

        fn run_workload(&self, spec: &CommandSpec) -> Result<WorkloadRun, HostError> {
            self.prepare_page_cache(&spec.program, spec.page_cache)?;
            run_in_rootless_cgroup(spec)
        }
    }

    fn probe_linux(reserved_cores: &[u32]) -> HostProbe {
        let before_stat = std::fs::read_to_string("/proc/stat").ok();
        let before_disk = read_disk_io_ms();
        let sample_start = Instant::now();
        std::thread::sleep(Duration::from_millis(50));
        let elapsed_ms = sample_start.elapsed().as_secs_f64() * 1000.0;
        let after_stat = std::fs::read_to_string("/proc/stat").ok();
        let after_disk = read_disk_io_ms();

        let cpu_idle_percent = match (
            before_stat.as_deref().and_then(parse_proc_stat_cpu),
            after_stat.as_deref().and_then(parse_proc_stat_cpu),
        ) {
            (Some(b), Some(a)) => compute_cpu_idle_percent(b, a),
            _ => None,
        };
        let reserved_cores_idle_percent = if reserved_cores.is_empty() {
            cpu_idle_percent
        } else {
            match (before_stat.as_deref(), after_stat.as_deref()) {
                (Some(b), Some(a)) => compute_reserved_cores_idle_percent(
                    &parse_proc_stat_per_cpu(b),
                    &parse_proc_stat_per_cpu(a),
                    reserved_cores,
                ),
                _ => None,
            }
        };
        let disk_busy_percent = match (before_disk, after_disk) {
            (Some(b), Some(a)) => compute_disk_busy_percent(&b, &a, elapsed_ms),
            _ => None,
        };

        let cpu_psi_some_avg10 = std::fs::read_to_string("/proc/pressure/cpu")
            .ok()
            .and_then(|s| parse_psi_some_avg10(&s));
        let memory_psi_some_avg10 = std::fs::read_to_string("/proc/pressure/memory")
            .ok()
            .and_then(|s| parse_psi_some_avg10(&s));
        let io_psi_some_avg10 = std::fs::read_to_string("/proc/pressure/io")
            .ok()
            .and_then(|s| parse_psi_some_avg10(&s));

        let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let (_, memory_available_percent) = parse_meminfo(&meminfo);
        let memory_pressure_critical = memory_available_percent.is_some_and(|pct| pct < 5.0)
            || memory_psi_some_avg10.is_some_and(|psi| psi >= 10.0);

        let thermal_state = classify_thermal_millicelsius(read_max_thermal_millic());
        let thp_state = std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/enabled")
            .map_or(TransparentHugePagesState::Unknown, |s| {
                TransparentHugePagesState::parse_linux_sysfs(&s)
            });

        HostProbe {
            cpu_idle_percent,
            cpu_psi_some_avg10,
            memory_psi_some_avg10,
            memory_available_percent,
            memory_pressure_critical,
            io_psi_some_avg10,
            disk_busy_percent,
            thermal_state,
            reserved_cores_idle_percent,
            thp_state,
            active_conflicting_processes: Vec::new(),
        }
    }

    #[expect(
        unsafe_code,
        reason = "Linux executable page-cache eviction requires libc::posix_fadvise(POSIX_FADV_DONTNEED) (STYLE.md)"
    )]
    fn drop_page_cache_linux(path: &Path) -> Result<(), HostError> {
        use std::os::fd::AsRawFd as _;

        let file = File::open(path).map_err(|source| HostError::Io {
            context: format!("opening `{}` for page-cache eviction", path.display()),
            source,
        })?;
        file.sync_data().map_err(|source| HostError::Io {
            context: format!("syncing `{}` before page-cache eviction", path.display()),
            source,
        })?;
        // SAFETY: `file` holds a valid open file descriptor for the duration of the call.
        let rc = unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
        if rc != 0 {
            return Err(HostError::Io {
                context: format!("posix_fadvise(DONTNEED) on `{}`", path.display()),
                source: std::io::Error::from_raw_os_error(rc),
            });
        }
        Ok(())
    }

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
                Metric::Missing(MissingReason::ProcessExitedBeforeSample)
            };

            let wrap_smaps = |val: Option<u64>| match (val, &self.smaps_partial_reason) {
                (Some(v), Some(reason)) => Metric::Partial {
                    value: v,
                    reason: reason.clone(),
                },
                (Some(v), None) => Metric::Measured(v),
                (None, _) if self.smaps_denied => Metric::Denied,
                (None, _) => Metric::Missing(MissingReason::ProcessExitedBeforeSample),
            };

            let cgroup_metric = |val: Option<u64>| {
                if self.has_cgroup {
                    val.map_or(
                        Metric::Missing(MissingReason::ProcessExitedBeforeSample),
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
            };

            let peak_memory_bytes = self.peak_memory_bytes.map_or(
                if self.smaps_denied && !self.has_cgroup {
                    Metric::Denied
                } else {
                    Metric::Missing(MissingReason::NoSamplesCollected)
                },
                Metric::Measured,
            );

            let ram_gb_seconds = if self.memory_samples > 0 {
                Metric::Measured(self.ram_gb_seconds)
            } else if self.smaps_denied && !self.has_cgroup {
                Metric::Denied
            } else {
                Metric::Missing(MissingReason::NoSamplesCollected)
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
        unsafe_code,
        reason = "converting /proc/<pid>/stat ticks to seconds requires libc::sysconf(_SC_CLK_TCK) (STYLE.md)"
    )]
    #[expect(
        clippy::cast_precision_loss,
        reason = "clock tick counts convert cleanly to CPU seconds as f64"
    )]
    fn fallback_proc_cpu_usage(
        per_pid: &BTreeMap<u32, ProcPidCpuTicks>,
        root_pid: u32,
    ) -> CpuUsage {
        // SAFETY: `sysconf(_SC_CLK_TCK)` is a read-only POSIX query.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        let ticks_per_sec = if hz > 0 { hz as f64 } else { 100.0 };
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

    /// Guard guaranteeing atomic termination of the entire process tree and
    /// cgroup scope on timeout, cancellation, error, or panic drop.
    struct ScopeGuard {
        child: Child,
        cgroup_dir: Option<PathBuf>,
        seen_pids: BTreeSet<u32>,
        reaped: bool,
    }

    impl ScopeGuard {
        fn terminate_tree(&mut self) -> u32 {
            if let Some(cg) = &self.cgroup_dir {
                let _ = std::fs::write(cg.join("cgroup.kill"), b"1");
                for pid in read_cgroup_pids(cg) {
                    self.seen_pids.insert(pid);
                    send_sigkill(pid);
                }
            }
            send_sigkill_pgroup(self.child.id());
            let _ = self.child.kill();
            for &pid in &self.seen_pids {
                send_sigkill(pid);
            }
            if !self.reaped {
                let _ = self.child.wait();
                self.reaped = true;
            }
            let settle_deadline = Instant::now() + Duration::from_millis(500);
            loop {
                let alive = self.count_surviving_pids();
                if alive == 0 || Instant::now() >= settle_deadline {
                    return alive;
                }
                if let Some(cg) = &self.cgroup_dir {
                    let _ = std::fs::write(cg.join("cgroup.kill"), b"1");
                }
                for &pid in &self.seen_pids {
                    send_sigkill(pid);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn count_surviving_pids(&self) -> u32 {
            let mut survivors = BTreeSet::new();
            if let Some(cg) = &self.cgroup_dir {
                for pid in read_cgroup_pids(cg) {
                    if is_pid_alive_not_zombie(pid) {
                        survivors.insert(pid);
                    }
                }
            }
            for &pid in &self.seen_pids {
                if is_pid_alive_not_zombie(pid) {
                    survivors.insert(pid);
                }
            }
            u32::try_from(survivors.len()).unwrap_or(u32::MAX)
        }
    }

    impl Drop for ScopeGuard {
        fn drop(&mut self) {
            if !self.reaped {
                let _ = self.terminate_tree();
            }
        }
    }

    fn run_in_rootless_cgroup(spec: &CommandSpec) -> Result<WorkloadRun, HostError> {
        let use_systemd_scope =
            matches!(probe_cgroup_v2(), OptionalCapabilityState::Available { .. });
        if !use_systemd_scope && !spec.pinned_cores.is_empty() {
            return Err(HostError::UnsupportedOnOs {
                capability: "core pinning (AllowedCPUs)".to_owned(),
                os: "linux".to_owned(),
                detail: "rootless cgroup v2 scope is unavailable, so hard core pinning cannot be enforced; enable user cgroup v2 delegation or run without pinned cores".to_owned(),
            });
        }
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let unit_name = format!("goodfetch-bench-{}-{stamp}.scope", std::process::id());

        let child = if use_systemd_scope {
            spawn_in_systemd_scope(spec, &unit_name)?
        } else {
            spawn_in_process_group(spec)?
        };

        let root_pid = child.id();
        let mut guard = ScopeGuard {
            child,
            cgroup_dir: None,
            seen_pids: BTreeSet::from([root_pid]),
            reaped: false,
        };

        let started = Instant::now();
        let deadline = started + spec.timeout;
        let sample_interval = spec
            .sample_interval
            .clamp(Duration::from_millis(5), Duration::from_millis(250));

        let mut last_tick = started;
        let mut acc = SampleAccumulator {
            root_pid,
            ..SampleAccumulator::default()
        };

        let termination = loop {
            if use_systemd_scope && guard.cgroup_dir.is_none() {
                guard.cgroup_dir = discover_scope_cgroup(root_pid, &unit_name);
            }

            let now = Instant::now();
            let dt = now.saturating_duration_since(last_tick).as_secs_f64();
            last_tick = now;
            sample_linux_tree(&mut guard, dt, &mut acc);

            match guard.child.try_wait() {
                Ok(Some(status)) => {
                    guard.reaped = true;
                    read_final_cgroup_counters(&guard, &mut acc);
                    break RunTermination::Exited {
                        code: status.code(),
                    };
                }
                Ok(None) => {}
                Err(source) => {
                    return Err(HostError::Io {
                        context: "polling workload exit status".to_owned(),
                        source,
                    });
                }
            }

            if Instant::now() >= deadline {
                let surviving_children = guard.terminate_tree();
                return Ok(WorkloadRun {
                    termination: RunTermination::TimedOut,
                    usage: acc.into_usage(started.elapsed().as_secs_f64()),
                    surviving_children,
                });
            }

            std::thread::sleep(sample_interval);
        };

        let surviving_children = if guard.count_surviving_pids() > 0 {
            guard.terminate_tree()
        } else {
            0
        };
        Ok(WorkloadRun {
            termination,
            usage: acc.into_usage(started.elapsed().as_secs_f64()),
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
        }
    }

    fn sample_linux_tree(guard: &mut ScopeGuard, dt: f64, acc: &mut SampleAccumulator) {
        let pids: Vec<u32> = if let Some(cg) = &guard.cgroup_dir {
            acc.has_cgroup = true;
            read_final_cgroup_counters(guard, acc);
            if let Ok(raw) = std::fs::read_to_string(cg.join("memory.current"))
                && let Ok(current) = raw.trim().parse::<u64>()
            {
                acc.cgroup_working_set_bytes = Some(
                    acc.cgroup_working_set_bytes
                        .map_or(current, |prev| prev.max(current)),
                );
                acc.peak_memory_bytes =
                    Some(acc.peak_memory_bytes.map_or(current, |p| p.max(current)));
                acc.ram_gb_seconds += accumulate_ram_gb_seconds(current, dt);
                acc.memory_samples = acc.memory_samples.saturating_add(1);
            }
            let cg_pids = read_cgroup_pids(cg);
            for &pid in &cg_pids {
                guard.seen_pids.insert(pid);
            }
            cg_pids
        } else {
            let tree = collect_proc_descendants(guard.child.id());
            for &pid in &tree {
                guard.seen_pids.insert(pid);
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
        let mut unreadable_in_sample = 0usize;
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
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                    acc.smaps_denied = true;
                    denied_in_sample += 1;
                }
                Err(_) => {
                    unreadable_in_sample += 1;
                }
            }
        }
        let _ = unreadable_in_sample;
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
                acc.smaps_partial_reason = (denied_in_sample > 0).then(|| {
                    format!("{denied_in_sample} child process(es) denied smaps_rollup read")
                });
            }
        }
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
        cmd.spawn().map_err(|source| HostError::Io {
            context: format!(
                "spawning `{}` in rootless cgroup v2 scope `{unit_name}`",
                spec.program.display()
            ),
            source,
        })
    }

    #[expect(
        unsafe_code,
        reason = "process-group isolation fallback calls libc::setpgid in pre_exec (STYLE.md)"
    )]
    fn spawn_in_process_group(spec: &CommandSpec) -> Result<Child, HostError> {
        use std::os::unix::process::CommandExt as _;

        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args);
        if let Some(cwd) = &spec.cwd {
            cmd.current_dir(cwd);
        }
        cmd.envs(&spec.env);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: `setpgid(0, 0)` is async-signal-safe and places the child in
        // its own process group before exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.spawn().map_err(|source| HostError::Io {
            context: format!("spawning `{}`", spec.program.display()),
            source,
        })
    }

    fn discover_scope_cgroup(pid: u32, unit_name: &str) -> Option<PathBuf> {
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

    fn collect_proc_descendants(root: u32) -> Vec<u32> {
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
                if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                    && let Some(ppid) = parse_ppid_from_stat(&stat)
                {
                    children_map.entry(ppid).or_default().push(pid);
                }
            }
        }
        let mut out = Vec::new();
        let mut stack = vec![root];
        let mut visited = BTreeSet::new();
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

    fn parse_ppid_from_stat(stat: &str) -> Option<u32> {
        let after_comm = stat.rsplit_once(')')?.1;
        after_comm.split_whitespace().nth(1)?.parse::<u32>().ok()
    }

    #[expect(
        unsafe_code,
        reason = "sending SIGKILL to isolated workload PIDs requires libc::kill (STYLE.md)"
    )]
    fn send_sigkill(pid: u32) {
        if let Ok(raw_pid) = libc::pid_t::try_from(pid)
            && raw_pid > 1
        {
            // SAFETY: `raw_pid` is a validated positive PID in our workload tree.
            let _ = unsafe { libc::kill(raw_pid, libc::SIGKILL) };
        }
    }

    #[expect(
        unsafe_code,
        reason = "killing a dedicated process group requires libc::killpg (STYLE.md)"
    )]
    fn send_sigkill_pgroup(pgid: u32) {
        if let Ok(raw_pgid) = libc::pid_t::try_from(pgid)
            && raw_pgid > 1
        {
            // SAFETY: `raw_pgid` is the child's dedicated process group ID.
            let _ = unsafe { libc::killpg(raw_pgid, libc::SIGKILL) };
        }
    }

    #[expect(
        unsafe_code,
        reason = "liveness probe for zero-orphan verification uses libc::kill(pid, 0) (STYLE.md)"
    )]
    fn is_pid_alive_not_zombie(pid: u32) -> bool {
        let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        if raw_pid <= 1 {
            return false;
        }
        // SAFETY: signal 0 only checks process existence without delivering a signal.
        let exists = unsafe { libc::kill(raw_pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        if !exists {
            return false;
        }
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some(after) = stat.rsplit_once(')').map(|(_, r)| r)
            && after.split_whitespace().next() == Some("Z")
        {
            return false;
        }
        true
    }

    fn probe_cgroup_v2() -> OptionalCapabilityState {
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

    fn probe_perf_event_paranoid() -> OptionalCapabilityState {
        match read_trimmed("/proc/sys/kernel/perf_event_paranoid") {
            Some(val) => match val.parse::<i32>() {
                Ok(n) if n <= 1 => OptionalCapabilityState::Available {
                    detail: format!("perf_event_paranoid={n}"),
                },
                Ok(n) => OptionalCapabilityState::Unavailable {
                    reason: format!("perf_event_paranoid={n} (requires <= 1)"),
                },
                Err(_) => OptionalCapabilityState::Unavailable {
                    reason: format!("unparsed value `{val}`"),
                },
            },
            None => OptionalCapabilityState::Unavailable {
                reason: "/proc/sys/kernel/perf_event_paranoid unreadable".to_owned(),
            },
        }
    }

    fn probe_tc_netem() -> OptionalCapabilityState {
        let tc_ok = Command::new("tc")
            .arg("-V")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !tc_ok {
            return OptionalCapabilityState::Unavailable {
                reason: "`tc` command not found".to_owned(),
            };
        }
        let has_cap_net_admin = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| {
                status
                    .lines()
                    .find_map(|line| line.strip_prefix("CapEff:"))
                    .and_then(|hex| u64::from_str_radix(hex.trim(), 16).ok())
            })
            .is_some_and(|mask| (mask & (1u64 << 12)) != 0);
        if has_cap_net_admin {
            OptionalCapabilityState::Available {
                detail: "tc present with CAP_NET_ADMIN".to_owned(),
            }
        } else {
            OptionalCapabilityState::Unavailable {
                reason: "tc present without CAP_NET_ADMIN".to_owned(),
            }
        }
    }

    fn probe_cli_tool(program: &str, args: &[&str]) -> OptionalCapabilityState {
        match Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        {
            Ok(out) if out.status.success() => {
                let first_line = String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .next()
                    .unwrap_or("installed")
                    .trim()
                    .to_owned();
                OptionalCapabilityState::Available { detail: first_line }
            }
            _ => OptionalCapabilityState::Unavailable {
                reason: format!("`{program}` not installed"),
            },
        }
    }

    fn read_disk_io_ms() -> Option<BTreeMap<String, u64>> {
        let raw = std::fs::read_to_string("/proc/diskstats").ok()?;
        let map = parse_diskstats_io_ms(&raw);
        (!map.is_empty()).then_some(map)
    }

    fn read_max_thermal_millic() -> Option<i64> {
        let entries = std::fs::read_dir("/sys/class/thermal").ok()?;
        let mut max_temp: Option<i64> = None;
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !name.to_string_lossy().starts_with("thermal_zone") {
                continue;
            }
            if let Some(temp) =
                read_trimmed(entry.path().join("temp")).and_then(|s| s.parse::<i64>().ok())
            {
                max_temp = Some(max_temp.map_or(temp, |prev| prev.max(temp)));
            }
        }
        max_temp
    }

    fn read_cpu_model() -> String {
        std::fs::read_to_string("/proc/cpuinfo")
            .ok()
            .and_then(|text| {
                text.lines()
                    .find_map(|line| line.strip_prefix("model name"))
                    .map(|rest| rest.trim_start_matches([' ', '\t', ':']).to_owned())
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown CPU".to_owned())
    }

    fn read_os_pretty_name() -> Option<String> {
        let text = std::fs::read_to_string("/etc/os-release").ok()?;
        text.lines().find_map(|line| {
            let value = line.strip_prefix("PRETTY_NAME=")?;
            Some(value.trim().trim_matches('"').to_owned())
        })
    }

    fn read_dmi_product_name() -> Option<String> {
        read_trimmed("/sys/devices/virtual/dmi/id/product_name").filter(|s| !s.is_empty())
    }

    fn read_turbo_enabled() -> Option<bool> {
        if let Some(no_turbo) = read_trimmed("/sys/devices/system/cpu/intel_pstate/no_turbo")
            && let Ok(val) = no_turbo.parse::<u8>()
        {
            return Some(val == 0);
        }
        if let Some(boost) = read_trimmed("/sys/devices/system/cpu/cpufreq/boost")
            && let Ok(val) = boost.parse::<u8>()
        {
            return Some(val != 0);
        }
        None
    }

    fn read_trimmed(path: impl AsRef<Path>) -> Option<String> {
        std::fs::read_to_string(path)
            .ok()
            .map(|s| s.trim().to_owned())
    }
}

#[cfg(target_os = "linux")]
pub use native::LinuxHostBackend;
