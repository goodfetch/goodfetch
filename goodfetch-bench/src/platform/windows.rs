//! Native Windows [`crate::HostBackend`] using Win32 Job Objects with
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, hard core affinity masks, whole-job
//! CPU and memory accounting, per-PID private working set integration, and
//! fail-closed strict capability gating (#4155).

pub mod parse;

pub use parse::{
    SystemTimesTicks, build_affinity_mask, build_windows_command_line,
    compute_system_cpu_idle_percent, evaluate_windows_memory_commit, job_cpu_usage,
    parse_typeperf_disk_busy, parse_windows_host_metadata, quote_windows_arg,
    ticks_100ns_to_seconds, validate_windows_page_cache, windows_capabilities,
};

/// Point-in-time Job Object sample used by Windows warm adapter containment (#4719).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowsJobSnapshot {
    /// Cumulative whole-job user CPU time (100 ns ticks).
    pub total_user_ticks: i64,
    /// Cumulative whole-job kernel CPU time (100 ns ticks).
    pub total_kernel_ticks: i64,
    /// Whether `JobObjectBasicAccountingInformation` succeeded.
    pub saw_accounting: bool,
    /// Active processes currently in the Job Object.
    pub active_processes: u32,
    /// Live PIDs listed by `JobObjectBasicProcessIdList`.
    pub live_pids: Vec<u32>,
    /// Sum of per-PID `PrivateWorkingSetSize` across all live Job Object descendants.
    pub sum_private_working_set_bytes: u64,
    /// Peak job commit memory (`PeakJobMemoryUsed`).
    pub peak_job_memory_bytes: Option<u64>,
}

/// Cross-platform per-trial delta tracker for Windows warm adapter sessions
/// backed by Win32 Job Objects and descendant working-set walks (#4719).
#[derive(Clone, Debug, Default)]
pub struct WindowsWarmTrialTracker {
    baseline_user_ticks: i64,
    baseline_kernel_ticks: i64,
    latest_user_ticks: i64,
    latest_kernel_ticks: i64,
    saw_cpu: bool,
    peak_private_working_set_bytes: u64,
    peak_job_memory_bytes: Option<u64>,
    ram_gb_seconds: f64,
    memory_samples: u64,
    max_processes: u32,
}

struct WindowsUsageParts {
    cpu: crate::types::Metric<crate::types::CpuUsage>,
    peak_memory_bytes: crate::types::Metric<u64>,
    private_working_set_bytes: crate::types::Metric<u64>,
    max_rss_bytes: crate::types::Metric<u64>,
    ram_gb_seconds: f64,
    memory_samples: u64,
    processes_observed: u32,
    wall_seconds: f64,
}

fn build_windows_process_tree_usage(parts: WindowsUsageParts) -> crate::types::ProcessTreeUsage {
    use crate::types::{MemorySample, Metric, MissingReason, ProcessTreeUsage};

    let ram_metric = if parts.memory_samples > 0 {
        Metric::Measured(parts.ram_gb_seconds)
    } else {
        Metric::Missing(MissingReason::NoSamplesCollected {})
    };
    ProcessTreeUsage {
        cpu: parts.cpu,
        peak_memory_bytes: parts.peak_memory_bytes,
        ram_gb_seconds: ram_metric,
        memory_samples: parts.memory_samples,
        memory_sample: MemorySample {
            sum_pss_bytes: Metric::Unsupported,
            sum_uss_bytes: Metric::Unsupported,
            rss_anon_bytes: Metric::Unsupported,
            cgroup_working_set_bytes: Metric::Unsupported,
            cgroup_peak_bytes: Metric::Unsupported,
            phys_footprint_bytes: Metric::Unsupported,
            private_working_set_bytes: parts.private_working_set_bytes,
            max_rss_bytes: parts.max_rss_bytes,
            idle_memory_bytes: Metric::NotApplicable,
        },
        processes_observed: parts.processes_observed.max(1),
        wall_seconds: parts.wall_seconds,
    }
}

