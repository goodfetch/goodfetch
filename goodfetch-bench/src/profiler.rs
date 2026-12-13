//! Optional on-demand Flame Graph capture (`--profile`) using `samply` or the
//! host platform profiler (`perf` on Linux, `xctrace` on macOS) and per-trial
//! Linux virtual PMU (`perf_event_open`) counter collection gated by capability
//! masks (specs #4142, #4661, #4695).
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench is a synchronous host harness invoking samply or platform profilers (STYLE.md)"
)]

use std::path::Path;
use std::process::{Command, Stdio};

use crate::schema::{ProfileArtifact, ProfileStatus, VpmuCapabilityMask, VpmuMetrics};
use crate::types::Metric;

/// Captures an on-demand CPU/off-CPU Flame Graph profile for `worker_program`
/// + `worker_args`, writing the persistent profile artifact under `output_dir`.
///
/// Prefers cross-platform `samply record --save-only`, falling back to native
/// platform profilers (`perf record` on Linux, `xcrun xctrace` on macOS) when
/// `samply` is absent, and reporting an honest [`ProfileStatus::Unavailable`]
/// artifact without panicking if no profiler is installed or the kernel denies
/// perf events.
#[must_use]
pub fn capture_profile(
    brick_id: &str,
    worker_program: &Path,
    worker_args: &[String],
    output_dir: &Path,
) -> ProfileArtifact {
    if let Err(err) = std::fs::create_dir_all(output_dir) {
        return ProfileArtifact {
            profiler: "samply".to_owned(),
            outcome: ProfileStatus::Unavailable {
                detail: format!(
                    "failed to create profile output directory `{}`: {err}",
                    output_dir.display()
                ),
            },
        };
    }

    let safe_name = brick_id.replace('/', "_");
    if probe_binary("samply", &["--version"]) {
        let out_path = output_dir.join(format!("{safe_name}.profile.json.gz"));
        return run_profiler_command(
            "samply",
            &out_path,
            Command::new("samply")
                .args(["record", "--save-only", "-o"])
                .arg(&out_path)
                .arg("--")
                .arg(worker_program)
                .args(worker_args),
        );
    }

    capture_platform_fallback(&safe_name, worker_program, worker_args, output_dir)
}

fn capture_platform_fallback(
    safe_name: &str,
    worker_program: &Path,
    worker_args: &[String],
    output_dir: &Path,
) -> ProfileArtifact {
    #[cfg(target_os = "linux")]
    {
        if probe_binary("perf", &["--version"]) {
            let out_path = output_dir.join(format!("{safe_name}.perf.data"));
            return run_profiler_command(
                "perf",
                &out_path,
                Command::new("perf")
                    .args(["record", "-g", "-o"])
                    .arg(&out_path)
                    .arg("--")
                    .arg(worker_program)
                    .args(worker_args),
            );
        }
    }

    #[cfg(target_os = "macos")]
    {
        if probe_binary("xcrun", &["xctrace", "version"]) {
            let out_path = output_dir.join(format!("{safe_name}.trace"));
            return run_profiler_command(
                "xctrace",
                &out_path,
                Command::new("xcrun")
                    .args([
                        "xctrace",
                        "record",
                        "--template",
                        "Time Profiler",
                        "--output",
                    ])
                    .arg(&out_path)
                    .arg("--launch")
                    .arg("--")
                    .arg(worker_program)
                    .args(worker_args),
            );
        }
    }

    let _ = (safe_name, worker_program, worker_args, output_dir);
    ProfileArtifact {
        profiler: "samply".to_owned(),
        outcome: ProfileStatus::Unavailable {
            detail: format!(
                "neither `samply` nor a native platform profiler is installed on {} PATH",
                std::env::consts::OS
            ),
        },
    }
}

fn run_profiler_command(
    profiler_name: &str,
    out_path: &Path,
    cmd: &mut Command,
) -> ProfileArtifact {
    let status = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output();

    match status {
        Ok(out) if out.status.success() && out_path.exists() => ProfileArtifact {
            profiler: profiler_name.to_owned(),
            outcome: ProfileStatus::Captured {
                path: out_path.display().to_string(),
            },
        },
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let detail = stderr
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or("profiler exited non-zero without producing output")
                .to_owned();
            ProfileArtifact {
                profiler: profiler_name.to_owned(),
                outcome: ProfileStatus::Unavailable { detail },
            }
        }
        Err(err) => ProfileArtifact {
            profiler: profiler_name.to_owned(),
            outcome: ProfileStatus::Unavailable {
                detail: err.to_string(),
            },
        },
    }
}

