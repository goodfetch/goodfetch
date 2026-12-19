//! Resource limits on macOS (ADR 0033, issue 867): sets `RLIMIT_CPU` and
//! `RLIMIT_NOFILE` via `seatbelt::set_rlimit`. Memory is not enforced via an
//! rlimit on macOS because an unprivileged process cannot set a per-process
//! physical-footprint cap; the engine's Resource governor (ADR 0040) samples
//! each Plugin instance's footprint instead.

use std::io;

use goodfetch_protocol::plugin::Limits;
use serde::{Deserialize, Serialize};

use super::seatbelt;

/// A resource limit the macOS launcher sets as an rlimit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resource {
    /// `cpu_time`, as `RLIMIT_CPU` (soft = `cpu_time`, hard = `cpu_time + 1`).
    CpuTime,
    /// `open_files`, as `RLIMIT_NOFILE` (soft and hard = `open_files`).
    OpenFiles,
}

/// macOS `OPEN_MAX` (`sys/syslimits.h`): `setrlimit(RLIMIT_NOFILE, ...)` fails
/// with `EINVAL` when `rlim_cur` exceeds `OPEN_MAX` even when `rlim_max` is
/// `RLIM_INFINITY`.
const MACOS_OPEN_MAX: u64 = 10_240;

fn clamp_rlimit(soft: u64, hard: u64, current_hard: u64, cap: Option<u64>) -> (u64, u64) {
    let ceiling = cap.map_or(current_hard, |limit| current_hard.min(limit));
    let clamped_hard = hard.min(ceiling);
    let clamped_soft = soft.min(clamped_hard);
    (clamped_soft, clamped_hard)
}

impl Resource {
    const ALL: [Self; 2] = [Self::CpuTime, Self::OpenFiles];

    fn apply(self, limits: &Limits) -> io::Result<()> {
        let (resource, soft, hard, cap) = match self {
            Self::CpuTime => (
                libc::RLIMIT_CPU,
                limits.cpu_time,
                limits.cpu_time.saturating_add(1),
                None,
            ),
            Self::OpenFiles => {
                let open_files = u64::from(limits.open_files);
                (
                    libc::RLIMIT_NOFILE,
                    open_files,
                    open_files,
                    Some(MACOS_OPEN_MAX),
                )
            }
        };
        let (_, current_hard) = seatbelt::get_rlimit(resource)?;
        let (clamped_soft, clamped_hard) = clamp_rlimit(soft, hard, current_hard, cap);
        seatbelt::set_rlimit(resource, clamped_soft, clamped_hard)
    }

    /// Sets this resource's soft and hard rlimit to `value` (used by the
    /// confinement probe executable's `Raise` oracle).
    ///
    /// # Errors
    ///
    /// When the kernel refuses the new limit (e.g. `EPERM` past the hard limit).
    pub fn set_both(self, value: u64) -> io::Result<()> {
        let number = match self {
            Self::CpuTime => libc::RLIMIT_CPU,
            Self::OpenFiles => libc::RLIMIT_NOFILE,
        };
        seatbelt::set_rlimit(number, value, value)
    }
}

/// Sets each macOS rlimit of `limits` on the calling process.
///
/// # Errors
///
/// When `setrlimit` fails (e.g. requested limit exceeds the current hard limit).
pub fn limit_self(limits: &Limits) -> io::Result<()> {
    Resource::ALL
        .into_iter()
        .try_for_each(|resource| resource.apply(limits))
}

#[cfg(test)]
mod tests {
    use super::{MACOS_OPEN_MAX, clamp_rlimit};

    #[test]
    fn clamp_rlimit_caps_open_files_at_macos_open_max_and_current_hard() {
        assert_eq!(
            clamp_rlimit(16_384, 16_384, u64::MAX, Some(MACOS_OPEN_MAX)),
            (MACOS_OPEN_MAX, MACOS_OPEN_MAX)
        );
        assert_eq!(
            clamp_rlimit(4_096, 4_096, 2_560, Some(MACOS_OPEN_MAX)),
            (2_560, 2_560)
        );
        assert_eq!(clamp_rlimit(32, 32, 2_560, Some(MACOS_OPEN_MAX)), (32, 32));
        assert_eq!(clamp_rlimit(60, 61, 30, None), (30, 30));
        assert_eq!(clamp_rlimit(60, 61, u64::MAX, None), (60, 61));
    }
}