impl WindowsWarmTrialTracker {
    /// Anchors a warm trial tracker to the Job Object snapshot captured right
    /// before the trial begins.
    #[must_use]
    pub fn with_baseline(baseline: &WindowsJobSnapshot) -> Self {
        let mut tracker = Self {
            baseline_user_ticks: baseline.total_user_ticks,
            baseline_kernel_ticks: baseline.total_kernel_ticks,
            latest_user_ticks: baseline.total_user_ticks,
            latest_kernel_ticks: baseline.total_kernel_ticks,
            saw_cpu: baseline.saw_accounting,
            ..Self::default()
        };
        tracker.record_snapshot(baseline, 0.0);
        tracker
    }

    /// Incorporates one periodic Job Object + descendant working-set snapshot.
    pub fn record_snapshot(&mut self, snap: &WindowsJobSnapshot, dt: f64) {
        if snap.saw_accounting {
            self.saw_cpu = true;
            self.latest_user_ticks = self.latest_user_ticks.max(snap.total_user_ticks);
            self.latest_kernel_ticks = self.latest_kernel_ticks.max(snap.total_kernel_ticks);
        }
        let pid_count = u32::try_from(snap.live_pids.len()).unwrap_or(u32::MAX);
        self.max_processes = self.max_processes.max(snap.active_processes.max(pid_count));
        if let Some(peak) = snap.peak_job_memory_bytes {
            self.peak_job_memory_bytes = Some(
                self.peak_job_memory_bytes
                    .map_or(peak, |prev| prev.max(peak)),
            );
        }
        if snap.sum_private_working_set_bytes > 0 {
            self.peak_private_working_set_bytes = self
                .peak_private_working_set_bytes
                .max(snap.sum_private_working_set_bytes);
            self.ram_gb_seconds +=
                crate::platform::accumulate_ram_gb_seconds(snap.sum_private_working_set_bytes, dt);
            self.memory_samples = self.memory_samples.saturating_add(1);
        }
    }

    /// Finalizes tagged [`crate::types::ProcessTreeUsage`] for this warm trial.
    #[must_use]
    pub fn into_usage(self, wall_seconds: f64) -> crate::types::ProcessTreeUsage {
        use crate::types::{Metric, MissingReason};

        let cpu = if self.saw_cpu {
            let delta_user = self
                .latest_user_ticks
                .saturating_sub(self.baseline_user_ticks)
                .max(0);
            let delta_kernel = self
                .latest_kernel_ticks
                .saturating_sub(self.baseline_kernel_ticks)
                .max(0);
            Metric::Measured(job_cpu_usage(delta_user, delta_kernel))
        } else {
            Metric::Missing(MissingReason::NoSamplesCollected {})
        };
        let private_working_set_bytes = if self.memory_samples > 0 {
            Metric::Measured(self.peak_private_working_set_bytes)
        } else {
            Metric::Missing(MissingReason::NoSamplesCollected {})
        };
        let max_rss_bytes = self.peak_job_memory_bytes.map_or(
            Metric::Missing(MissingReason::NoSamplesCollected {}),
            Metric::Measured,
        );
        let peak_memory_bytes = if self.memory_samples > 0 {
            Metric::Measured(self.peak_private_working_set_bytes)
        } else {
            max_rss_bytes.clone()
        };
        build_windows_process_tree_usage(WindowsUsageParts {
            cpu,
            peak_memory_bytes,
            private_working_set_bytes,
            max_rss_bytes,
            ram_gb_seconds: self.ram_gb_seconds,
            memory_samples: self.memory_samples,
            processes_observed: self.max_processes,
            wall_seconds,
        })
    }
}