fn probe_binary(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Raw Linux `perf_event_open` counter read payload using
/// `PERF_FORMAT_TOTAL_TIME_ENABLED | PERF_FORMAT_TOTAL_TIME_RUNNING`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawPerfCounterReading {
    /// Raw counter value returned by `read(fd)`.
    pub value: u64,
    /// Total time the event was enabled (`time_enabled`, nanoseconds).
    pub time_enabled: u64,
    /// Total time the event was actually scheduled on a PMU register (`time_running`, nanoseconds).
    pub time_running: u64,
}

/// Failure cause when opening or reading a hardware vPMU counter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VpmuCounterError {
    /// Kernel denied `perf_event_open` (`EACCES` / `EPERM`, e.g. `perf_event_paranoid`).
    PermissionDenied,
    /// Host OS, CPU, or hypervisor does not expose this PMU event.
    Unsupported,
}

/// Raw per-counter readings collected across a single benchmark trial.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawVpmuTrialReadings {
    /// CPU cycles (`PERF_COUNT_HW_CPU_CYCLES`).
    pub cycles: Result<RawPerfCounterReading, VpmuCounterError>,
    /// Retired instructions (`PERF_COUNT_HW_INSTRUCTIONS`).
    pub instructions: Result<RawPerfCounterReading, VpmuCounterError>,
    /// Cache misses (`PERF_COUNT_HW_CACHE_MISSES`).
    pub cache_misses: Result<RawPerfCounterReading, VpmuCounterError>,
    /// Branch mispredictions (`PERF_COUNT_HW_BRANCH_MISSES`).
    pub branch_misses: Result<RawPerfCounterReading, VpmuCounterError>,
}

/// Converts a raw vPMU counter reading into a typed [`Metric<u64>`].
///
/// Whenever `time_running == 0`, returns [`Metric::Unsupported`] so virtualized
/// hosts that leave counters unscheduled never fabricate a `0` reading (spec #4661, #4695).
/// When `0 < time_running < time_enabled` (PMU multiplexing), scales the raw
/// count by `time_enabled / time_running` using overflow-safe `u128` arithmetic.
#[must_use]
pub fn evaluate_vpmu_counter(
    reading: Result<RawPerfCounterReading, VpmuCounterError>,
) -> Metric<u64> {
    match reading {
        Err(VpmuCounterError::PermissionDenied) => Metric::Denied,
        Err(VpmuCounterError::Unsupported) => Metric::Unsupported,
        Ok(raw) if raw.time_running == 0 => Metric::Unsupported,
        Ok(raw) => {
            let scaled = if raw.time_enabled > raw.time_running {
                let prod = u128::from(raw.value) * u128::from(raw.time_enabled);
                let quotient = prod / u128::from(raw.time_running);
                u64::try_from(quotient).unwrap_or(u64::MAX)
            } else {
                raw.value
            };
            Metric::Measured(scaled)
        }
    }
}

/// Evaluates all four hardware vPMU counters and derives the per-trial
/// [`VpmuCapabilityMask`] strictly from the counters that were actively
/// scheduled (`time_running > 0`).
#[must_use]
pub fn build_vpmu_metrics(readings: RawVpmuTrialReadings) -> VpmuMetrics {
    let cycles = evaluate_vpmu_counter(readings.cycles);
    let instructions = evaluate_vpmu_counter(readings.instructions);
    let cache_misses = evaluate_vpmu_counter(readings.cache_misses);
    let branch_misses = evaluate_vpmu_counter(readings.branch_misses);
    let mut bits = 0u32;
    if cycles.value().is_some() {
        bits |= VpmuCapabilityMask::CYCLES_BIT;
    }
    if instructions.value().is_some() {
        bits |= VpmuCapabilityMask::INSTRUCTIONS_BIT;
    }
    if cache_misses.value().is_some() {
        bits |= VpmuCapabilityMask::CACHE_MISSES_BIT;
    }
    if branch_misses.value().is_some() {
        bits |= VpmuCapabilityMask::BRANCH_MISSES_BIT;
    }
    let capability_mask = VpmuCapabilityMask::from_bits(bits);
    VpmuMetrics {
        capability_mask,
        cycles,
        instructions,
        cache_misses,
        branch_misses,
    }
}

