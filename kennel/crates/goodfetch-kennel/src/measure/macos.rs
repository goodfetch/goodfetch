//! Platform-specific Kennel measurement probes.
//!
//! All macOS-specific `proc_pid_rusage`, `macmon`, `os_signpost` log queries,
//! and `sysctl` identity probes are gated cleanly under `#[cfg(target_os = "macos")]`
//! so display-less Linux builds, tests, and Clippy remain 100% green. On
//! non-macOS hosts, live probe calls fail closed with [`ProbeError::UnsupportedPlatform`].

use thiserror::Error;

use super::parsers::{MacmonSummary, RusageSample};
use super::schema::{HostIdentityHard, HostIdentitySoft};

/// Fail-closed error from a native OS measurement probe.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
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
    capture_host_identity, collect_macmon_samples, collect_os_signpost_ndjson,
    discover_kennel_pids, sample_pid_rusage,
};

#[cfg(not(target_os = "macos"))]
pub use platform_unsupported::{
    capture_host_identity, collect_macmon_samples, collect_os_signpost_ndjson,
    discover_kennel_pids, sample_pid_rusage,
};

#[cfg(target_os = "macos")]
mod platform_macos {
    use std::collections::BTreeMap;
    use std::io::ErrorKind;
    use std::mem::MaybeUninit;
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::{HostIdentityHard, HostIdentitySoft, MacmonSummary, ProbeError, RusageSample};
    use crate::measure::parsers::parse_macmon_ndjson;
    use crate::measure::schema::{OptimizationFlag, PgoDisclosure, TransparentHugePagesState};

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
            user_time_ns: mach_time_to_ns(info.ri_user_time),
            system_time_ns: mach_time_to_ns(info.ri_system_time),
            pkg_idle_wakeups: info.ri_pkg_idle_wkups,
            interrupt_wakeups: info.ri_interrupt_wkups,
        })
    }

    #[expect(
        unsafe_code,
        reason = "macOS mach_timebase_info converts Mach absolute time ticks from proc_pid_rusage to nanoseconds"
    )]
    #[expect(
        deprecated,
        reason = "uses libc::mach_timebase_info directly to avoid adding a mach2 dependency to the standalone Kennel workspace"
    )]
    fn mach_time_to_ns(ticks: u64) -> u64 {
        let mut timebase = MaybeUninit::<libc::mach_timebase_info_data_t>::zeroed();
        // SAFETY: `timebase` is valid aligned storage for `mach_timebase_info_data_t`.
        let rc = unsafe { libc::mach_timebase_info(timebase.as_mut_ptr()) };
        if rc != 0 {
            return ticks;
        }
        // SAFETY: `mach_timebase_info` succeeded and initialized `timebase`.
        let timebase = unsafe { timebase.assume_init() };
        let denom = u128::from(timebase.denom.max(1));
        let scaled = u128::from(ticks) * u128::from(timebase.numer) / denom;
        u64::try_from(scaled).unwrap_or(u64::MAX)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "standalone measurement CLI timestamps real wall-clock sample points"
    )]
    fn monotonic_now_ns() -> u64 {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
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

    use super::{HostIdentityHard, HostIdentitySoft, MacmonSummary, ProbeError, RusageSample};
    use crate::measure::schema::{OptimizationFlag, PgoDisclosure, TransparentHugePagesState};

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
