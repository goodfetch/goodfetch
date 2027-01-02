//! Native macOS [`crate::HostBackend`] using dedicated process groups,
//! recursive `proc_pid_rusage` whole-tree accounting, P-core `QoS` scheduling
//! (`best_effort_qos`), VM pressure/thermal probing, and fail-closed strict
//! capability gating (#4154).

pub mod parse;

use crate::platform::memory::SampledMemory;
use crate::types::{CpuUsage, MemorySample, Metric, MissingReason, ProcessTreeUsage};

pub use parse::{
    MacOsRusageSample, MacOsTreeAccumulator, aggregate_tree_rusage, classify_xcpm_thermal_level,
    collect_tree_descendants, mach_ticks_to_ns, macos_capabilities, parse_iostat_sample,
    parse_pmset_therm, parse_vm_pressure_level, validate_macos_page_cache,
};

fn current_footprint(live: &[u32], samples: &[(u32, MacOsRusageSample)]) -> Metric<u64> {
    let current: std::collections::BTreeMap<_, _> = samples.iter().copied().collect();
    let mut total = 0u64;
    let mut missing = 0usize;
    for pid in live {
        if let Some(sample) = current.get(pid) {
            total = total.saturating_add(sample.phys_footprint_bytes);
        } else {
            missing += 1;
        }
    }
    if total == 0 {
        Metric::Missing(MissingReason::NoSamplesCollected {})
    } else if missing > 0 {
        Metric::partial(
            total,
            format!("missing {missing} live process footprint(s)"),
        )
    } else {
        Metric::Measured(total)
    }
}

fn macos_usage(
    cpu: Metric<CpuUsage>,
    memory: &SampledMemory,
    max_processes: u32,
    wall_seconds: f64,
) -> ProcessTreeUsage {
    let phys_footprint_bytes = memory.peak();
    ProcessTreeUsage {
        cpu,
        peak_memory_bytes: phys_footprint_bytes.clone(),
        ram_gb_seconds: memory.ram_gb_seconds(wall_seconds),
        memory_samples: memory.samples,
        memory_sample: MemorySample {
            sum_pss_bytes: Metric::Unsupported,
            sum_uss_bytes: Metric::Unsupported,
            rss_anon_bytes: Metric::Unsupported,
            cgroup_working_set_bytes: Metric::Unsupported,
            cgroup_peak_bytes: Metric::Unsupported,
            phys_footprint_bytes,
            private_working_set_bytes: Metric::Unsupported,
            max_rss_bytes: Metric::NotApplicable,
            idle_memory_bytes: Metric::NotApplicable,
        },
        processes_observed: max_processes.max(1),
        wall_seconds,
    }
}

/// Cross-platform per-trial delta tracker for macOS warm adapter sessions
/// using recursive `proc_listchildpids` trees and simultaneous
/// `proc_pid_rusage` (`ri_phys_footprint`) samples (#4719).
#[derive(Clone, Debug, Default)]
pub struct MacOsWarmTrialTracker {
    baseline_cpu: std::collections::BTreeMap<u32, (u64, u64)>,
    latest_cpu: std::collections::BTreeMap<u32, (u64, u64)>,
    memory: SampledMemory,
    max_processes: u32,
}

impl MacOsWarmTrialTracker {
    /// Creates a trial tracker anchored to the cumulative per-PID CPU counters
    /// observed right before the trial starts.
    #[must_use]
    pub fn with_baseline(live_pids: &[u32], samples: &[(u32, MacOsRusageSample)]) -> Self {
        let mut tracker = Self::default();
        for &(pid, sample) in samples {
            tracker
                .baseline_cpu
                .insert(pid, (sample.user_ns, sample.system_ns));
            tracker
                .latest_cpu
                .insert(pid, (sample.user_ns, sample.system_ns));
        }
        tracker.record_sample(live_pids, samples, 0.0);
        tracker
    }