#[cfg(target_os = "linux")]
mod linux_vpmu {
    use std::fs::File;
    use std::io::Read as _;
    use std::os::fd::{AsRawFd as _, FromRawFd as _};

    use super::{RawPerfCounterReading, RawVpmuTrialReadings, VpmuCounterError};

    const PERF_TYPE_HARDWARE: u32 = 0;
    const PERF_COUNT_HW_CPU_CYCLES: u64 = 0;
    const PERF_COUNT_HW_INSTRUCTIONS: u64 = 1;
    const PERF_COUNT_HW_CACHE_MISSES: u64 = 3;
    const PERF_COUNT_HW_BRANCH_MISSES: u64 = 5;

    const PERF_FORMAT_TOTAL_TIME_ENABLED: u64 = 1 << 0;
    const PERF_FORMAT_TOTAL_TIME_RUNNING: u64 = 1 << 1;
    const PERF_FLAG_FD_CLOEXEC: libc::c_ulong = 1 << 3;

    // `_IO('$', nr)` from `<linux/perf_event.h>`.
    const PERF_EVENT_IOC_ENABLE: libc::Ioctl = (b'$' as libc::Ioctl) << 8;
    const PERF_EVENT_IOC_DISABLE: libc::Ioctl = ((b'$' as libc::Ioctl) << 8) | 1;
    const PERF_EVENT_IOC_RESET: libc::Ioctl = ((b'$' as libc::Ioctl) << 8) | 3;

    /// First 64 bytes (`PERF_ATTR_SIZE_VER0`) of Linux `struct perf_event_attr`.
    #[repr(C)]
    struct PerfEventAttrV0 {
        type_: u32,
        size: u32,
        config: u64,
        sample_period: u64,
        sample_type: u64,
        read_format: u64,
        flags: u64,
        wakeup_events: u32,
        bp_type: u32,
        bp_addr: u64,
    }

    const _: () = assert!(std::mem::size_of::<PerfEventAttrV0>() == 64);

    const fn hardware_counter_flags() -> u64 {
        // disabled (bit 0) | inherit (bit 1) | exclude_kernel (bit 5) | exclude_hv (bit 6)
        #[cfg(target_endian = "little")]
        {
            (1u64 << 0) | (1u64 << 1) | (1u64 << 5) | (1u64 << 6)
        }
        #[cfg(target_endian = "big")]
        {
            (1u64 << 63) | (1u64 << 62) | (1u64 << 58) | (1u64 << 57)
        }
    }

    pub(super) struct LinuxVpmuHandles {
        cycles: Result<File, VpmuCounterError>,
        instructions: Result<File, VpmuCounterError>,
        cache_misses: Result<File, VpmuCounterError>,
        branch_misses: Result<File, VpmuCounterError>,
    }

    impl LinuxVpmuHandles {
        pub(super) fn start() -> Self {
            let handles = Self {
                cycles: open_hw_counter(PERF_COUNT_HW_CPU_CYCLES),
                instructions: open_hw_counter(PERF_COUNT_HW_INSTRUCTIONS),
                cache_misses: open_hw_counter(PERF_COUNT_HW_CACHE_MISSES),
                branch_misses: open_hw_counter(PERF_COUNT_HW_BRANCH_MISSES),
            };
            for file in [
                &handles.cycles,
                &handles.instructions,
                &handles.cache_misses,
                &handles.branch_misses,
            ]
            .into_iter()
            .flatten()
            {
                let _ = ioctl_no_arg(file, PERF_EVENT_IOC_RESET);
                let _ = ioctl_no_arg(file, PERF_EVENT_IOC_ENABLE);
            }
            handles
        }

        pub(super) fn finish(self) -> RawVpmuTrialReadings {
            RawVpmuTrialReadings {
                cycles: finish_counter(self.cycles),
                instructions: finish_counter(self.instructions),
                cache_misses: finish_counter(self.cache_misses),
                branch_misses: finish_counter(self.branch_misses),
            }
        }
    }

