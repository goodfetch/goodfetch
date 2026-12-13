//! Platform-specific Kennel measurement probes.
//!
//! All macOS-specific `proc_pid_rusage`, `macmon`, `os_signpost` log queries,
//! and `sysctl` identity probes are gated cleanly under `#[cfg(target_os = "macos")]`
//! so display-less Linux builds, tests, and Clippy remain 100% green. On
//! non-macOS hosts, live probe calls fail closed with [`ProbeError::UnsupportedPlatform`].

use thiserror::Error;

use super::parsers::{MachTimebase, MacmonSummary, ProfileKind, RusageSample};
use super::schema::{HostIdentityHard, HostIdentitySoft};

/// Fail-closed error from a native OS measurement probe.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum ProbeError {
    /// OS security policy or Hardened Runtime denied inspecting the target process or sensor.
    #[error("permission denied probing {probe}: {detail}")]
    PermissionDenied {
        /// Probe name (e.g. `proc_pid_rusage`, `macmon`).
        probe: String,
        /// Actionable OS error message.
        detail: String,
    },
    /// Target process was not running or exited before sampling completed.
    #[error("target process not found for {probe}: {detail}")]
    ProcessNotFound {
        /// Probe name.
        probe: String,
        /// Diagnostic detail.
        detail: String,
    },
    /// Probe succeeded in running but returned zero usable samples.
    #[error("zero samples returned by {probe}")]
    ZeroSamples {
        /// Probe name.
        probe: String,
    },
    /// Live macOS probes were requested on a non-macOS host.
    #[error("unsupported platform `{os}` for live macOS probe `{probe}`")]
    UnsupportedPlatform {
        /// Current OS (`std::env::consts::OS`).
        os: String,
        /// Probe name.
        probe: String,
    },
    /// External macOS tool (`macmon`, `log`, `pgrep`, `sysctl`) failed to run or parse.
    #[error("probe `{probe}` failed: {detail}")]
    ToolFailed {
        /// Probe name.
        probe: String,
        /// Underlying failure detail.
        detail: String,
    },
}

#[cfg(target_os = "macos")]
pub use platform_macos::{
    LaunchSignpost, capture_host_identity, collect_macmon_samples, collect_os_signpost_ndjson,
    discover_kennel_pids, host_mach_timebase, sample_pid_rusage,
};

#[cfg(not(target_os = "macos"))]
pub use platform_unsupported::{
    LaunchSignpost, capture_host_identity, collect_macmon_samples, collect_os_signpost_ndjson,
    discover_kennel_pids, host_mach_timebase, sample_pid_rusage,
};

#[cfg(target_os = "macos")]
mod platform_macos {
    use std::collections::BTreeMap;
    use std::ffi::{CStr, c_char, c_void};
    use std::io::ErrorKind;
    use std::mem::MaybeUninit;
    use std::process::Command;
    use std::sync::OnceLock;
    use std::time::Instant;

    use super::{
        HostIdentityHard, HostIdentitySoft, MachTimebase, MacmonSummary, ProbeError, ProfileKind,
        RusageSample,
    };
    use crate::measure::parsers::parse_macmon_ndjson;
    use crate::measure::schema::{OptimizationFlag, PgoDisclosure, TransparentHugePagesState};

    const OS_SIGNPOST_INTERVAL_BEGIN: u8 = 0x01;
    const OS_SIGNPOST_INTERVAL_END: u8 = 0x02;
    const SIGNPOST_SUBSYSTEM: &CStr = c"dev.goodfetch.kennel";
    const SIGNPOST_CATEGORY: &CStr = c"launch";
    const SIGNPOST_NAME: &CStr = c"launch_to_tray";

