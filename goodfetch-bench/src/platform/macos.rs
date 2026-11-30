//! Native macOS [`crate::HostBackend`] using dedicated process groups,
//! recursive `proc_pid_rusage` whole-tree accounting, P-core `QoS` scheduling
//! (`best_effort_qos`), VM pressure/thermal probing, and fail-closed strict
//! capability gating (#4154).

pub mod parse;

pub use parse::{
    MacOsRusageSample, aggregate_tree_rusage, classify_xcpm_thermal_level, mach_ticks_to_ns,
    macos_capabilities, parse_iostat_sample, parse_pmset_therm, parse_vm_pressure_level,
    validate_macos_page_cache,
};

#[cfg(target_os = "macos")]
#[expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench macOS backend is synchronous and reads sysctl, proc_pid_rusage, and child process groups (STYLE.md)"
)]
#[expect(
    unsafe_code,
    reason = "macOS process-group isolation, P-core QoS, proc_pid_rusage, F_NOCACHE, and sysctlbyname require libc/Mach C interfaces (STYLE.md)"
)]
mod native {
    use std::collections::{BTreeMap, BTreeSet};
    use std::ffi::{CStr, c_int, c_uint, c_void};
    use std::fs::File;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    use crate::backend::{HostBackend, IdentityContext};
    use crate::identity::HostIdentity;
    use crate::platform::linux::parse::accumulate_ram_gb_seconds;
    use crate::platform::macos::parse::{
        MacOsRusageSample, aggregate_tree_rusage, classify_xcpm_thermal_level, mach_ticks_to_ns,
        macos_capabilities, parse_iostat_sample, parse_pmset_therm, parse_vm_pressure_level,
        validate_macos_page_cache,
    };
    use crate::types::{
        CommandSpec, HostCapabilities, HostError, HostProbe, MemoryBreakdown,
        OptionalCapabilityState, PageCacheMode, ProcessTreeUsage, RunTermination, ThermalState,
        TransparentHugePagesState, WorkloadRun,
    };

    #[repr(C)]
    struct MachTimebaseInfo {
        numerator: u32,
        denominator: u32,
    }

    unsafe extern "C" {
        fn mach_timebase_info(info: *mut MachTimebaseInfo) -> c_int;
        fn pthread_set_qos_class_self_np(qos_class: c_uint, relative_priority: c_int) -> c_int;
    }

    /// Apple `QOS_CLASS_USER_INTERACTIVE` (`0x21`) requesting P-core scheduling.
    const QOS_CLASS_USER_INTERACTIVE: c_uint = 0x21;

    /// Native macOS [`HostBackend`] with dedicated process-group teardown,
    /// recursive `proc_pid_rusage` accounting, and honest `best_effort_qos`
    /// disclosure.
    #[derive(Clone, Debug, Default)]
    pub struct MacOsHostBackend;

    impl MacOsHostBackend {
        /// Creates a new native macOS host backend.
        pub const fn new() -> Self {
            Self
        }