    #[expect(
        unsafe_code,
        reason = "Linux perf_event_open(2) has no safe std wrapper; fd is immediately owned by std::fs::File"
    )]
    fn open_hw_counter(config: u64) -> Result<File, VpmuCounterError> {
        let attr = PerfEventAttrV0 {
            type_: PERF_TYPE_HARDWARE,
            size: 64,
            config,
            sample_period: 0,
            sample_type: 0,
            read_format: PERF_FORMAT_TOTAL_TIME_ENABLED | PERF_FORMAT_TOTAL_TIME_RUNNING,
            flags: hardware_counter_flags(),
            wakeup_events: 0,
            bp_type: 0,
            bp_addr: 0,
        };
        // SAFETY: `&raw const attr` points to a valid, initialized 64-byte `PerfEventAttrV0`
        // (`PERF_ATTR_SIZE_VER0`) for the duration of the syscall; pid=0, cpu=-1, group_fd=-1
        // attaches to the current process with `inherit=1` and `PERF_FLAG_FD_CLOEXEC`.
        let raw_fd = unsafe {
            libc::syscall(
                libc::SYS_perf_event_open,
                &raw const attr,
                0 as libc::pid_t,
                -1 as libc::c_int,
                -1 as libc::c_int,
                PERF_FLAG_FD_CLOEXEC,
            )
        };
        if raw_fd < 0 {
            let err = std::io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(libc::EACCES | libc::EPERM) => Err(VpmuCounterError::PermissionDenied),
                _ => Err(VpmuCounterError::Unsupported),
            };
        }
        let Ok(fd) = libc::c_int::try_from(raw_fd) else {
            return Err(VpmuCounterError::Unsupported);
        };
        // SAFETY: `fd` is a newly created, non-negative perf event file descriptor owned
        // exclusively by this function; wrapping in `File` guarantees `close(fd)` on Drop.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    #[expect(
        unsafe_code,
        reason = "PERF_EVENT_IOC_{RESET,ENABLE,DISABLE} are argument-less ioctl(2) calls on an open perf_event fd"
    )]
    fn ioctl_no_arg(file: &File, request: libc::Ioctl) -> bool {
        // SAFETY: `file.as_raw_fd()` is a live perf_event fd owned by `file`, and
        // `PERF_EVENT_IOC_{RESET,ENABLE,DISABLE}` take a scalar `0` argument (no pointers).
        unsafe { libc::ioctl(file.as_raw_fd(), request, 0 as libc::c_ulong) == 0 }
    }

    fn finish_counter(
        handle: Result<File, VpmuCounterError>,
    ) -> Result<RawPerfCounterReading, VpmuCounterError> {
        let mut file = handle?;
        let _ = ioctl_no_arg(&file, PERF_EVENT_IOC_DISABLE);
        let mut buf = [0u8; 24];
        if file.read_exact(&mut buf).is_err() {
            return Err(VpmuCounterError::Unsupported);
        }
        let value = u64::from_ne_bytes([
            buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
        ]);
        let time_enabled = u64::from_ne_bytes([
            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
        ]);
        let time_running = u64::from_ne_bytes([
            buf[16], buf[17], buf[18], buf[19], buf[20], buf[21], buf[22], buf[23],
        ]);
        Ok(RawPerfCounterReading {
            value,
            time_enabled,
            time_running,
        })
    }
}

/// Per-trial virtual PMU counter capture session wrapping a wall-clock trial.
///
/// On Linux, opens `perf_event_open` hardware counters with `inherit = 1` and
/// `PERF_FORMAT_TOTAL_TIME_ENABLED | PERF_FORMAT_TOTAL_TIME_RUNNING`. Off Linux,
/// or whenever `perf_event_open` is unavailable/unscheduled (`time_running == 0`),
/// degrades cleanly to typed [`Metric::Unsupported`] or [`Metric::Denied`]
/// without failing the trial.
pub struct VpmuSession {
    #[cfg(target_os = "linux")]
    inner: linux_vpmu::LinuxVpmuHandles,
}

