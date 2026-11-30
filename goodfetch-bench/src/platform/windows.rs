//! Native Windows [`crate::HostBackend`] using Win32 Job Objects with
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, hard core affinity masks, whole-job
//! CPU and memory accounting, per-PID private working set integration, and
//! fail-closed strict capability gating (#4155).

pub mod parse;

pub use parse::{
    SystemTimesTicks, build_affinity_mask, compute_system_cpu_idle_percent,
    evaluate_windows_memory_commit, job_cpu_usage, parse_typeperf_disk_busy,
    ticks_100ns_to_seconds, validate_windows_page_cache, windows_capabilities,
};

#[cfg(target_os = "windows")]
#[expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench Windows backend is synchronous and invokes Win32 Job Objects, probes, and blocking sleeps (STYLE.md)"
)]
#[expect(
    unsafe_code,
    reason = "Windows Job Object isolation, hard affinity masks, whole-job accounting, and system probes require Win32 FFI (STYLE.md)"
)]
mod native {
    use std::collections::BTreeSet;
    use std::fs::File;
    use std::os::windows::io::AsRawHandle as _;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{CloseHandle, FALSE, FILETIME, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_AFFINITY,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
        JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectBasicAccountingInformation, JobObjectBasicProcessIdList,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
        TerminateJobObject,
    };
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::{
        GetSystemTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    use crate::backend::{HostBackend, IdentityContext};
    use crate::identity::HostIdentity;
    use crate::platform::linux::parse::accumulate_ram_gb_seconds;
    use crate::platform::windows::parse::{
        SystemTimesTicks, build_affinity_mask, compute_system_cpu_idle_percent,
        evaluate_windows_memory_commit, job_cpu_usage, parse_typeperf_disk_busy,
        validate_windows_page_cache, windows_capabilities,
    };
    use crate::types::{
        CommandSpec, CpuUsage, HostCapabilities, HostError, HostProbe, MemoryBreakdown,
        OptionalCapabilityState, PageCacheMode, ProcessTreeUsage, RunTermination, ThermalState,
        TransparentHugePagesState, WorkloadRun,
    };

    /// Native Windows [`HostBackend`] isolating workloads in Win32 Job Objects
    /// with kill-on-job-close and hard core affinity masks.
    #[derive(Clone, Debug, Default)]
    pub struct WindowsHostBackend;

    impl WindowsHostBackend {
        /// Creates a new native Windows host backend.
        pub const fn new() -> Self {
            Self
        }

        /// Builds a complete [`HostIdentity`] card from live Windows host metadata.
        ///
        /// # Errors
        ///
        /// Returns [`HostError`] if probing fails.
        pub fn build_identity(&self, ctx: &IdentityContext) -> Result<HostIdentity, HostError> {
            let caps = self.capabilities();
            let probe = self.probe()?;
            let physical_memory_bytes = read_memory_status().map(|s| s.ullTotalPhys);
            let cpu_model = read_cmd_first_line(
                "powershell",
                &[
                    "-NoProfile",
                    "-Command",
                    "(Get-CimInstance Win32_Processor | Select-Object -First 1 -ExpandProperty Name)",
                ],
            )
            .unwrap_or_else(|| "Windows CPU".to_owned());
            let os_version = read_cmd_first_line(
                "powershell",
                &[
                    "-NoProfile",
                    "-Command",
                    "(Get-CimInstance Win32_OperatingSystem | ForEach-Object { \"$($_.Caption) $($_.Version)\" })",
                ],
            )
            .unwrap_or_else(|| "Windows".to_owned());
            let hardware = read_cmd_first_line(
                "powershell",
                &[
                    "-NoProfile",
                    "-Command",
                    "(Get-CimInstance Win32_ComputerSystem | Select-Object -ExpandProperty Model)",
                ],
            )
            .unwrap_or_else(|| cpu_model.clone());

            Ok(HostIdentity {
                hardware,
                os: os_version.clone(),
                kernel: os_version,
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

    impl HostBackend for WindowsHostBackend {
        fn capabilities(&self) -> HostCapabilities {
            // Unprivileged Windows runs cannot purge standby executable pages.
            windows_capabilities(false, probe_samply())
        }

        fn probe(&self) -> Result<HostProbe, HostError> {
            let before = read_system_times();
            std::thread::sleep(Duration::from_millis(50));
            let after = read_system_times();
            let cpu_idle_percent = match (before, after) {
                (Some(b), Some(a)) => compute_system_cpu_idle_percent(b, a),
                _ => None,
            };

            let (memory_available_percent, memory_pressure_critical) =
                read_memory_status().map_or((None, false), |st| {
                    evaluate_windows_memory_commit(
                        st.dwMemoryLoad,
                        st.ullTotalPageFile,
                        st.ullAvailPageFile,
                    )
                });

            let disk_busy_percent = read_cmd_stdout(
                "typeperf",
                &[r"\LogicalDisk(_Total)\% Idle Time", "-sc", "1"],
            )
            .and_then(|raw| parse_typeperf_disk_busy(&raw));

            Ok(HostProbe {
                cpu_idle_percent,
                cpu_psi_some_avg10: None,
                memory_psi_some_avg10: None,
                memory_available_percent,
                memory_pressure_critical,
                io_psi_some_avg10: None,
                disk_busy_percent,
                thermal_state: ThermalState::Unknown,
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
            validate_windows_page_cache(mode, false)?;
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
            run_in_job_object(spec)
        }
    }

    struct JobGuard {
        job: HANDLE,
        child: Child,
        reaped: bool,
    }

    impl JobGuard {
        fn terminate_job(&mut self) -> u32 {
            // SAFETY: `self.job` is a valid Job Object handle owned by this guard.
            let _ = unsafe { TerminateJobObject(self.job, 1) };
            if !self.reaped {
                let _ = self.child.wait();
                self.reaped = true;
            }
            let settle_deadline = Instant::now() + Duration::from_millis(500);
            loop {
                let active = query_job_accounting(self.job).map_or(0, |a| a.ActiveProcesses);
                if active == 0 || Instant::now() >= settle_deadline {
                    return active;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    impl Drop for JobGuard {
        fn drop(&mut self) {
            if !self.reaped {
                let _ = self.terminate_job();
            }
            // SAFETY: `self.job` is owned exclusively by this guard; closing it
            // also triggers `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
            unsafe {
                CloseHandle(self.job);
            }
        }
    }

    #[derive(Default)]
    struct JobAccumulator {
        cpu: CpuUsage,
        peak_memory_bytes: u64,
        peak_private_ws_bytes: u64,
        ram_gb_seconds: f64,
        memory_samples: u64,
        max_processes: u32,
        seen_pids: BTreeSet<u32>,
    }

    impl JobAccumulator {
        fn sample(&mut self, job: HANDLE, dt: f64) {
            if let Some(acct) = query_job_accounting(job) {
                self.cpu = job_cpu_usage(acct.TotalUserTime, acct.TotalKernelTime);
                self.max_processes = self
                    .max_processes
                    .max(acct.TotalProcesses)
                    .max(acct.ActiveProcesses);
            }
            if let Some(peak_job) = query_job_peak_memory(job) {
                self.peak_memory_bytes = self.peak_memory_bytes.max(peak_job);
            }
            let pids = query_job_pids(job);
            let mut sum_private = 0u64;
            for pid in &pids {
                self.seen_pids.insert(*pid);
                sum_private = sum_private.saturating_add(read_pid_private_bytes(*pid));
            }
            if sum_private > 0 {
                self.peak_private_ws_bytes = self.peak_private_ws_bytes.max(sum_private);
                self.peak_memory_bytes = self.peak_memory_bytes.max(sum_private);
                self.ram_gb_seconds += accumulate_ram_gb_seconds(sum_private, dt);
                self.memory_samples = self.memory_samples.saturating_add(1);
            }
        }

        fn into_usage(self, wall_seconds: f64) -> ProcessTreeUsage {
            ProcessTreeUsage {
                cpu: self.cpu,
                peak_memory_bytes: self.peak_memory_bytes,
                ram_gb_seconds: self.ram_gb_seconds,
                memory_samples: self.memory_samples,
                memory_breakdown: MemoryBreakdown {
                    private_working_set_bytes: Some(self.peak_private_ws_bytes),
                    ..MemoryBreakdown::default()
                },
                processes_observed: self
                    .max_processes
                    .max(u32::try_from(self.seen_pids.len()).unwrap_or(1))
                    .max(1),
                wall_seconds,
            }
        }
    }

    fn create_configured_job(pinned_cores: &[u32]) -> Result<HANDLE, HostError> {
        // SAFETY: creating an anonymous Job Object with default security attributes.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return Err(HostError::Io {
                context: "CreateJobObjectW".to_owned(),
                source: std::io::Error::last_os_error(),
            });
        }
        // SAFETY: an all-zero JOBOBJECT_EXTENDED_LIMIT_INFORMATION is valid.
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if let Some(mask) = build_affinity_mask(pinned_cores) {
            limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_AFFINITY;
            limits.BasicLimitInformation.Affinity = mask;
        }
        let size = u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
            .expect("invariant: JOBOBJECT_EXTENDED_LIMIT_INFORMATION fits u32");
        // SAFETY: `job` is valid and `limits` holds `size` readable bytes.
        let ok = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size,
            )
        };
        if ok == FALSE {
            let source = std::io::Error::last_os_error();
            // SAFETY: closing the newly created job handle on failure.
            unsafe {
                CloseHandle(job);
            }
            return Err(HostError::Io {
                context: "SetInformationJobObject(KILL_ON_JOB_CLOSE)".to_owned(),
                source,
            });
        }
        Ok(job)
    }

    fn run_in_job_object(spec: &CommandSpec) -> Result<WorkloadRun, HostError> {
        let job = create_configured_job(&spec.pinned_cores)?;

        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args);
        if let Some(cwd) = &spec.cwd {
            cmd.current_dir(cwd);
        }
        cmd.envs(&spec.env);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(source) => {
                // SAFETY: closing job handle on spawn failure.
                unsafe {
                    CloseHandle(job);
                }
                return Err(HostError::Io {
                    context: format!("spawning `{}` on Windows", spec.program.display()),
                    source,
                });
            }
        };

        // SAFETY: `job` and `child`'s process handle are both valid open Win32 handles.
        if unsafe { AssignProcessToJobObject(job, child.as_raw_handle()) } == FALSE {
            let source = std::io::Error::last_os_error();
            let mut guard = JobGuard {
                job,
                child,
                reaped: false,
            };
            let _ = guard.terminate_job();
            return Err(HostError::Io {
                context: "AssignProcessToJobObject".to_owned(),
                source,
            });
        }

        let mut guard = JobGuard {
            job,
            child,
            reaped: false,
        };
        let started = Instant::now();
        let deadline = started + spec.timeout;
        let sample_interval = spec
            .sample_interval
            .clamp(Duration::from_millis(5), Duration::from_millis(250));
        let mut last_tick = started;
        let mut acc = JobAccumulator::default();

        let termination = loop {
            let now = Instant::now();
            let dt = now.saturating_duration_since(last_tick).as_secs_f64();
            last_tick = now;
            acc.sample(guard.job, dt);

            match guard.child.try_wait() {
                Ok(Some(status)) => {
                    guard.reaped = true;
                    acc.sample(guard.job, 0.0);
                    break RunTermination::Exited {
                        code: status.code(),
                    };
                }
                Ok(None) => {}
                Err(source) => {
                    return Err(HostError::Io {
                        context: "polling workload exit status on Windows".to_owned(),
                        source,
                    });
                }
            }

            if Instant::now() >= deadline {
                let surviving_children = guard.terminate_job();
                acc.sample(guard.job, 0.0);
                return Ok(WorkloadRun {
                    termination: RunTermination::TimedOut,
                    usage: acc.into_usage(started.elapsed().as_secs_f64()),
                    surviving_children,
                });
            }

            std::thread::sleep(sample_interval);
        };

        let surviving_children = guard.terminate_job();
        Ok(WorkloadRun {
            termination,
            usage: acc.into_usage(started.elapsed().as_secs_f64()),
            surviving_children,
        })
    }

    fn query_job_accounting(job: HANDLE) -> Option<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION> {
        // SAFETY: an all-zero accounting struct is valid.
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
        let size = u32::try_from(size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>()).ok()?;
        // SAFETY: `job` is a valid Job Object handle and `info` holds `size` writable bytes.
        let ok = unsafe {
            QueryInformationJobObject(
                job,
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size,
                std::ptr::null_mut(),
            )
        };
        (ok != FALSE).then_some(info)
    }

    fn query_job_peak_memory(job: HANDLE) -> Option<u64> {
        // SAFETY: an all-zero limits struct is valid.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        let size = u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()).ok()?;
        // SAFETY: `job` is valid and `info` holds `size` writable bytes.
        let ok = unsafe {
            QueryInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw mut info).cast(),
                size,
                std::ptr::null_mut(),
            )
        };
        (ok != FALSE).then(|| u64::try_from(info.PeakJobMemoryUsed).unwrap_or(u64::MAX))
    }

    fn query_job_pids(job: HANDLE) -> Vec<u32> {
        const MAX_PIDS: usize = 256;
        #[repr(C)]
        struct PidListBuf {
            header: JOBOBJECT_BASIC_PROCESS_ID_LIST,
            extra: [usize; MAX_PIDS],
        }
        // SAFETY: an all-zero PidListBuf is valid.
        let mut buf: PidListBuf = unsafe { std::mem::zeroed() };
        let Ok(size) = u32::try_from(size_of::<PidListBuf>()) else {
            return Vec::new();
        };
        // SAFETY: `job` is valid and `buf` holds `size` writable bytes.
        let ok = unsafe {
            QueryInformationJobObject(
                job,
                JobObjectBasicProcessIdList,
                (&raw mut buf).cast(),
                size,
                std::ptr::null_mut(),
            )
        };
        if ok == FALSE {
            return Vec::new();
        }
        let count = usize::try_from(buf.header.NumberOfProcessIdsInList)
            .unwrap_or(0)
            .min(MAX_PIDS + 1);
        let mut pids = Vec::with_capacity(count);
        // SAFETY: `ProcessIdList` is a flexible array of `count` `usize` PIDs within `buf`.
        let list_ptr = (&raw const buf.header.ProcessIdList).cast::<usize>();
        for idx in 0..count {
            // SAFETY: `idx < count <= MAX_PIDS + 1`, within `PidListBuf`.
            let raw = unsafe { *list_ptr.add(idx) };
            if let Ok(pid) = u32::try_from(raw)
                && pid > 0
            {
                pids.push(pid);
            }
        }
        pids
    }

    fn read_pid_private_bytes(pid: u32) -> u64 {
        // SAFETY: opening process with read-only limited information access.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) };
        if handle.is_null() {
            return 0;
        }
        // SAFETY: an all-zero PROCESS_MEMORY_COUNTERS_EX is valid.
        let mut counters: PROCESS_MEMORY_COUNTERS_EX = unsafe { std::mem::zeroed() };
        let size = u32::try_from(size_of::<PROCESS_MEMORY_COUNTERS_EX>()).unwrap_or(0);
        counters.cb = size;
        // SAFETY: `handle` is valid and `counters` is writable with `cb` initialized.
        let ok = unsafe {
            GetProcessMemoryInfo(
                handle,
                (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
                size,
            )
        };
        // SAFETY: closing the handle opened above.
        unsafe {
            CloseHandle(handle);
        }
        if ok == FALSE {
            return 0;
        }
        u64::try_from(counters.PrivateUsage).unwrap_or(0)
    }

    fn filetime_to_u64(ft: FILETIME) -> u64 {
        (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
    }

    fn read_system_times() -> Option<SystemTimesTicks> {
        let mut idle = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut kernel = idle;
        let mut user = idle;
        // SAFETY: all three pointers reference writable `FILETIME` structs.
        let ok = unsafe { GetSystemTimes(&raw mut idle, &raw mut kernel, &raw mut user) };
        (ok != FALSE).then_some(SystemTimesTicks {
            idle: filetime_to_u64(idle),
            kernel: filetime_to_u64(kernel),
            user: filetime_to_u64(user),
        })
    }

    fn read_memory_status() -> Option<MEMORYSTATUSEX> {
        // SAFETY: an all-zero MEMORYSTATUSEX is valid.
        let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        status.dwLength = u32::try_from(size_of::<MEMORYSTATUSEX>()).ok()?;
        // SAFETY: `status` is writable with `dwLength` initialized.
        let ok = unsafe { GlobalMemoryStatusEx(&raw mut status) };
        (ok != FALSE).then_some(status)
    }

    fn read_cmd_stdout(program: &str, args: &[&str]) -> Option<String> {
        let out = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn read_cmd_first_line(program: &str, args: &[&str]) -> Option<String> {
        read_cmd_stdout(program, args)?
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(str::to_owned)
    }

    fn probe_samply() -> OptionalCapabilityState {
        read_cmd_first_line("samply", &["--version"]).map_or_else(
            || OptionalCapabilityState::Unavailable {
                reason: "`samply` not installed".to_owned(),
            },
            |detail| OptionalCapabilityState::Available { detail },
        )
    }
}

#[cfg(target_os = "windows")]
pub use native::WindowsHostBackend;