    /// Records one simultaneous sample across all live descendants in the tree.
    pub fn record_sample(
        &mut self,
        live_pids: &[u32],
        samples: &[(u32, MacOsRusageSample)],
        dt: f64,
    ) {
        for &(pid, sample) in samples {
            self.latest_cpu
                .entry(pid)
                .and_modify(|(u, s)| {
                    *u = (*u).max(sample.user_ns);
                    *s = (*s).max(sample.system_ns);
                })
                .or_insert((sample.user_ns, sample.system_ns));
        }
        self.max_processes = self
            .max_processes
            .max(u32::try_from(live_pids.len()).unwrap_or(u32::MAX));
        self.memory
            .record(current_footprint(live_pids, samples), dt);
    }

    /// Finalizes tagged [`crate::types::ProcessTreeUsage`] for this warm trial.
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "nanosecond CPU deltas stay well below 2^52 precision threshold"
    )]
    pub fn into_usage(self, wall_seconds: f64) -> ProcessTreeUsage {
        let mut delta_user_ns = 0u64;
        let mut delta_system_ns = 0u64;
        for (&pid, &(end_u, end_s)) in &self.latest_cpu {
            let (base_u, base_s) = self.baseline_cpu.get(&pid).copied().unwrap_or((0, 0));
            delta_user_ns = delta_user_ns.saturating_add(end_u.saturating_sub(base_u));
            delta_system_ns = delta_system_ns.saturating_add(end_s.saturating_sub(base_s));
        }
        let cpu = if self.latest_cpu.is_empty() {
            Metric::Missing(MissingReason::NoSamplesCollected {})
        } else {
            Metric::Measured(CpuUsage {
                user_seconds: delta_user_ns as f64 / 1_000_000_000.0,
                system_seconds: delta_system_ns as f64 / 1_000_000_000.0,
            })
        };
        macos_usage(cpu, &self.memory, self.max_processes, wall_seconds)
    }
}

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
    use std::ffi::{CStr, CString, c_char, c_int, c_short, c_uint, c_void};
    use std::fs::File;
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use crate::backend::{HostBackend, IdentityContext};
    use crate::identity::{HostIdentity, HostSystemMetadata, format_utc_now};
    use crate::platform::macos::parse::{
        MacOsRusageSample, MacOsTreeAccumulator, classify_xcpm_thermal_level,
        collect_tree_descendants, mach_ticks_to_ns, macos_capabilities, parse_iostat_sample,
        parse_pmset_therm, parse_vm_pressure_level, validate_macos_page_cache,
    };
    use crate::platform::read_through_file;
    use crate::platform::timing::{ColdClock, Finish};
    use crate::platform::unix::{is_pid_alive, send_sigkill, send_sigkill_pgroup, wait_for_exit};
    use crate::types::{
        CommandSpec, HostCapabilities, HostError, HostProbe, OptionalCapabilityState,
        PageCacheMode, RunTermination, ThermalState, TransparentHugePagesState, WorkloadRun,
    };

    unsafe extern "C" {
        fn posix_spawnattr_set_qos_class_np(
            attr: *mut libc::posix_spawnattr_t,
            qos_class: c_uint,
        ) -> c_int;
        fn posix_spawn_file_actions_addchdir_np(
            file_actions: *mut libc::posix_spawn_file_actions_t,
            path: *const c_char,
        ) -> c_int;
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

        fn build_identity(&self, ctx: &IdentityContext) -> Result<HostIdentity, HostError> {
            let caps = self.capabilities();
            let probe = self.probe()?;
            let hardware = sysctl_string(c"hw.model").unwrap_or_else(|| "Apple Mac".to_owned());
            let product_version = read_cmd_stdout("sw_vers", &["-productVersion"])
                .unwrap_or_else(|| "unknown".to_owned());
            let kernel = sysctl_string(c"kern.osrelease").unwrap_or_else(|| "Darwin".to_owned());
            let cpu_model = sysctl_string(c"machdep.cpu.brand_string")
                .unwrap_or_else(|| "Apple Silicon".to_owned());
            let physical_memory_bytes = sysctl_copy::<u64>(c"hw.memsize");
            let cpu_stepping = sysctl_copy::<i32>(c"machdep.cpu.stepping").map(|v| v.to_string());
            let cpu_microcode =
                sysctl_copy::<i32>(c"machdep.cpu.microcode_version").map(|v| format!("0x{v:x}"));
            let hostname = sysctl_string(c"kern.hostname");

            // Platform-specific `HostController` trait shape mirrors `platform/windows.rs` (ADR 0025).
            // jscpd:ignore-start
            Ok(HostIdentity::from_parts(
                HostSystemMetadata {
                    hardware,
                    os: format!("macOS {product_version}"),
                    kernel,
                    arch: std::env::consts::ARCH.to_owned(),
                    cpu_model,
                    cpu_stepping,
                    cpu_microcode,
                    logical_cpus: std::thread::available_parallelism()
                        .map_or(1, std::num::NonZero::get),
                    physical_memory_bytes,
                    smt_enabled: None,
                    numa_nodes: Some(1),
                    cpu_governor: None,
                    turbo_enabled: None,
                    hostname,
                    captured_at: Some(format_utc_now()),
                    transient_notes: BTreeMap::new(),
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
            validate_macos_page_cache(mode)?;
            if mode == PageCacheMode::Warm {
                read_through_file(executable)?;
            }
            Ok(())
        }
        // jscpd:ignore-end

        fn run_workload(&self, spec: &CommandSpec) -> Result<WorkloadRun, HostError> {
            self.prepare_page_cache(&spec.program, spec.page_cache)?;
            run_in_process_group(spec)
        }
    }

    struct ProcessGroupGuard {
        root_pid: libc::pid_t,
        seen_pids: BTreeSet<u32>,
        reaped: bool,
    }

    impl ProcessGroupGuard {
        fn root_pid_u32(&self) -> u32 {
            u32::try_from(self.root_pid).unwrap_or(0)
        }

        fn reap_exit(&mut self) -> Result<RunTermination, HostError> {
            let mut status: c_int = 0;
            loop {
                // SAFETY: only this guard can reap the spawned child. The
                // scoped waiter has joined, and status is writable.
                if unsafe { libc::waitpid(self.root_pid, &raw mut status, 0) } >= 0 {
                    break;
                }
                let source = std::io::Error::last_os_error();
                if source.kind() != std::io::ErrorKind::Interrupted {
                    return Err(HostError::Io {
                        context: "reaping exited workload on macOS".to_owned(),
                        source,
                    });
                }
            }
            self.reaped = true;
            self.seen_pids.remove(&self.root_pid_u32());
            let code = if libc::WIFEXITED(status) {
                Some(libc::WEXITSTATUS(status))
            } else {
                None
            };
            Ok(RunTermination::Exited { code })
        }

        fn signal_group(&mut self) {
            send_sigkill_pgroup(self.root_pid_u32());
            for &pid in &self.seen_pids {
                send_sigkill(pid);
            }
        }

        fn terminate_group(&mut self) -> u32 {
            self.signal_group();
            self.settle_group()
        }

        fn settle_group(&mut self) -> u32 {
            if !self.reaped {
                let _ = self.reap_exit();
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
            let alive = self
                .seen_pids
                .iter()
                .filter(|&&pid| is_pid_alive(pid))
                .count();
            u32::try_from(alive).unwrap_or(u32::MAX)
        }
    }

    impl Drop for ProcessGroupGuard {
        fn drop(&mut self) {
            if !self.reaped {
                let _ = self.terminate_group();
            }
        }
    }

    fn sample_macos_tree(
        acc: &mut MacOsTreeAccumulator,
        guard: &mut ProcessGroupGuard,
        numerator: u32,
        denominator: u32,
        dt: f64,
    ) {
        let live_pids = collect_descendants(guard.root_pid_u32());
        let mut samples = Vec::with_capacity(live_pids.len());
        for &pid in &live_pids {
            guard.seen_pids.insert(pid);
            if let Some(sample) = read_pid_rusage(pid, numerator, denominator) {
                samples.push((pid, sample));
            }
        }
        acc.record_sample(&live_pids, &samples, dt);
    }

    struct SpawnAttrGuard(libc::posix_spawnattr_t);

    impl Drop for SpawnAttrGuard {
        fn drop(&mut self) {
            // SAFETY: initialized by `posix_spawnattr_init` in `SpawnAttrGuard::new`.
            unsafe {
                libc::posix_spawnattr_destroy(&raw mut self.0);
            }
        }
    }

    struct FileActionsGuard(libc::posix_spawn_file_actions_t);

    impl Drop for FileActionsGuard {
        fn drop(&mut self) {
            // SAFETY: initialized by `posix_spawn_file_actions_init` in `FileActionsGuard::new`.
            unsafe {
                libc::posix_spawn_file_actions_destroy(&raw mut self.0);
            }
        }
    }

    fn cstring_from_bytes(bytes: &[u8], context: &str) -> Result<CString, HostError> {
        CString::new(bytes).map_err(|_| HostError::ExecutionFailed {
            detail: format!("embedded NUL byte in {context}"),
        })
    }

    fn build_spawn_env(extra: &BTreeMap<String, String>) -> Result<Vec<CString>, HostError> {
        let mut merged: BTreeMap<String, String> = std::env::vars().collect();
        for (k, v) in extra {
            merged.insert(k.clone(), v.clone());
        }
        merged
            .into_iter()
            .map(|(k, v)| cstring_from_bytes(format!("{k}={v}").as_bytes(), "environment variable"))
            .collect()
    }

    fn build_spawn_file_actions(cwd: Option<&Path>) -> Result<FileActionsGuard, HostError> {
        let mut raw_actions: libc::posix_spawn_file_actions_t = std::ptr::null_mut();
        // SAFETY: `raw_actions` is writable for `posix_spawn_file_actions_init`.
        let fa_rc = unsafe { libc::posix_spawn_file_actions_init(&raw mut raw_actions) };
        if fa_rc != 0 {
            return Err(HostError::Io {
                context: "posix_spawn_file_actions_init".to_owned(),
                source: std::io::Error::from_raw_os_error(fa_rc),
            });
        }
        let mut actions = FileActionsGuard(raw_actions);
        for (fd, oflag) in [
            (0, libc::O_RDONLY),
            (1, libc::O_WRONLY),
            (2, libc::O_WRONLY),
        ] {
            // SAFETY: redirects stdio fd 0/1/2 to `/dev/null` in the spawned child.
            let open_rc = unsafe {
                libc::posix_spawn_file_actions_addopen(
                    &raw mut actions.0,
                    fd,
                    c"/dev/null".as_ptr(),
                    oflag,
                    0,
                )
            };
            if open_rc != 0 {
                return Err(HostError::Io {
                    context: format!("redirecting fd {fd} to /dev/null via posix_spawn"),
                    source: std::io::Error::from_raw_os_error(open_rc),
                });
            }
        }
        if let Some(dir) = cwd {
            let cwd_c = cstring_from_bytes(dir.as_os_str().as_bytes(), "working directory")?;
            // SAFETY: sets child working directory inside `posix_spawn`.
            let chdir_rc =
                unsafe { posix_spawn_file_actions_addchdir_np(&raw mut actions.0, cwd_c.as_ptr()) };
            if chdir_rc != 0 {
                return Err(HostError::Io {
                    context: format!("setting cwd `{}` via posix_spawn", dir.display()),
                    source: std::io::Error::from_raw_os_error(chdir_rc),
                });
            }
        }
        Ok(actions)
    }

    fn spawn_in_process_group(spec: &CommandSpec) -> Result<libc::pid_t, HostError> {
        let mut raw_attr: libc::posix_spawnattr_t = std::ptr::null_mut();
        // SAFETY: `raw_attr` is writable for `posix_spawnattr_init`.
        let rc = unsafe { libc::posix_spawnattr_init(&raw mut raw_attr) };
        if rc != 0 {
            return Err(HostError::Io {
                context: "posix_spawnattr_init".to_owned(),
                source: std::io::Error::from_raw_os_error(rc),
            });
        }
        let mut attr = SpawnAttrGuard(raw_attr);
        let flags = c_short::try_from(libc::POSIX_SPAWN_SETPGROUP).unwrap_or(0);
        // SAFETY: `attr.0` is initialized and places the child into a fresh process group
        // with Apple `QOS_CLASS_USER_INTERACTIVE` without calling non-async-signal-safe hooks after fork.
        let attr_rc = unsafe {
            let r1 = libc::posix_spawnattr_setflags(&raw mut attr.0, flags);
            let r2 = if r1 == 0 {
                libc::posix_spawnattr_setpgroup(&raw mut attr.0, 0)
            } else {
                r1
            };
            if r2 == 0 {
                let _ =
                    posix_spawnattr_set_qos_class_np(&raw mut attr.0, QOS_CLASS_USER_INTERACTIVE);
            }
            r2
        };
        if attr_rc != 0 {
            return Err(HostError::Io {
                context: "configuring posix_spawnattr on macOS".to_owned(),
                source: std::io::Error::from_raw_os_error(attr_rc),
            });
        }

        let actions = build_spawn_file_actions(spec.cwd.as_deref())?;

        let prog_c = cstring_from_bytes(spec.program.as_os_str().as_bytes(), "program path")?;
        let mut argv_owned = Vec::with_capacity(spec.args.len() + 1);
        argv_owned.push(prog_c.clone());
        for arg in &spec.args {
            argv_owned.push(cstring_from_bytes(arg.as_bytes(), "argument")?);
        }
        let mut argv: Vec<*mut c_char> = argv_owned.iter().map(|s| s.as_ptr().cast_mut()).collect();
        argv.push(std::ptr::null_mut());

        let env_owned = build_spawn_env(&spec.env)?;
        let mut envp: Vec<*mut c_char> = env_owned.iter().map(|s| s.as_ptr().cast_mut()).collect();
        envp.push(std::ptr::null_mut());

        let mut pid: libc::pid_t = 0;
        // SAFETY: `prog_c`, `actions`, `attr`, `argv`, and `envp` remain alive for the duration of `posix_spawnp`.
        let spawn_rc = unsafe {
            libc::posix_spawnp(
                &raw mut pid,
                prog_c.as_ptr(),
                &raw const actions.0,
                &raw const attr.0,
                argv.as_ptr(),
                envp.as_ptr(),
            )
        };
        if spawn_rc != 0 {
            return Err(HostError::Io {
                context: format!("spawning `{}` on macOS", spec.program.display()),
                source: std::io::Error::from_raw_os_error(spawn_rc),
            });
        }
        Ok(pid)
    }

    fn run_in_process_group(spec: &CommandSpec) -> Result<WorkloadRun, HostError> {
        let (numerator, denominator) = read_timebase();
        let (clock, root_pid) = ColdClock::launch(
            spec.timeout,
            spec.sample_interval,
            |&pid| wait_for_exit(pid),
            || spawn_in_process_group(spec),
        )?;
        let root_u32 = u32::try_from(root_pid).unwrap_or(0);
        let mut guard = ProcessGroupGuard {
            root_pid,
            seen_pids: BTreeSet::from([root_u32]),
            reaped: false,
        };
        let mut acc = MacOsTreeAccumulator::default();
        let launch_unix_micros = clock.launch_unix_micros;
        let finish = clock
            .observe(
                &mut guard,
                root_u32,
                |guard, _, dt| sample_macos_tree(&mut acc, guard, numerator, denominator, dt),
                ProcessGroupGuard::signal_group,
            )
            .map_err(|source| HostError::Io {
                context: "waiting for workload exit status on macOS".to_owned(),
                source,
            })?;
        let wall_seconds = finish.elapsed().as_secs_f64();
        if matches!(finish, Finish::TimedOut(_)) {
            return Ok(WorkloadRun {
                launch_unix_micros,
                termination: RunTermination::TimedOut,
                usage: acc.into_usage(wall_seconds),
                surviving_children: guard.settle_group(),
            });
        }
        let termination = guard.reap_exit()?;
        acc.include_until_exit(wall_seconds);
        let surviving_children = if guard.count_surviving_pids() > 0 {
            guard.terminate_group()
        } else {
            0
        };
        Ok(WorkloadRun {
            launch_unix_micros,
            termination,
            usage: acc.into_usage(wall_seconds),
            surviving_children,
        })
    }

    #[expect(
        deprecated,
        reason = "uses libc::mach_timebase_info directly rather than adding a separate mach2 workspace dependency"
    )]
    pub(crate) fn read_timebase() -> (u32, u32) {
        // SAFETY: an all-zero `mach_timebase_info_data_t` is valid and populated below.
        let mut info: libc::mach_timebase_info_data_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid writable `libc::mach_timebase_info_data_t`.
        if unsafe { libc::mach_timebase_info(&raw mut info) } == 0 && info.denom > 0 {
            (info.numer, info.denom)
        } else {
            (1, 1)
        }
    }

    pub(crate) fn read_pid_rusage(
        pid: u32,
        numerator: u32,
        denominator: u32,
    ) -> Option<MacOsRusageSample> {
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
        })
    }

    pub(crate) fn collect_descendants(root: u32) -> Vec<u32> {
        collect_tree_descendants(root, |pid| {
            c_int::try_from(pid).map_or_else(|_| Vec::new(), direct_children)
        })
    }

    // `goodfetch-bench` is a standalone metrology harness independent of `goodfetch-engine` (ADRs 0025 and 0087).
    // jscpd:ignore-start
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
    // jscpd:ignore-end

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
#[cfg(target_os = "macos")]
pub(crate) use native::{collect_descendants, read_pid_rusage, read_timebase};

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::competitor::LifecycleKind;

    #[rstest]
    #[case::warm(LifecycleKind::Warm)]
    #[case::cold(LifecycleKind::Cold)]
    fn macos_missing_footprints_must_not_reuse_an_old_child_sample(
        #[case] lifecycle: LifecycleKind,
    ) {
        let live = &[100, 200];
        let sample = |bytes| MacOsRusageSample {
            user_ns: 1,
            system_ns: 1,
            phys_footprint_bytes: bytes,
        };
        let first = &[(100, sample(1_000_000_000)), (200, sample(2_000_000_000))];
        let later = &[(100, sample(4_000_000_000))];
        let usage = match lifecycle {
            LifecycleKind::Warm => {
                let mut warm = MacOsWarmTrialTracker::with_baseline(live, first);
                warm.record_sample(live, first, 1.0);
                warm.record_sample(live, later, 1.0);
                warm.into_usage(2.0)
            }
            LifecycleKind::Cold => {
                let mut cold = MacOsTreeAccumulator::default();
                cold.record_sample(live, first, 1.0);
                cold.record_sample(live, later, 1.0);
                cold.into_usage(2.0)
            }
        };
        assert!(matches!(
            usage.ram_gb_seconds,
            Metric::Partial { value: 7.0, .. }
        ));
        assert!(matches!(
            usage.peak_memory_bytes,
            Metric::Partial {
                value: 4_000_000_000,
                ..
            }
        ));
    }

    #[test]
    fn macos_warm_trial_tracker_computes_per_trial_cpu_delta_and_simultaneous_footprint() {
        const MIB: u64 = 1024 * 1024;
        // Root process already consumed 1.0s CPU in a prior trial.
        let mut tracker = MacOsWarmTrialTracker::with_baseline(
            &[100],
            &[(
                100,
                MacOsRusageSample {
                    user_ns: 1_000_000_000,
                    system_ns: 200_000_000,
                    phys_footprint_bytes: 12 * MIB,
                },
            )],
        );
        // Trial spawns child 200 in its own process group with 24 MiB footprint.
        tracker.record_sample(
            &[100, 200],
            &[
                (
                    100,
                    MacOsRusageSample {
                        user_ns: 1_100_000_000,
                        system_ns: 250_000_000,
                        phys_footprint_bytes: 12 * MIB,
                    },
                ),
                (
                    200,
                    MacOsRusageSample {
                        user_ns: 300_000_000,
                        system_ns: 50_000_000,
                        phys_footprint_bytes: 24 * MIB,
                    },
                ),
            ],
            0.05,
        );
        let usage = tracker.into_usage(0.05);
        assert_eq!(usage.processes_observed, 2);
        assert_eq!(usage.peak_memory_bytes, Metric::Measured(36 * MIB));
        assert_eq!(
            usage.memory_sample.phys_footprint_bytes,
            Metric::Measured(36 * MIB)
        );
        let cpu = usage.cpu.copied_value().expect("measured delta cpu");
        // Root delta (0.10u, 0.05s) + child (0.30u, 0.05s) = (0.40u, 0.10s).
        assert!((cpu.user_seconds - 0.40).abs() < 1e-9);
        assert!((cpu.system_seconds - 0.10).abs() < 1e-9);
    }
}