impl VpmuSession {
    /// Starts a per-trial vPMU counter session.
    #[must_use]
    pub fn start() -> Self {
        #[cfg(target_os = "linux")]
        {
            Self {
                inner: linux_vpmu::LinuxVpmuHandles::start(),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self {}
        }
    }

    /// Stops counters, reads kernel `value`/`time_enabled`/`time_running`, and
    /// builds the capability-masked [`VpmuMetrics`] payload.
    #[must_use]
    pub fn finish(self) -> VpmuMetrics {
        #[cfg(target_os = "linux")]
        {
            build_vpmu_metrics(self.inner.finish())
        }
        #[cfg(not(target_os = "linux"))]
        {
            VpmuMetrics::all_unsupported()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_time_running_emits_metric_unsupported_and_clears_capability_mask_bit() {
        let reading = RawPerfCounterReading {
            value: 0,
            time_enabled: 5_000_000,
            time_running: 0,
        };
        assert_eq!(evaluate_vpmu_counter(Ok(reading)), Metric::Unsupported);

        // Even a non-zero stale counter value with time_running == 0 must never be trusted.
        let stale = RawPerfCounterReading {
            value: 12_345,
            time_enabled: 5_000_000,
            time_running: 0,
        };
        assert_eq!(evaluate_vpmu_counter(Ok(stale)), Metric::Unsupported);

        let metrics = build_vpmu_metrics(RawVpmuTrialReadings {
            cycles: Ok(reading),
            instructions: Ok(stale),
            cache_misses: Err(VpmuCounterError::Unsupported),
            branch_misses: Err(VpmuCounterError::PermissionDenied),
        });
        assert_eq!(metrics.capability_mask.bits, 0);
        assert!(!metrics.capability_mask.cycles);
        assert!(!metrics.capability_mask.instructions);
        assert!(!metrics.capability_mask.cache_misses);
        assert!(!metrics.capability_mask.branch_misses);
        assert_eq!(metrics.cycles, Metric::Unsupported);
        assert_eq!(metrics.instructions, Metric::Unsupported);
        assert_eq!(metrics.cache_misses, Metric::Unsupported);
        assert_eq!(metrics.branch_misses, Metric::Denied);

        let json = serde_json::to_string(&metrics).expect("serialize VpmuMetrics");
        let parsed: VpmuMetrics = serde_json::from_str(&json).expect("round-trip VpmuMetrics");
        assert_eq!(parsed, metrics);
        assert_ne!(parsed.cycles, Metric::Measured(0));
    }

    #[test]
    fn vpmu_capability_mask_tracks_active_counters_and_scales_multiplexed_readings() {
        let metrics = build_vpmu_metrics(RawVpmuTrialReadings {
            cycles: Ok(RawPerfCounterReading {
                value: 1_000_000,
                time_enabled: 10_000_000,
                time_running: 10_000_000,
            }),
            instructions: Ok(RawPerfCounterReading {
                value: 500_000,
                time_enabled: 10_000_000,
                time_running: 5_000_000,
            }),
            cache_misses: Ok(RawPerfCounterReading {
                value: 0,
                time_enabled: 10_000_000,
                time_running: 0,
            }),
            branch_misses: Err(VpmuCounterError::PermissionDenied),
        });

        assert_eq!(
            metrics.capability_mask.bits,
            VpmuCapabilityMask::CYCLES_BIT | VpmuCapabilityMask::INSTRUCTIONS_BIT
        );
        assert!(metrics.capability_mask.cycles);
        assert!(metrics.capability_mask.instructions);
        assert!(!metrics.capability_mask.cache_misses);
        assert!(!metrics.capability_mask.branch_misses);
        assert_eq!(metrics.cycles, Metric::Measured(1_000_000));
        assert_eq!(metrics.instructions, Metric::Measured(1_000_000));
        assert_eq!(metrics.cache_misses, Metric::Unsupported);
        assert_eq!(metrics.branch_misses, Metric::Denied);
    }

    #[test]
    fn live_vpmu_session_maintains_capability_mask_agreement_with_counter_metrics() {
        let session = VpmuSession::start();
        let mut acc = 0u64;
        for i in 0..10_000u64 {
            acc = acc.wrapping_add(i.wrapping_mul(31));
        }
        std::hint::black_box(acc);
        let metrics = session.finish();

        assert_eq!(
            metrics.capability_mask.cycles,
            metrics.cycles.value().is_some()
        );
        assert_eq!(
            metrics.capability_mask.instructions,
            metrics.instructions.value().is_some()
        );
        assert_eq!(
            metrics.capability_mask.cache_misses,
            metrics.cache_misses.value().is_some()
        );
        assert_eq!(
            metrics.capability_mask.branch_misses,
            metrics.branch_misses.value().is_some()
        );
        let expected_mask = VpmuCapabilityMask::from_bits(metrics.capability_mask.bits);
        assert_eq!(metrics.capability_mask, expected_mask);
    }
}