    #[expect(
        unsafe_code,
        reason = "macOS libSystem os_signpost C ABI has no safe std wrapper"
    )]
    unsafe extern "C" {
        static __dso_handle: u8;
        fn os_log_create(subsystem: *const c_char, category: *const c_char) -> *mut c_void;
        fn os_signpost_enabled(log: *mut c_void) -> bool;
        fn os_signpost_id_generate(log: *mut c_void) -> u64;
        fn _os_signpost_emit_with_name_impl(
            dso: *const c_void,
            log: *mut c_void,
            r#type: u8,
            spid: u64,
            name: *const c_char,
            format: *const c_char,
            buf: *const u8,
            size: u32,
        );
        fn os_release(object: *mut c_void);
    }

    /// macOS `os_signpost` launch-to-tray interval guard (`dev.goodfetch.kennel`,
    /// category `launch`, name `launch_to_tray`).
    #[derive(Debug)]
    pub struct LaunchSignpost {
        log: *mut c_void,
        spid: u64,
        format: &'static CStr,
        finished: bool,
    }

    impl LaunchSignpost {
        /// Emits the `os_signpost` interval begin for tray launch.
        #[expect(
            unsafe_code,
            reason = "calls macOS libSystem os_log_create / os_signpost_id_generate / _os_signpost_emit_with_name_impl"
        )]
        pub fn begin(profile: ProfileKind) -> Self {
            let format = match profile {
                ProfileKind::Empty => c"launch_kind=cold profile_kind=empty",
                ProfileKind::Returning => c"launch_kind=cold profile_kind=returning",
            };
            // SAFETY: Static NUL-terminated CStr pointers remain valid for the call.
            let log =
                unsafe { os_log_create(SIGNPOST_SUBSYSTEM.as_ptr(), SIGNPOST_CATEGORY.as_ptr()) };
            if log.is_null() {
                return Self {
                    log,
                    spid: 0,
                    format,
                    finished: true,
                };
            }
            // SAFETY: `log` is a valid non-null `os_log_t` returned by `os_log_create`.
            let enabled = unsafe { os_signpost_enabled(log) };
            if !enabled {
                // SAFETY: `log` was created by `os_log_create` and is released once.
                unsafe { os_release(log) };
                return Self {
                    log: std::ptr::null_mut(),
                    spid: 0,
                    format,
                    finished: true,
                };
            }
            // SAFETY: `log` is valid and non-null.
            let spid = unsafe { os_signpost_id_generate(log) };
            let empty_buf = [0u8; 2];
            // SAFETY: `__dso_handle`, `log`, static CStr literals, and `empty_buf` (2 bytes,
            // zero format arguments) satisfy libSystem's `_os_signpost_emit_with_name_impl` contract.
            unsafe {
                _os_signpost_emit_with_name_impl(
                    std::ptr::addr_of!(__dso_handle).cast::<c_void>(),
                    log,
                    OS_SIGNPOST_INTERVAL_BEGIN,
                    spid,
                    SIGNPOST_NAME.as_ptr(),
                    format.as_ptr(),
                    empty_buf.as_ptr(),
                    2,
                );
            }
            Self {
                log,
                spid,
                format,
                finished: false,
            }
        }

        /// Emits the matching `os_signpost` interval end (idempotent).
        #[expect(
            unsafe_code,
            reason = "calls macOS libSystem _os_signpost_emit_with_name_impl for interval end"
        )]
        pub fn finish(&mut self) {
            if self.finished || self.log.is_null() {
                return;
            }
            self.finished = true;
            let empty_buf = [0u8; 2];
            // SAFETY: `self.log` is a valid `os_log_t` owned by `self` until `Drop`;
            // static CStr literals and 2-byte zero-arg buffer satisfy libSystem's contract.
            unsafe {
                _os_signpost_emit_with_name_impl(
                    std::ptr::addr_of!(__dso_handle).cast::<c_void>(),
                    self.log,
                    OS_SIGNPOST_INTERVAL_END,
                    self.spid,
                    SIGNPOST_NAME.as_ptr(),
                    self.format.as_ptr(),
                    empty_buf.as_ptr(),
                    2,
                );
            }
        }
    }

    impl Drop for LaunchSignpost {
        #[expect(
            unsafe_code,
            reason = "releases the os_log_t handle created by os_log_create"
        )]
        fn drop(&mut self) {
            if !self.log.is_null() {
                // SAFETY: `self.log` was created by `os_log_create` and is released once on drop.
                unsafe { os_release(self.log) };
                self.log = std::ptr::null_mut();
            }
        }
    }

    /// Reads one `proc_pid_rusage` (`RUSAGE_INFO_V4`) snapshot for `pid`.
    ///
    /// Fails closed on `EPERM`/`EACCES` ([`ProbeError::PermissionDenied`]) or
    /// `ESRCH` ([`ProbeError::ProcessNotFound`]) — never returning zeroed values.
    #[expect(
        unsafe_code,
        reason = "macOS libproc proc_pid_rusage has no safe std wrapper and is required for Hardened Runtime phys_footprint and idlew telemetry"
    )]
    pub fn sample_pid_rusage(pid: u32) -> Result<RusageSample, ProbeError> {
        let pid_i32 = i32::try_from(pid).map_err(|_| ProbeError::ProcessNotFound {
            probe: "proc_pid_rusage".to_owned(),
            detail: format!("pid {pid} exceeds i32::MAX"),
        })?;
        let mut info = MaybeUninit::<libc::rusage_info_v4>::zeroed();
        // SAFETY: `info` points to valid, properly aligned storage for
        // `libc::rusage_info_v4`, matching `libc::RUSAGE_INFO_V4`.
        let rc = unsafe {
            libc::proc_pid_rusage(
                pid_i32,
                libc::RUSAGE_INFO_V4,
                info.as_mut_ptr().cast::<libc::rusage_info_t>(),
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            let raw = err.raw_os_error();
            return Err(match raw {
                Some(libc::EPERM | libc::EACCES) => ProbeError::PermissionDenied {
                    probe: "proc_pid_rusage".to_owned(),
                    detail: format!("pid {pid}: {err}"),
                },
                Some(libc::ESRCH) => ProbeError::ProcessNotFound {
                    probe: "proc_pid_rusage".to_owned(),
                    detail: format!("pid {pid}: {err}"),
                },
                _ => ProbeError::ToolFailed {
                    probe: "proc_pid_rusage".to_owned(),
                    detail: format!("pid {pid}: {err}"),
                },
            });
        }
        // SAFETY: `proc_pid_rusage` returned 0 and fully initialized `info`.
        let info = unsafe { info.assume_init() };
        let timestamp_ns = monotonic_now_ns();
        Ok(RusageSample {
            timestamp_ns,
            phys_footprint_bytes: info.ri_phys_footprint,
            user_time_ns: mach_time_to_ns(info.ri_user_time)?,
            system_time_ns: mach_time_to_ns(info.ri_system_time)?,
            pkg_idle_wakeups: info.ri_pkg_idle_wkups,
            interrupt_wakeups: info.ri_interrupt_wkups,
        })
    }

    /// Queries macOS `mach_timebase_info`, failing closed on kernel error or
    /// invalid zero numerator/denominator.
    #[expect(
        unsafe_code,
        reason = "macOS mach_timebase_info converts Mach absolute time ticks from proc_pid_rusage and os_signpost to nanoseconds"
    )]
    #[expect(
        deprecated,
        reason = "uses libc::mach_timebase_info directly to avoid adding a mach2 dependency to the standalone Kennel workspace"
    )]
    pub fn host_mach_timebase() -> Result<MachTimebase, ProbeError> {
        let mut info = MaybeUninit::<libc::mach_timebase_info_data_t>::zeroed();
        // SAFETY: `info` is valid aligned storage for `mach_timebase_info_data_t`.
        let rc = unsafe { libc::mach_timebase_info(info.as_mut_ptr()) };
        if rc != 0 {
            return Err(ProbeError::ToolFailed {
                probe: "mach_timebase_info".to_owned(),
                detail: format!("mach_timebase_info returned kern_return_t {rc}"),
            });
        }
        // SAFETY: `mach_timebase_info` succeeded and initialized `info`.
        let info = unsafe { info.assume_init() };
        if info.denom == 0 || info.numer == 0 {
            return Err(ProbeError::ToolFailed {
                probe: "mach_timebase_info".to_owned(),
                detail: format!(
                    "invalid mach_timebase_info ratio {}/{}",
                    info.numer, info.denom
                ),
            });
        }
        Ok(MachTimebase {
            numerator: info.numer,
            denominator: info.denom,
        })
    }

    fn mach_time_to_ns(ticks: u64) -> Result<u64, ProbeError> {
        let timebase = host_mach_timebase()?;
        timebase
            .scale_ticks(ticks)
            .map_err(|err| ProbeError::ToolFailed {
                probe: "mach_timebase_info".to_owned(),
                detail: err.to_string(),
            })
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "standalone measurement CLI timestamps real monotonic sample points via Instant"
    )]
    fn monotonic_now_ns() -> u64 {
        static MONOTONIC_EPOCH: OnceLock<Instant> = OnceLock::new();
        let elapsed = MONOTONIC_EPOCH.get_or_init(Instant::now).elapsed();
        u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
    }

    /// Discovers running `goodfetch-kennel` PIDs using `/usr/bin/pgrep -x`.
    #[expect(
        clippy::disallowed_methods,
        reason = "standalone synchronous measurement CLI runs pgrep to locate running Kennel processes"
    )]
    pub fn discover_kennel_pids() -> Result<Vec<u32>, ProbeError> {
        let output = Command::new("/usr/bin/pgrep")
            .args(["-x", "goodfetch-kennel"])
            .output()
            .map_err(|err| ProbeError::ToolFailed {
                probe: "pgrep".to_owned(),
                detail: err.to_string(),
            })?;
        if !output.status.success() {
            return Err(ProbeError::ProcessNotFound {
                probe: "pgrep".to_owned(),
                detail: "no running `goodfetch-kennel` process found".to_owned(),
            });
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let pids: Vec<u32> = stdout
            .lines()
            .filter_map(|line| line.trim().parse::<u32>().ok())
            .collect();
        if pids.is_empty() {
            return Err(ProbeError::ProcessNotFound {
                probe: "pgrep".to_owned(),
                detail: "pgrep returned no parseable PIDs".to_owned(),
            });
        }
        Ok(pids)
    }

    /// Runs `macmon pipe -s <samples> -i <interval_ms>` and parses power/thermal annotations.
    #[expect(
        clippy::disallowed_methods,
        reason = "standalone synchronous measurement CLI invokes macmon for Apple Silicon power/thermal telemetry"
    )]
    pub fn collect_macmon_samples(
        samples: usize,
        interval_ms: u64,
    ) -> Result<MacmonSummary, ProbeError> {
        let sample_count = samples.max(1);
        let output = Command::new("macmon")
            .args([
                "pipe",
                "-s",
                &sample_count.to_string(),
                "-i",
                &interval_ms.max(100).to_string(),
            ])
            .output()
            .map_err(|err| match err.kind() {
                ErrorKind::PermissionDenied => ProbeError::PermissionDenied {
                    probe: "macmon".to_owned(),
                    detail: err.to_string(),
                },
                _ => ProbeError::ToolFailed {
                    probe: "macmon".to_owned(),
                    detail: err.to_string(),
                },
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            if stderr.to_ascii_lowercase().contains("permission")
                || stderr.to_ascii_lowercase().contains("denied")
                || stderr.to_ascii_lowercase().contains("not permitted")
            {
                return Err(ProbeError::PermissionDenied {
                    probe: "macmon".to_owned(),
                    detail: stderr,
                });
            }
            return Err(ProbeError::ToolFailed {
                probe: "macmon".to_owned(),
                detail: format!("macmon exited with {}: {stderr}", output.status),
            });
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        parse_macmon_ndjson(&stdout).map_err(|err| ProbeError::ToolFailed {
            probe: "macmon".to_owned(),
            detail: err.to_string(),
        })
    }

    /// Queries macOS unified logging for `os_signpost` launch intervals over the last `window`.
    #[expect(
        clippy::disallowed_methods,
        reason = "standalone synchronous measurement CLI queries /usr/bin/log for os_signpost intervals"
    )]
    pub fn collect_os_signpost_ndjson(last_window: &str) -> Result<String, ProbeError> {
        let output = Command::new("/usr/bin/log")
            .args([
                "show",
                "--style",
                "ndjson",
                "--signpost",
                "--last",
                last_window,
                "--predicate",
                "subsystem == \"dev.goodfetch.kennel\" AND category == \"launch\"",
            ])
            .output()
            .map_err(|err| match err.kind() {
                ErrorKind::PermissionDenied => ProbeError::PermissionDenied {
                    probe: "os_signpost".to_owned(),
                    detail: err.to_string(),
                },
                _ => ProbeError::ToolFailed {
                    probe: "os_signpost".to_owned(),
                    detail: err.to_string(),
                },
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            if stderr.to_ascii_lowercase().contains("permission")
                || stderr.to_ascii_lowercase().contains("denied")
            {
                return Err(ProbeError::PermissionDenied {
                    probe: "os_signpost".to_owned(),
                    detail: stderr,
                });
            }
            return Err(ProbeError::ToolFailed {
                probe: "os_signpost".to_owned(),
                detail: format!("log show exited with {}: {stderr}", output.status),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Captures macOS [`HostIdentityHard`] and [`HostIdentitySoft`] via `sysctl` and `sw_vers`.
    pub fn capture_host_identity(
        reproduction_command: String,
    ) -> (HostIdentityHard, HostIdentitySoft) {
        let product_version = command_stdout("/usr/bin/sw_vers", &["-productVersion"])
            .unwrap_or_else(|| "unknown".to_owned());
        let build_version = command_stdout("/usr/bin/sw_vers", &["-buildVersion"]);
        let os = match build_version {
            Some(build) => format!("macOS {product_version} ({build})"),
            None => format!("macOS {product_version}"),
        };
        let kernel =
            command_stdout("/usr/bin/uname", &["-sr"]).unwrap_or_else(|| "Darwin".to_owned());
        let cpu_model =
            sysctl_string("machdep.cpu.brand_string").unwrap_or_else(|| "Apple Silicon".to_owned());
        let hardware =
            sysctl_string("hw.model").unwrap_or_else(|| "Mac (unknown model)".to_owned());
        let logical_cpus = sysctl_string("hw.logicalcpu")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1);
        let physical_memory_bytes = sysctl_string("hw.memsize").and_then(|v| v.parse::<u64>().ok());
        let hostname = command_stdout("/bin/hostname", &[]);

        let hard = HostIdentityHard {
            arch: std::env::consts::ARCH.to_owned(),
            os,
            kernel,
            cpu_model,
            cpu_stepping: None,
            cpu_microcode: None,
            logical_cpus,
            smt_enabled: Some(false),
            numa_nodes: Some(1),
            physical_memory_bytes,
            cpu_governor: None,
            turbo_enabled: None,
            thp_state: TransparentHugePagesState::Unsupported,
            allocator: "system".to_owned(),
            build_profile: if cfg!(debug_assertions) {
                "debug".to_owned()
            } else {
                "release".to_owned()
            },
            pgo: PgoDisclosure::Disabled,
            symbol_ordering: OptimizationFlag::Disabled,
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "standalone measurement CLI stamps HostIdentitySoft.captured_at with wall-clock UTC time"
        )]
        let captured_at = Some(jiff::Timestamp::now().to_string());
        let soft = HostIdentitySoft {
            hardware,
            hostname,
            captured_at,
            transient_notes: BTreeMap::new(),
            pinned_versions: BTreeMap::new(),
            reproduction_command,
        };
        (hard, soft)
    }

    fn sysctl_string(key: &str) -> Option<String> {
        command_stdout("/usr/sbin/sysctl", &["-n", key])
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "standalone synchronous measurement CLI queries OS version metadata"
    )]
    fn command_stdout(bin: &str, args: &[&str]) -> Option<String> {
        let output = Command::new(bin).args(args).output().ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if text.is_empty() { None } else { Some(text) }
    }
}

#[cfg(not(target_os = "macos"))]
mod platform_unsupported {
    use std::collections::BTreeMap;

    use super::{
        HostIdentityHard, HostIdentitySoft, MachTimebase, MacmonSummary, ProbeError, ProfileKind,
        RusageSample,
    };
    use crate::measure::schema::{OptimizationFlag, PgoDisclosure, TransparentHugePagesState};

    /// Zero-cost no-op launch signpost guard on non-macOS hosts.
    #[derive(Debug)]
    pub struct LaunchSignpost;

    impl LaunchSignpost {
        /// No-op on non-macOS hosts.
        pub const fn begin(_profile: ProfileKind) -> Self {
            Self
        }

        /// No-op on non-macOS hosts.
        pub const fn finish(&mut self) {}
    }

    /// Always returns the identity `1/1` nanosecond timebase on non-macOS hosts.
    pub const fn host_mach_timebase() -> Result<MachTimebase, ProbeError> {
        Ok(MachTimebase::NANOSECONDS)
    }

    /// Always fails closed on non-macOS hosts.
    pub fn sample_pid_rusage(_pid: u32) -> Result<RusageSample, ProbeError> {
        Err(ProbeError::UnsupportedPlatform {
            os: std::env::consts::OS.to_owned(),
            probe: "proc_pid_rusage".to_owned(),
        })
    }

    /// Always fails closed on non-macOS hosts.
    pub fn discover_kennel_pids() -> Result<Vec<u32>, ProbeError> {
        Err(ProbeError::UnsupportedPlatform {
            os: std::env::consts::OS.to_owned(),
            probe: "pgrep".to_owned(),
        })
    }

    /// Always fails closed on non-macOS hosts.
    pub fn collect_macmon_samples(
        _samples: usize,
        _interval_ms: u64,
    ) -> Result<MacmonSummary, ProbeError> {
        Err(ProbeError::UnsupportedPlatform {
            os: std::env::consts::OS.to_owned(),
            probe: "macmon".to_owned(),
        })
    }

    /// Always fails closed on non-macOS hosts.
    pub fn collect_os_signpost_ndjson(_last_window: &str) -> Result<String, ProbeError> {
        Err(ProbeError::UnsupportedPlatform {
            os: std::env::consts::OS.to_owned(),
            probe: "os_signpost".to_owned(),
        })
    }

    /// Captures portable non-macOS [`HostIdentityHard`] and [`HostIdentitySoft`] metadata
    /// for structured failure reporting and fixture replay.
    pub fn capture_host_identity(
        reproduction_command: String,
    ) -> (HostIdentityHard, HostIdentitySoft) {
        let logical_cpus =
            std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        let hard = HostIdentityHard {
            arch: std::env::consts::ARCH.to_owned(),
            os: std::env::consts::OS.to_owned(),
            kernel: std::env::consts::OS.to_owned(),
            cpu_model: "unknown".to_owned(),
            cpu_stepping: None,
            cpu_microcode: None,
            logical_cpus,
            smt_enabled: None,
            numa_nodes: None,
            physical_memory_bytes: None,
            cpu_governor: None,
            turbo_enabled: None,
            thp_state: TransparentHugePagesState::Unknown,
            allocator: "system".to_owned(),
            build_profile: if cfg!(debug_assertions) {
                "debug".to_owned()
            } else {
                "release".to_owned()
            },
            pgo: PgoDisclosure::Disabled,
            symbol_ordering: OptimizationFlag::Disabled,
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "standalone measurement CLI stamps HostIdentitySoft.captured_at with wall-clock UTC time"
        )]
        let captured_at = Some(jiff::Timestamp::now().to_string());
        let soft = HostIdentitySoft {
            hardware: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            hostname: None,
            captured_at,
            transient_notes: BTreeMap::new(),
            pinned_versions: BTreeMap::new(),
            reproduction_command,
        };
        (hard, soft)
    }
}