#[cfg(target_os = "windows")]
#[expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench Windows backend is synchronous and invokes Win32 Job Objects, probes, and blocking sleeps (STYLE.md)"
)]
#[expect(
    unsafe_code,
    reason = "Windows Job Object isolation, suspended process launch, hard affinity masks, whole-job accounting, and system probes require Win32 FFI (STYLE.md)"
)]
mod native {
    use std::collections::{BTreeMap, BTreeSet};
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_MORE_DATA, FALSE, FILETIME, GetLastError, HANDLE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_AFFINITY,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
        JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectBasicAccountingInformation, JobObjectBasicProcessIdList,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
        TerminateJobObject,
    };
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX2,
    };
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
        GetExitCodeProcess, GetSystemTimes, OpenProcess, PROCESS_INFORMATION,
        PROCESS_QUERY_LIMITED_INFORMATION, ResumeThread, STARTUPINFOW, TerminateProcess,
        WaitForSingleObject,
    };

    use crate::backend::{HostBackend, IdentityContext};
    use crate::identity::{HostIdentity, HostSystemMetadata, format_utc_now};
    use crate::platform::windows::parse::{
        SystemTimesTicks, build_affinity_mask, build_windows_command_line,
        compute_system_cpu_idle_percent, evaluate_windows_memory_commit, job_cpu_usage,
        parse_typeperf_disk_busy, parse_windows_host_metadata, validate_windows_page_cache,
        windows_capabilities,
    };
    use crate::platform::{accumulate_ram_gb_seconds, read_through_file};
    use crate::types::{
        CommandSpec, CpuUsage, HostCapabilities, HostError, HostProbe, MemorySample, Metric,
        MissingReason, OptionalCapabilityState, PageCacheMode, ProcessTreeUsage, RunTermination,
        ThermalState, TransparentHugePagesState, WorkloadRun,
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

        fn build_identity(&self, ctx: &IdentityContext) -> Result<HostIdentity, HostError> {
            let caps = self.capabilities();
            let probe = self.probe()?;
            let physical_memory_bytes = read_memory_status().map(|s| s.ullTotalPhys);
            let combined = read_cmd_stdout(
                "powershell",
                &[
                    "-NoProfile",
                    "-Command",
                    concat!(
                        "(Get-CimInstance Win32_Processor | Select-Object -First 1 -ExpandProperty Name); ",
                        "(Get-CimInstance Win32_OperatingSystem | ForEach-Object { \"$($_.Caption) $($_.Version)\" }); ",
                        "(Get-CimInstance Win32_ComputerSystem | Select-Object -ExpandProperty Model)"
                    ),
                ],
            );
            let (cpu_model, os_version, hardware) =
                parse_windows_host_metadata(combined.as_deref());

            let hostname = std::env::var("COMPUTERNAME")
                .ok()
                .filter(|s| !s.trim().is_empty());

            Ok(HostIdentity::from_parts(
                HostSystemMetadata {
                    hardware,
                    os: os_version.clone(),
                    kernel: os_version,
                    arch: std::env::consts::ARCH.to_owned(),
                    cpu_model,
                    cpu_stepping: None,
                    cpu_microcode: None,
                    logical_cpus: std::thread::available_parallelism()
                        .map_or(1, std::num::NonZero::get),
                    physical_memory_bytes,
                    smt_enabled: None,
                    numa_nodes: None,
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
            validate_windows_page_cache(mode, false)?;
            if mode == PageCacheMode::Warm {
                read_through_file(executable)?;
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
        process: HANDLE,
        reaped: bool,
    }

    impl JobGuard {
        fn try_wait(&mut self) -> Result<Option<RunTermination>, HostError> {
            // SAFETY: `self.process` is a valid Win32 process handle owned by this guard.
            let wait_rc = unsafe { WaitForSingleObject(self.process, 0) };
            if wait_rc != WAIT_OBJECT_0 {
                return Ok(None);
            }
            let mut exit_code: u32 = 0;
            // SAFETY: `self.process` has exited and `exit_code` is writable.
            let ok = unsafe { GetExitCodeProcess(self.process, &raw mut exit_code) };
            self.reaped = true;
            if ok == FALSE {
                return Err(HostError::Io {
                    context: "reading workload exit code on Windows".to_owned(),
                    source: std::io::Error::last_os_error(),
                });
            }
            Ok(Some(RunTermination::Exited {
                code: Some(exit_code.cast_signed()),
            }))
        }

        fn terminate_job(&mut self) -> u32 {
            // SAFETY: `self.job` is a valid Win32 Job Object handle owned by this guard.
            let _ = unsafe { TerminateJobObject(self.job, 1) };
            // SAFETY: `self.process` is a valid Win32 process handle owned by this guard;
            // terminating it directly prevents a hang if job assignment did not occur.
            let _ = unsafe { TerminateProcess(self.process, 1) };
            if !self.reaped {
                // SAFETY: bounded wait reaps the terminated root process without risking an indefinite hang.
                let _ = unsafe { WaitForSingleObject(self.process, 5_000) };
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
            // SAFETY: `self.process` and `self.job` are owned exclusively by this guard;
            // closing `self.job` triggers `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
            unsafe {
                CloseHandle(self.process);
                CloseHandle(self.job);
            }
        }
    }

    #[derive(Default)]
    struct JobAccumulator {
        cpu: CpuUsage,
        saw_cpu: bool,
        peak_job_memory_bytes: Option<u64>,
        peak_private_working_set_bytes: u64,
        ram_gb_seconds: f64,
        memory_samples: u64,
        max_processes: u32,
        seen_pids: BTreeSet<u32>,
    }

    impl JobAccumulator {
        fn sample(&mut self, job: HANDLE, dt: f64) {
            if let Some(acct) = query_job_accounting(job) {
                let usage = job_cpu_usage(acct.TotalUserTime, acct.TotalKernelTime);
                self.saw_cpu = true;
                self.cpu.user_seconds = self.cpu.user_seconds.max(usage.user_seconds);
                self.cpu.system_seconds = self.cpu.system_seconds.max(usage.system_seconds);
                self.max_processes = self
                    .max_processes
                    .max(acct.TotalProcesses.max(acct.ActiveProcesses));
            }
            if let Some(peak) = query_job_peak_memory(job) {
                self.peak_job_memory_bytes = Some(
                    self.peak_job_memory_bytes
                        .map_or(peak, |prev| prev.max(peak)),
                );
            }

            let pids = query_job_pids(job);
            let mut sum_private_ws = 0u64;
            for pid in pids {
                self.seen_pids.insert(pid);
                sum_private_ws = sum_private_ws.saturating_add(read_pid_private_working_set(pid));
            }
            if sum_private_ws > 0 {
                self.peak_private_working_set_bytes =
                    self.peak_private_working_set_bytes.max(sum_private_ws);
                self.ram_gb_seconds += accumulate_ram_gb_seconds(sum_private_ws, dt);
                self.memory_samples = self.memory_samples.saturating_add(1);
            }
        }

        fn into_usage(self, wall_seconds: f64) -> ProcessTreeUsage {
            let observed = u32::try_from(self.seen_pids.len())
                .unwrap_or(u32::MAX)
                .max(self.max_processes)
                .max(1);
            let cpu = if self.saw_cpu {
                Metric::Measured(self.cpu)
            } else {
                Metric::Missing(MissingReason::NoSamplesCollected {})
            };
            let private_working_set_bytes = if self.memory_samples > 0 {
                Metric::Measured(self.peak_private_working_set_bytes)
            } else {
                Metric::Missing(MissingReason::NoSamplesCollected {})
            };
            let max_rss_bytes = self.peak_job_memory_bytes.map_or(
                Metric::Missing(MissingReason::NoSamplesCollected {}),
                Metric::Measured,
            );
            let peak_opt = match (
                self.peak_job_memory_bytes,
                (self.memory_samples > 0).then_some(self.peak_private_working_set_bytes),
            ) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) | (None, Some(a)) => Some(a),
                (None, None) => None,
            };
            let peak_memory_bytes = peak_opt.map_or(
                Metric::Missing(MissingReason::NoSamplesCollected {}),
                Metric::Measured,
            );
            super::build_windows_process_tree_usage(super::WindowsUsageParts {
                cpu,
                peak_memory_bytes,
                private_working_set_bytes,
                max_rss_bytes,
                ram_gb_seconds: self.ram_gb_seconds,
                memory_samples: self.memory_samples,
                processes_observed: observed,
                wall_seconds,
            })
        }
    }

    fn create_configured_job(pinned_cores: &[u32]) -> Result<HANDLE, HostError> {
        // SAFETY: creating an unnamed Job Object with default security attributes.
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

        let size = u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()).unwrap_or(0);
        // SAFETY: `job` is a valid open Job Object handle and `limits` holds `size` valid bytes.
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
            // SAFETY: closing the handle we just created on error.
            unsafe {
                CloseHandle(job);
            }
            return Err(HostError::Io {
                context: "SetInformationJobObject(kill-on-close + affinity)".to_owned(),
                source,
            });
        }
        Ok(job)
    }

    fn encode_wide_nul(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn build_unicode_env_block(extra: &BTreeMap<String, String>) -> Vec<u16> {
        let mut merged: BTreeMap<String, String> = std::env::vars().collect();
        for (k, v) in extra {
            merged.insert(k.clone(), v.clone());
        }
        let mut block = Vec::new();
        for (k, v) in merged {
            block.extend(OsStr::new(&k).encode_wide());
            block.push(u16::from(b'='));
            block.extend(OsStr::new(&v).encode_wide());
            block.push(0);
        }
        if block.is_empty() {
            block.push(0);
        }
        block.push(0);
        block
    }

    fn spawn_suspended_in_job(spec: &CommandSpec, job: HANDLE) -> Result<HANDLE, HostError> {
        let app_wide = encode_wide_nul(spec.program.as_os_str());
        let cmd_str = build_windows_command_line(&spec.program.to_string_lossy(), &spec.args);
        let mut cmd_wide = encode_wide_nul(OsStr::new(&cmd_str));
        let work_dir_wide = spec.cwd.as_deref().map(|p| encode_wide_nul(p.as_os_str()));
        let env_block = build_unicode_env_block(&spec.env);

        // SAFETY: zero-initialized `STARTUPINFOW` populated below.
        let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
        startup.cb = u32::try_from(size_of::<STARTUPINFOW>()).unwrap_or(0);
        // SAFETY: zero-initialized `PROCESS_INFORMATION` populated by `CreateProcessW`.
        let mut proc_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

        let flags = CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW;
        // SAFETY: all wide buffers remain alive across `CreateProcessW`.
        let created = unsafe {
            CreateProcessW(
                app_wide.as_ptr(),
                cmd_wide.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                FALSE,
                flags,
                env_block.as_ptr().cast(),
                work_dir_wide.as_ref().map_or(std::ptr::null(), Vec::as_ptr),
                &raw const startup,
                &raw mut proc_info,
            )
        };
        if created == FALSE {
            return Err(HostError::Io {
                context: format!("spawning `{}` suspended on Windows", spec.program.display()),
                source: std::io::Error::last_os_error(),
            });
        }

        // Assign while suspended so no descendant can escape the Job Object or affinity mask.
        // SAFETY: `job` and `proc_info.hProcess` are valid open Win32 handles.
        if unsafe { AssignProcessToJobObject(job, proc_info.hProcess) } == FALSE {
            let source = std::io::Error::last_os_error();
            // SAFETY: kill and close the suspended child so it never leaks or hangs.
            unsafe {
                let _ = TerminateProcess(proc_info.hProcess, 1);
                let _ = WaitForSingleObject(proc_info.hProcess, 5_000);
                CloseHandle(proc_info.hThread);
                CloseHandle(proc_info.hProcess);
            }
            return Err(HostError::Io {
                context: "AssignProcessToJobObject".to_owned(),
                source,
            });
        }

        // SAFETY: process is now assigned to the Job Object; resume its primary thread.
        let resumed = unsafe { ResumeThread(proc_info.hThread) };
        // SAFETY: primary thread handle is no longer needed after `ResumeThread`.
        unsafe {
            CloseHandle(proc_info.hThread);
        }
        if resumed == u32::MAX {
            let source = std::io::Error::last_os_error();
            // SAFETY: terminate and reap the suspended process before closing its handle on error.
            unsafe {
                let _ = TerminateProcess(proc_info.hProcess, 1);
                let _ = WaitForSingleObject(proc_info.hProcess, 5_000);
                CloseHandle(proc_info.hProcess);
            }
            return Err(HostError::Io {
                context: "ResumeThread".to_owned(),
                source,
            });
        }
        Ok(proc_info.hProcess)
    }

    fn run_in_job_object(spec: &CommandSpec) -> Result<WorkloadRun, HostError> {
        let job = create_configured_job(&spec.pinned_cores)?;
        let process = match spawn_suspended_in_job(spec, job) {
            Ok(handle) => handle,
            Err(err) => {
                // SAFETY: closing job handle when suspended spawn or job assignment failed.
                unsafe {
                    CloseHandle(job);
                }
                return Err(err);
            }
        };

        let mut guard = JobGuard {
            job,
            process,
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

            if let Some(term) = guard.try_wait()? {
                acc.sample(guard.job, 0.0);
                break term;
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
        let header_offset = std::mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList);
        let word_size = size_of::<usize>();
        let header_words = header_offset.div_ceil(word_size);
        let mut capacity: usize = 256;

        for attempt in 0..2 {
            let mut words = vec![0usize; header_words.saturating_add(capacity)];
            let Ok(byte_len) = u32::try_from(words.len().saturating_mul(word_size)) else {
                return Vec::new();
            };
            // SAFETY: `words` is aligned to `usize` (>= alignment of `JOBOBJECT_BASIC_PROCESS_ID_LIST`)
            // and holds `byte_len` writable bytes.
            let ok = unsafe {
                QueryInformationJobObject(
                    job,
                    JobObjectBasicProcessIdList,
                    words.as_mut_ptr().cast(),
                    byte_len,
                    std::ptr::null_mut(),
                )
            };
            // SAFETY: `words` begins with a populated `JOBOBJECT_BASIC_PROCESS_ID_LIST` header
            // whenever `QueryInformationJobObject` succeeds or returns `ERROR_MORE_DATA`.
            let header = unsafe {
                words
                    .as_ptr()
                    .cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>()
                    .read()
            };
            let assigned = usize::try_from(header.NumberOfAssignedProcesses).unwrap_or(0);
            let listed = usize::try_from(header.NumberOfProcessIdsInList)
                .unwrap_or(0)
                .min(capacity);

            if ok == FALSE {
                // SAFETY: `GetLastError` reads thread-local Win32 error state.
                let err = unsafe { GetLastError() };
                if err == ERROR_MORE_DATA && attempt == 0 && assigned > capacity {
                    capacity = assigned.saturating_add(16);
                    continue;
                }
                if err != ERROR_MORE_DATA {
                    return Vec::new();
                }
            }

            return words[header_words..header_words.saturating_add(listed)]
                .iter()
                .filter_map(|&raw| u32::try_from(raw).ok().filter(|&pid| pid > 0))
                .collect();
        }
        Vec::new()
    }

    fn read_pid_private_working_set(pid: u32) -> u64 {
        // SAFETY: opening process with read-only limited information access.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) };
        if handle.is_null() {
            return 0;
        }
        // SAFETY: an all-zero `PROCESS_MEMORY_COUNTERS_EX2` is valid.
        let mut counters: PROCESS_MEMORY_COUNTERS_EX2 = unsafe { std::mem::zeroed() };
        let size = u32::try_from(size_of::<PROCESS_MEMORY_COUNTERS_EX2>()).unwrap_or(0);
        counters.cb = size;
        // SAFETY: `handle` is valid and `counters` is writable with leading `PROCESS_MEMORY_COUNTERS` layout.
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
        u64::try_from(counters.PrivateWorkingSetSize).unwrap_or(0)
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

    pub(crate) fn create_warm_job(pinned_cores: &[u32]) -> Result<isize, HostError> {
        create_configured_job(pinned_cores).map(|job| job as isize)
    }

    pub(crate) fn assign_process_to_job(
        job_handle: isize,
        process_handle: *mut std::ffi::c_void,
    ) -> Result<(), HostError> {
        let job = job_handle as HANDLE;
        // SAFETY: `job` is a valid Job Object handle and `process_handle` is a live process handle.
        if unsafe { AssignProcessToJobObject(job, process_handle) } == FALSE {
            return Err(HostError::Io {
                context: "AssignProcessToJobObject for warm adapter".to_owned(),
                source: std::io::Error::last_os_error(),
            });
        }
        Ok(())
    }

    pub(crate) fn sample_job_snapshot(job_handle: isize) -> super::WindowsJobSnapshot {
        if job_handle == 0 {
            return super::WindowsJobSnapshot::default();
        }
        let job = job_handle as HANDLE;
        let mut snap = super::WindowsJobSnapshot::default();
        if let Some(acct) = query_job_accounting(job) {
            snap.saw_accounting = true;
            snap.total_user_ticks = acct.TotalUserTime;
            snap.total_kernel_ticks = acct.TotalKernelTime;
            snap.active_processes = acct.ActiveProcesses;
        }
        snap.peak_job_memory_bytes = query_job_peak_memory(job);
        let pids = query_job_pids(job);
        let mut sum_ws = 0u64;
        for &pid in &pids {
            sum_ws = sum_ws.saturating_add(read_pid_private_working_set(pid));
        }
        snap.live_pids = pids;
        snap.sum_private_working_set_bytes = sum_ws;
        snap
    }

    pub(crate) fn terminate_and_drain_job(job_handle: isize) -> u32 {
        if job_handle == 0 {
            return 0;
        }
        let job = job_handle as HANDLE;
        // SAFETY: `job` is a valid Job Object handle owned by the warm session.
        let _ = unsafe { TerminateJobObject(job, 1) };
        let settle_deadline = Instant::now() + Duration::from_millis(500);
        loop {
            let active = query_job_accounting(job).map_or(0, |a| a.ActiveProcesses);
            if active == 0 || Instant::now() >= settle_deadline {
                return active;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub(crate) fn close_job_handle(job_handle: isize) {
        if job_handle != 0 {
            // SAFETY: `job_handle` is closed exactly once on Drop, triggering kill-on-job-close.
            unsafe {
                let _ = CloseHandle(job_handle as HANDLE);
            }
        }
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
#[cfg(target_os = "windows")]
pub(crate) use native::{
    assign_process_to_job, close_job_handle, create_warm_job, sample_job_snapshot,
    terminate_and_drain_job,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Metric;

    #[test]
    fn windows_warm_trial_tracker_computes_job_cpu_delta_and_descendant_working_set() {
        const MIB: u64 = 1024 * 1024;
        let baseline = WindowsJobSnapshot {
            total_user_ticks: 10_000_000,  // 1.0s
            total_kernel_ticks: 2_000_000, // 0.2s
            saw_accounting: true,
            active_processes: 1,
            live_pids: vec![100],
            sum_private_working_set_bytes: 10 * MIB,
            peak_job_memory_bytes: Some(12 * MIB),
        };
        let mut tracker = WindowsWarmTrialTracker::with_baseline(&baseline);
        tracker.record_snapshot(
            &WindowsJobSnapshot {
                total_user_ticks: 14_000_000,  // +0.4s
                total_kernel_ticks: 3_000_000, // +0.1s
                saw_accounting: true,
                active_processes: 3,
                live_pids: vec![100, 200, 300],
                sum_private_working_set_bytes: 42 * MIB,
                peak_job_memory_bytes: Some(48 * MIB),
            },
            0.05,
        );
        let usage = tracker.into_usage(0.05);
        assert_eq!(usage.processes_observed, 3);
        assert_eq!(usage.peak_memory_bytes, Metric::Measured(42 * MIB));
        assert_eq!(
            usage.memory_sample.private_working_set_bytes,
            Metric::Measured(42 * MIB)
        );
        assert_eq!(
            usage.memory_sample.max_rss_bytes,
            Metric::Measured(48 * MIB)
        );
        let cpu = usage.cpu.copied_value().expect("measured job cpu delta");
        assert!((cpu.user_seconds - 0.4).abs() < 1e-9);
        assert!((cpu.system_seconds - 0.1).abs() < 1e-9);
    }
}