        /// Opens `path` for uncached data reads using `fcntl(F_NOCACHE, 1)`.
        ///
        /// # Errors
        ///
        /// Returns [`HostError::Io`] if opening or setting `F_NOCACHE` fails.
        pub fn open_uncached_data_file(path: &Path) -> Result<File, HostError> {
            use std::os::fd::AsRawFd as _;

            let file = File::open(path).map_err(|source| HostError::Io {
                context: format!("opening `{}` for uncached read", path.display()),
                source,
            })?;
            // SAFETY: `file` owns an open file descriptor for the duration of `fcntl`.
            if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1) } != 0 {
                return Err(HostError::Io {
                    context: format!("enabling F_NOCACHE on `{}`", path.display()),
                    source: std::io::Error::last_os_error(),
                });
            }
            Ok(file)
        }

        /// Builds a complete [`HostIdentity`] card from live macOS host metadata.
        ///
        /// # Errors
        ///
        /// Returns [`HostError`] if probing fails.
        pub fn build_identity(&self, ctx: &IdentityContext) -> Result<HostIdentity, HostError> {
            let caps = self.capabilities();
            let probe = self.probe()?;
            let hardware = sysctl_string(c"hw.model").unwrap_or_else(|| "Apple Mac".to_owned());
            let product_version = read_cmd_stdout("sw_vers", &["-productVersion"])
                .unwrap_or_else(|| "unknown".to_owned());
            let kernel = sysctl_string(c"kern.osrelease").unwrap_or_else(|| "Darwin".to_owned());
            let cpu_model = sysctl_string(c"machdep.cpu.brand_string")
                .unwrap_or_else(|| "Apple Silicon".to_owned());
            let physical_memory_bytes = sysctl_copy::<u64>(c"hw.memsize");

            Ok(HostIdentity {
                hardware,
                os: format!("macOS {product_version}"),
                kernel,
                arch: std::env::consts::ARCH.to_owned(),
                cpu_model,
                logical_cpus: std::thread::available_parallelism()
                    .map_or(1, std::num::NonZero::get),
                physical_memory_bytes,
                smt_enabled: None,
                turbo_enabled: None,
                thp_state: probe.thp_state,
                allocator: ctx.allocator.clone(),
                build_profile: ctx.build_profile.clone(),
                pgo: ctx.pgo.clone(),
                symbol_ordering: ctx.symbol_ordering,
                pinned_versions: ctx.pinned_versions.clone(),
                execution_class: ctx.execution_class,
                publishable: ctx.execution_class.publishable(),
                host_status: None,
                capabilities: caps,
                core_assignment: ctx.core_assignment.clone(),
                page_cache_mode: ctx.page_cache_mode,
                network_shaper_mode: ctx.network_shaper_mode,
                reproduction_command: ctx.reproduction_command.clone(),
            })
        }
    }

    impl HostBackend for MacOsHostBackend {
        fn capabilities(&self) -> HostCapabilities {
            macos_capabilities(
                probe_cli_tool("valgrind", &["--version"]),
                probe_cli_tool("samply", &["--version"]),
            )
        }

        fn probe(&self) -> Result<HostProbe, HostError> {
            let pressure = sysctl_copy::<c_int>(c"kern.memorystatus_vm_pressure_level");
            let (memory_available_percent, memory_pressure_critical) =
                parse_vm_pressure_level(pressure);

            let xcpm_thermal = classify_xcpm_thermal_level(sysctl_copy::<c_int>(
                c"machdep.xcpm.cpu_thermal_level",
            ));
            let thermal_state = if xcpm_thermal == ThermalState::Unknown {
                read_cmd_stdout("pmset", &["-g", "therm"])
                    .map_or(ThermalState::Unknown, |raw| parse_pmset_therm(&raw))
            } else {
                xcpm_thermal
            };

            let (cpu_idle_percent, disk_busy_percent) =
                read_cmd_stdout("iostat", &["-c", "2", "-w", "1"])
                    .map_or((None, None), |raw| parse_iostat_sample(&raw));

            Ok(HostProbe {
                cpu_idle_percent,
                cpu_psi_some_avg10: None,
                memory_psi_some_avg10: None,
                memory_available_percent,
                memory_pressure_critical,
                io_psi_some_avg10: None,
                disk_busy_percent,
                thermal_state,
                reserved_cores_idle_percent: cpu_idle_percent,
                thp_state: TransparentHugePagesState::Unsupported,
                active_conflicting_processes: Vec::new(),
            })
        }

        fn prepare_page_cache(
            &self,
            executable: &Path,
            mode: PageCacheMode,
        ) -> Result<(), HostError> {
            validate_macos_page_cache(mode)?;
            if mode == PageCacheMode::Warm {
                let mut file = File::open(executable).map_err(|source| HostError::Io {
                    context: format!("opening `{}` to warm page cache", executable.display()),
                    source,
                })?;
                std::io::copy(&mut file, &mut std::io::sink()).map_err(|source| HostError::Io {
                    context: format!("reading `{}` into page cache", executable.display()),
                    source,
                })?;
            }
            Ok(())
        }

        fn run_workload(&self, spec: &CommandSpec) -> Result<WorkloadRun, HostError> {
            self.prepare_page_cache(&spec.program, spec.page_cache)?;
            run_in_process_group(spec)
        }
    }

    struct ProcessGroupGuard {
        child: Child,
        seen_pids: BTreeSet<u32>,
        reaped: bool,
    }

    impl ProcessGroupGuard {
        fn terminate_group(&mut self) -> u32 {
            if let Ok(pgid) = libc::pid_t::try_from(self.child.id())
                && pgid > 1
            {
                // SAFETY: `pgid` is the dedicated process group created for the child.
                let _ = unsafe { libc::killpg(pgid, libc::SIGKILL) };
            }
            let _ = self.child.kill();
            for &pid in &self.seen_pids {
                if let Ok(raw_pid) = libc::pid_t::try_from(pid)
                    && raw_pid > 1
                {
                    // SAFETY: `raw_pid` is a validated descendant PID.
                    let _ = unsafe { libc::kill(raw_pid, libc::SIGKILL) };
                }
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
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn count_surviving_pids(&self) -> u32 {
            let mut alive = 0u32;
            for &pid in &self.seen_pids {
                if let Ok(raw_pid) = libc::pid_t::try_from(pid)
                    && raw_pid > 1
                {
                    // SAFETY: signal 0 queries process liveness without delivering a signal.
                    let exists = unsafe { libc::kill(raw_pid, 0) } == 0
                        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
                    if exists {
                        alive = alive.saturating_add(1);
                    }
                }
            }
            alive
        }
    }

    impl Drop for ProcessGroupGuard {
        fn drop(&mut self) {
            if !self.reaped {
                let _ = self.terminate_group();
            }
        }
    }

    #[derive(Default)]
    struct MacOsAccumulator {
        per_pid: BTreeMap<u32, MacOsRusageSample>,
        peak_memory_bytes: u64,
        peak_footprint_bytes: u64,
        ram_gb_seconds: f64,
        memory_samples: u64,
        max_processes: u32,
    }

    impl MacOsAccumulator {
        fn sample(
            &mut self,
            guard: &mut ProcessGroupGuard,
            numerator: u32,
            denominator: u32,
            dt: f64,
        ) {
            let live_pids = collect_descendants(guard.child.id());
            for &pid in &live_pids {
                guard.seen_pids.insert(pid);
                if let Some(sample) = read_pid_rusage(pid, numerator, denominator) {
                    self.per_pid
                        .entry(pid)
                        .and_modify(|prev| {
                            prev.user_ns = prev.user_ns.max(sample.user_ns);
                            prev.system_ns = prev.system_ns.max(sample.system_ns);
                            prev.phys_footprint_bytes = sample.phys_footprint_bytes;
                            prev.lifetime_max_phys_footprint_bytes = prev
                                .lifetime_max_phys_footprint_bytes
                                .max(sample.lifetime_max_phys_footprint_bytes);
                        })
                        .or_insert(sample);
                }
            }
            self.max_processes = self
                .max_processes
                .max(u32::try_from(live_pids.len()).unwrap_or(u32::MAX));

            let (_, current_fp, lifetime_peak_sum) =
                aggregate_tree_rusage(&self.per_pid, &live_pids);
            if current_fp > 0 {
                self.peak_footprint_bytes = self.peak_footprint_bytes.max(current_fp);
                self.peak_memory_bytes = self
                    .peak_memory_bytes
                    .max(current_fp)
                    .max(lifetime_peak_sum);
                self.ram_gb_seconds += accumulate_ram_gb_seconds(current_fp, dt);
                self.memory_samples = self.memory_samples.saturating_add(1);
            }
        }

        fn into_usage(self, wall_seconds: f64) -> ProcessTreeUsage {
            let (cpu, _, lifetime_peak_sum) = aggregate_tree_rusage(&self.per_pid, &[]);
            ProcessTreeUsage {
                cpu,
                peak_memory_bytes: self.peak_memory_bytes.max(lifetime_peak_sum),
                ram_gb_seconds: self.ram_gb_seconds,
                memory_samples: self.memory_samples,
                memory_breakdown: MemoryBreakdown {
                    phys_footprint_bytes: Some(self.peak_footprint_bytes),
                    ..MemoryBreakdown::default()
                },
                processes_observed: self.max_processes.max(1),
                wall_seconds,
            }
        }
    }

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

        // SAFETY: `setpgid(0, 0)` places the child in a dedicated process group
        // and `pthread_set_qos_class_self_np` requests P-core QoS before exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let _ = pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
                Ok(())
            });
        }

        cmd.spawn().map_err(|source| HostError::Io {
            context: format!("spawning `{}` on macOS", spec.program.display()),
            source,
        })
    }

    fn run_in_process_group(spec: &CommandSpec) -> Result<WorkloadRun, HostError> {
        let child = spawn_in_process_group(spec)?;
        let root_pid = child.id();
        let mut guard = ProcessGroupGuard {
            child,
            seen_pids: BTreeSet::from([root_pid]),
            reaped: false,
        };

        let (numerator, denominator) = read_timebase();
        let started = Instant::now();
        let deadline = started + spec.timeout;
        let sample_interval = spec
            .sample_interval
            .clamp(Duration::from_millis(5), Duration::from_millis(250));

        let mut last_tick = started;
        let mut acc = MacOsAccumulator::default();

        let termination = loop {
            let now = Instant::now();
            let dt = now.saturating_duration_since(last_tick).as_secs_f64();
            last_tick = now;
            acc.sample(&mut guard, numerator, denominator, dt);

            match guard.child.try_wait() {
                Ok(Some(status)) => {
                    guard.reaped = true;
                    break RunTermination::Exited {
                        code: status.code(),
                    };
                }
                Ok(None) => {}
                Err(source) => {
                    return Err(HostError::Io {
                        context: "polling workload exit status on macOS".to_owned(),
                        source,
                    });
                }
            }

            if Instant::now() >= deadline {
                let surviving_children = guard.terminate_group();
                return Ok(WorkloadRun {
                    termination: RunTermination::TimedOut,
                    usage: acc.into_usage(started.elapsed().as_secs_f64()),
                    surviving_children,
                });
            }

            std::thread::sleep(sample_interval);
        };

        let surviving_children = if guard.count_surviving_pids() > 0 {
            guard.terminate_group()
        } else {
            0
        };
        Ok(WorkloadRun {
            termination,
            usage: acc.into_usage(started.elapsed().as_secs_f64()),
            surviving_children,
        })
    }

    fn read_timebase() -> (u32, u32) {
        let mut info = MachTimebaseInfo {
            numerator: 1,
            denominator: 1,
        };
        // SAFETY: `info` is a valid writable `MachTimebaseInfo`.
        if unsafe { mach_timebase_info(&raw mut info) } == 0 && info.denominator > 0 {
            (info.numerator, info.denominator)
        } else {
            (1, 1)
        }
    }

    fn read_pid_rusage(pid: u32, numerator: u32, denominator: u32) -> Option<MacOsRusageSample> {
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
        Some(MacOsRusageSample {
            user_ns: mach_ticks_to_ns(info.ri_user_time, numerator, denominator),
            system_ns: mach_ticks_to_ns(info.ri_system_time, numerator, denominator),
            phys_footprint_bytes: info.ri_phys_footprint,
            lifetime_max_phys_footprint_bytes: info.ri_lifetime_max_phys_footprint,
        })
    }

    fn collect_descendants(root: u32) -> Vec<u32> {
        let mut visited = BTreeSet::new();
        let mut stack = vec![root];
        let mut out = Vec::new();
        while let Some(pid) = stack.pop() {
            if visited.insert(pid) {
                out.push(pid);
                if let Ok(raw_pid) = c_int::try_from(pid) {
                    stack.extend(direct_children(raw_pid));
                }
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

    fn sysctl_copy<T: Copy + Default>(name: &CStr) -> Option<T> {
        let mut value = T::default();
        let mut size = size_of::<T>();
        // SAFETY: `value` holds `size` writable bytes and `name` is NUL-terminated.
        let rc = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                (&raw mut value).cast::<c_void>(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        (rc == 0 && size == size_of::<T>()).then_some(value)
    }

    fn sysctl_string(name: &CStr) -> Option<String> {
        let mut size = 0usize;
        // SAFETY: querying required buffer size with null output pointer.
        if unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                std::ptr::null_mut(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        } != 0
            || size == 0
        {
            return None;
        }
        let mut buf = vec![0u8; size];
        // SAFETY: `buf` holds `size` writable bytes.
        if unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                buf.as_mut_ptr().cast::<c_void>(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        } != 0
        {
            return None;
        }
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        Some(String::from_utf8_lossy(&buf[..end]).trim().to_owned())
    }

    fn read_cmd_stdout(program: &str, args: &[&str]) -> Option<String> {
        let output = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    fn probe_cli_tool(program: &str, args: &[&str]) -> OptionalCapabilityState {
        read_cmd_stdout(program, args).map_or_else(
            || OptionalCapabilityState::Unavailable {
                reason: format!("`{program}` not installed"),
            },
            |out| OptionalCapabilityState::Available {
                detail: out.lines().next().unwrap_or("installed").trim().to_owned(),
            },
        )
    }
}

#[cfg(target_os = "macos")]
pub use native::MacOsHostBackend;
