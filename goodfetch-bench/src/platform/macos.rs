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
    use std::ffi::{CStr, CString, c_char, c_int, c_short, c_uint, c_void};
    use std::fs::File;
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use crate::backend::{HostBackend, IdentityContext};
    use crate::identity::{HostIdentity, HostSystemMetadata};
    use crate::platform::macos::parse::{
        MacOsRusageSample, aggregate_tree_rusage, classify_xcpm_thermal_level, mach_ticks_to_ns,
        macos_capabilities, parse_iostat_sample, parse_pmset_therm, parse_vm_pressure_level,
        validate_macos_page_cache,
    };
    use crate::platform::{accumulate_ram_gb_seconds, read_through_file};
    use crate::types::{
        CommandSpec, HostCapabilities, HostError, HostProbe, MemorySample, Metric, MissingReason,
        OptionalCapabilityState, PageCacheMode, ProcessTreeUsage, RunTermination, ThermalState,
        TransparentHugePagesState, WorkloadRun,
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

            // Platform-specific `HostController` trait shape mirrors `platform/windows.rs` (ADR 0025).
            // jscpd:ignore-start
            Ok(HostIdentity::from_parts(
                HostSystemMetadata {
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

        fn try_wait(&mut self) -> Result<Option<RunTermination>, HostError> {
            let mut status: c_int = 0;
            // SAFETY: `self.root_pid` is a child spawned by `posix_spawnp` in this process.
            let waited = unsafe { libc::waitpid(self.root_pid, &raw mut status, libc::WNOHANG) };
            if waited == 0 {
                return Ok(None);
            }
            if waited < 0 {
                return Err(HostError::Io {
                    context: "polling workload exit status on macOS".to_owned(),
                    source: std::io::Error::last_os_error(),
                });
            }
            self.reaped = true;
            let code = if libc::WIFEXITED(status) {
                Some(libc::WEXITSTATUS(status))
            } else {
                None
            };
            Ok(Some(RunTermination::Exited { code }))
        }

        fn terminate_group(&mut self) -> u32 {
            if self.root_pid > 1 {
                // SAFETY: `root_pid` is the dedicated process group leader spawned via `POSIX_SPAWN_SETPGROUP`.
                let _ = unsafe { libc::killpg(self.root_pid, libc::SIGKILL) };
                // SAFETY: send `SIGKILL` directly to root PID as well.
                let _ = unsafe { libc::kill(self.root_pid, libc::SIGKILL) };
            }
            for &pid in &self.seen_pids {
                if let Ok(raw_pid) = libc::pid_t::try_from(pid)
                    && raw_pid > 1
                {
                    // SAFETY: `raw_pid` is a validated descendant PID.
                    let _ = unsafe { libc::kill(raw_pid, libc::SIGKILL) };
                }
            }
            if !self.reaped {
                let mut status: c_int = 0;
                // SAFETY: reap the spawned child after sending `SIGKILL`.
                let _ = unsafe { libc::waitpid(self.root_pid, &raw mut status, 0) };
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
            let live_pids = collect_descendants(guard.root_pid_u32());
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
            let (cpu_raw, _, lifetime_peak_sum) = aggregate_tree_rusage(&self.per_pid, &[]);
            let cpu = if self.per_pid.is_empty() {
                Metric::Missing(MissingReason::ProcessExitedBeforeSample)
            } else {
                Metric::Measured(cpu_raw)
            };
            let phys_footprint_bytes = if self.memory_samples > 0 {
                Metric::Measured(self.peak_footprint_bytes)
            } else {
                Metric::Missing(MissingReason::NoSamplesCollected)
            };
            let max_rss_bytes = if lifetime_peak_sum > 0 {
                Metric::Measured(lifetime_peak_sum)
            } else {
                Metric::Missing(MissingReason::NoSamplesCollected)
            };
            let peak_memory_bytes = if self.memory_samples > 0 {
                Metric::Measured(self.peak_memory_bytes.max(lifetime_peak_sum))
            } else if lifetime_peak_sum > 0 {
                Metric::Measured(lifetime_peak_sum)
            } else {
                Metric::Missing(MissingReason::NoSamplesCollected)
            };
            let ram_gb_seconds = if self.memory_samples > 0 {
                Metric::Measured(self.ram_gb_seconds)
            } else {
                Metric::Missing(MissingReason::NoSamplesCollected)
            };
            ProcessTreeUsage {
                cpu,
                peak_memory_bytes,
                ram_gb_seconds,
                memory_samples: self.memory_samples,
                memory_sample: MemorySample {
                    sum_pss_bytes: Metric::Unsupported,
                    sum_uss_bytes: Metric::Unsupported,
                    rss_anon_bytes: Metric::Unsupported,
                    cgroup_working_set_bytes: Metric::Unsupported,
                    cgroup_peak_bytes: Metric::Unsupported,
                    phys_footprint_bytes,
                    private_working_set_bytes: Metric::Unsupported,
                    max_rss_bytes,
                },
                processes_observed: self.max_processes.max(1),
                wall_seconds,
            }
        }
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
        let root_pid = spawn_in_process_group(spec)?;
        let root_u32 = u32::try_from(root_pid).unwrap_or(0);
        let mut guard = ProcessGroupGuard {
            root_pid,
            seen_pids: BTreeSet::from([root_u32]),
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

            if let Some(term) = guard.try_wait()? {
                break term;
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

    #[expect(
        deprecated,
        reason = "uses libc::mach_timebase_info directly rather than adding a separate mach2 workspace dependency"
    )]
    fn read_timebase() -> (u32, u32) {
        // SAFETY: an all-zero `mach_timebase_info_data_t` is valid and populated below.
        let mut info: libc::mach_timebase_info_data_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid writable `libc::mach_timebase_info_data_t`.
        if unsafe { libc::mach_timebase_info(&raw mut info) } == 0 && info.denom > 0 {
            (info.numer, info.denom)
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
