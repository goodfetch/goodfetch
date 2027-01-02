//! Native OS implementations of [`crate::HostBackend`].
//!
//! Platform-independent parsers and capability rules for every OS stay
//! compiled and unit-tested everywhere; OS syscalls are isolated behind
//! `#[cfg(target_os = ...)]`.
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench is a synchronous host harness reading files to warm the OS page cache (STYLE.md)"
)]

use std::fs::File;
use std::path::Path;

use crate::types::HostError;

pub mod linux;
pub mod macos;
mod memory;
mod timing;
pub mod windows;
mod worker;

pub(crate) use worker::BlockingWorker;

/// Process groups used by Linux fallback launches and macOS warm adapters.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[expect(
    unsafe_code,
    reason = "dedicated groups, teardown and liveness checks require POSIX process calls (STYLE.md)"
)]
pub(crate) mod unix {
    use std::os::unix::process::CommandExt as _;
    use std::process::Command;

    // Keep the existing fork/exec path. A process_group(0) attribute alone
    // would allow Command to take a different spawn path on some hosts.
    pub(crate) fn isolate_process_group(command: &mut Command) {
        // SAFETY: the child captures no state. Between fork and exec it only
        // calls async-signal-safe setpgid on itself and reads errno on failure.
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    pub(super) fn wait_for_exit(root_pid: u32) -> std::io::Result<()> {
        let id = libc::id_t::from(root_pid);
        loop {
            let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
            // SAFETY: the owner holds this child unreaped. The output buffer
            // is aligned and writable for one siginfo_t and never read here.
            // WNOWAIT leaves reaping to the owner after measurement.
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    id,
                    info.as_mut_ptr(),
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if rc == 0 {
                return Ok(());
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }

    pub(super) fn workload_pid(pid: u32) -> Option<libc::pid_t> {
        libc::pid_t::try_from(pid).ok().filter(|&raw| raw > 1)
    }

    /// The caller supplies a PID from its tracked workload.
    pub(crate) fn send_sigkill(pid: u32) {
        if let Some(raw) = workload_pid(pid) {
            // SAFETY: a positive PID targets an individual process.
            let _ = unsafe { libc::kill(raw, libc::SIGKILL) };
        }
    }

    /// The caller supplies the leader of the dedicated workload group.
    pub(crate) fn send_sigkill_pgroup(pgid: u32) {
        if let Some(raw) = workload_pid(pgid) {
            // SAFETY: the checked group ID excludes the caller-group selector.
            let _ = unsafe { libc::killpg(raw, libc::SIGKILL) };
        }
    }

    pub(crate) fn is_pid_alive(pid: u32) -> bool {
        let Some(raw) = workload_pid(pid) else {
            return false;
        };
        // SAFETY: signal zero checks existence without delivering a signal.
        let result = unsafe { libc::kill(raw, 0) };
        result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

/// Integrates memory samples into `RAM·GB·s` (decimal gigabyte-seconds, `1e9` bytes/GB).
#[expect(
    clippy::cast_precision_loss,
    reason = "memory bytes in GB-seconds stay well below 2^52 precision threshold"
)]
pub fn accumulate_ram_gb_seconds(current_bytes: u64, dt_seconds: f64) -> f64 {
    if !dt_seconds.is_finite() || dt_seconds <= 0.0 {
        return 0.0;
    }
    (current_bytes as f64 / 1_000_000_000.0) * dt_seconds
}

/// Reads an entire executable or data file sequentially into a sink to warm the
/// OS page cache (`--page-cache warm`).
///
/// # Errors
///
/// Returns [`HostError::Io`] if opening or reading `path` fails.
pub(crate) fn read_through_file(path: &Path) -> Result<(), HostError> {
    let mut file = File::open(path).map_err(|source| HostError::Io {
        context: format!("opening `{}` to warm page cache", path.display()),
        source,
    })?;
    std::io::copy(&mut file, &mut std::io::sink()).map_err(|source| HostError::Io {
        context: format!("reading `{}` into page cache", path.display()),
        source,
    })?;
    Ok(())
}

/// Captures the calling process's cumulative user and kernel CPU time in
/// nanoseconds using native OS APIs (`getrusage` on Unix, `GetProcessTimes` on
/// Windows).
///
/// Returns `(user_ns, sys_ns)`.
#[expect(
    unsafe_code,
    reason = "reads OS process CPU time via libc::getrusage on Unix and GetProcessTimes on Windows"
)]
#[must_use]
pub fn self_cpu_time_ns() -> (u64, u64) {
    #[cfg(unix)]
    {
        // SAFETY: `rusage` is plain C data where all-zeros is valid.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: `usage` is a valid writable pointer for the duration of the syscall.
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, &raw mut usage) } != 0 {
            return (0, 0);
        }
        let tv_to_ns = |tv: libc::timeval| -> u64 {
            let secs = u64::try_from(tv.tv_sec).unwrap_or(0);
            let usecs = u64::try_from(tv.tv_usec).unwrap_or(0);
            secs.saturating_mul(1_000_000_000)
                .saturating_add(usecs.saturating_mul(1_000))
        };
        (tv_to_ns(usage.ru_utime), tv_to_ns(usage.ru_stime))
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle that needs no closing,
        // and all four `FILETIME` pointers are valid writable stack locations.
        let ok = unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &raw mut creation,
                &raw mut exit,
                &raw mut kernel,
                &raw mut user,
            )
        };
        if ok == 0 {
            return (0, 0);
        }
        let ft_to_ns = |ft: FILETIME| -> u64 {
            let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
            // Windows FILETIME ticks are 100-nanosecond intervals.
            ticks.saturating_mul(100)
        };
        (ft_to_ns(user), ft_to_ns(kernel))
    }
}

/// Captures a pre-trial host CPU steal baseline (`/proc/stat` on Linux).
pub(crate) fn capture_trial_cpu_steal_baseline() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/stat").ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Detects hypervisor CPU steal above the trial threshold between
/// `before_raw` and the current `/proc/stat` snapshot (Linux only).
pub(crate) fn detect_trial_cpu_steal_warning(
    before_raw: Option<&str>,
    reserved_cores: &[u32],
) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        const MAX_TRIAL_CPU_STEAL_PERCENT: f64 = 2.0;

        let before_raw = before_raw?;
        let after_raw = std::fs::read_to_string("/proc/stat").ok()?;
        let steal_pct = if reserved_cores.is_empty() {
            let before = linux::parse_proc_stat_cpu(before_raw)?;
            let after = linux::parse_proc_stat_cpu(&after_raw)?;
            linux::compute_cpu_steal_percent(before, after)?
        } else {
            let before = linux::parse_proc_stat_per_cpu(before_raw);
            let after = linux::parse_proc_stat_per_cpu(&after_raw);
            linux::compute_reserved_cores_steal_percent(&before, &after, reserved_cores)?
        };
        (steal_pct > MAX_TRIAL_CPU_STEAL_PERCENT).then(|| {
            format!(
                "hypervisor CPU steal {steal_pct:.1}% > {MAX_TRIAL_CPU_STEAL_PERCENT:.1}% during trial"
            )
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (before_raw, reserved_cores);
        None
    }
}
