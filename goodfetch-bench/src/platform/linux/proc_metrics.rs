//! Linux process identity and accounting. Read only the fields each
//! caller requires: a partial sample can still identify a process or
//! supply the rendered witness's own CPU ticks.

use std::str::SplitWhitespace;

const STARTTIME: usize = 22;

// The command may contain whitespace and parentheses. The last closing
// parenthesis precedes field 3 (state), regardless of the command's contents.
fn split_stat(raw: &str) -> Option<(&str, SplitWhitespace<'_>)> {
    let (head, rest) = raw.rsplit_once(')')?;
    Some((head, rest.split_whitespace()))
}

fn comm_and_state(raw: &str) -> Option<(&str, char, SplitWhitespace<'_>)> {
    let (head, mut fields) = split_stat(raw)?;
    let (_, comm) = head.split_once('(')?;
    let state = fields.next()?.chars().next()?;
    Some((comm, state, fields))
}

/// Parses the parent PID from field 4.
#[must_use]
pub fn parse_ppid_from_stat(stat: &str) -> Option<u32> {
    split_stat(stat)?.1.nth(1)?.parse().ok()
}

#[cfg(target_os = "linux")]
pub(super) fn is_zombie(stat: &str) -> bool {
    split_stat(stat).and_then(|(_, mut fields)| fields.next()) == Some("Z")
}

/// Summary fields extracted from `/proc/<pid>/stat` for conflict scanning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcStatSummary {
    /// Process short name (`comm`, inside parentheses).
    pub comm: String,
    /// Single-character kernel process state (`R`, `S`, `D`, `Z`, `T`, `X`, etc.).
    pub state: char,
    /// Parent PID (`ppid`).
    pub ppid: u32,
}

/// Parses `comm`, `state`, and `ppid` from `/proc/<pid>/stat`, safely handling
/// process names containing spaces or parentheses.
#[must_use]
pub fn parse_proc_stat_summary(raw: &str) -> Option<ProcStatSummary> {
    let (comm, state, mut fields) = comm_and_state(raw)?;
    Some(ProcStatSummary {
        comm: comm.to_owned(),
        state,
        ppid: fields.next()?.parse().ok()?,
    })
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_proc_stat_comm_state_starttime(raw: &str) -> Option<(&str, char, u64)> {
    let (comm, state, mut fields) = comm_and_state(raw)?;
    Some((comm, state, fields.nth(STARTTIME - 4)?.parse().ok()?))
}

/// Start time in ticks since boot, independent of CPU accounting.
#[must_use]
pub fn parse_linux_proc_stat_start_time(stat: &str) -> Option<u64> {
    split_stat(stat)?.1.nth(STARTTIME - 3)?.parse().ok()
}

// Fields 14 and 15 are the process's own ticks. Leave the iterator
// positioned at the waited-for children's ticks (fields 16 and 17).
fn own_ticks(fields: &mut SplitWhitespace<'_>) -> Option<(u64, u64)> {
    Some((
        fields.nth(14 - 3)?.parse().ok()?,
        fields.next()?.parse().ok()?,
    ))
}

/// The rendered witness counts only this process's user and system ticks.
#[must_use]
pub fn parse_linux_proc_stat_cpu_ticks(stat: &str) -> Option<u64> {
    let (_, mut fields) = split_stat(stat)?;
    let (user, system) = own_ticks(&mut fields)?;
    Some(user.saturating_add(system))
}

/// Parsed `(utime, stime, cutime, cstime)` clock ticks from `/proc/<pid>/stat`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcPidCpuTicks {
    /// User-mode ticks for this process.
    pub utime: u64,
    /// Kernel-mode ticks for this process.
    pub stime: u64,
    /// User-mode ticks of waited-for children.
    pub cutime: u64,
    /// Kernel-mode ticks of waited-for children.
    pub cstime: u64,
}

/// Parses `(utime, stime, cutime, cstime)` ticks from `/proc/<pid>/stat`,
/// handling process names containing spaces or parentheses.
#[must_use]
pub fn parse_proc_pid_stat_cpu_ticks(raw: &str) -> Option<ProcPidCpuTicks> {
    let (_, mut fields) = split_stat(raw)?;
    let (utime, stime) = own_ticks(&mut fields)?;
    Some(ProcPidCpuTicks {
        utime,
        stime,
        cutime: fields.next()?.parse().ok()?,
        cstime: fields.next()?.parse().ok()?,
    })
}

/// Parses Linux `/proc/<pid>/stat` into `(user_seconds, system_seconds, start_time_ticks)`,
/// including reaped children (`cutime` / `cstime`) for monotonic accounting.
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "clock tick counts convert cleanly to seconds in f64"
)]
pub fn parse_proc_stat_cpu_and_starttime(
    text: &str,
    ticks_per_sec: f64,
) -> Option<(f64, f64, u64)> {
    if !ticks_per_sec.is_finite() || ticks_per_sec <= 0.0 {
        return None;
    }
    let (_, mut fields) = split_stat(text)?;
    let (utime, stime) = own_ticks(&mut fields)?;
    // Pod accounting clamps signed child counters, unlike the tree's
    // four-counter snapshot, which requires all four to be unsigned.
    let child_user_ticks = fields.next()?.parse::<i64>().ok()?.max(0).cast_unsigned();
    let child_sys_ticks = fields.next()?.parse::<i64>().ok()?.max(0).cast_unsigned();
    let starttime = fields.nth(STARTTIME - 18)?.parse().ok()?;
    let user_s = utime.saturating_add(child_user_ticks) as f64 / ticks_per_sec;
    let sys_s = stime.saturating_add(child_sys_ticks) as f64 / ticks_per_sec;
    Some((user_s, sys_s, starttime))
}

/// Parses read bytes from a Linux `/proc/<pid>/io` snapshot, preferring the
/// maximum of `rchar` (all VFS bytes read, including page-cached browser cache
/// digests) and `read_bytes` (physical storage bytes read).
#[must_use]
pub fn parse_linux_proc_io_bytes_read(io_text: &str) -> Option<u64> {
    let mut rchar: Option<u64> = None;
    let mut read_bytes: Option<u64> = None;
    for line in io_text.lines() {
        if let Some(raw) = line.strip_prefix("rchar:") {
            rchar = raw.trim().parse::<u64>().ok();
        } else if let Some(raw) = line.strip_prefix("read_bytes:") {
            read_bytes = raw.trim().parse::<u64>().ok();
        }
    }
    match (rchar, read_bytes) {
        (Some(r), Some(b)) => Some(r.max(b)),
        (Some(v), None) | (None, Some(v)) => Some(v),
        (None, None) => None,
    }
}

#[cfg(target_os = "linux")]
#[expect(
    unsafe_code,
    clippy::cast_precision_loss,
    reason = "read the kernel tick frequency through sysconf once and convert it to f64 for CPU seconds"
)]
pub(crate) fn linux_clk_tck() -> Option<f64> {
    static HZ: std::sync::LazyLock<Option<f64>> = std::sync::LazyLock::new(|| {
        // SAFETY: sysconf takes a valid integer selector and retains no pointers.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        (hz > 0).then_some(hz as f64)
    });
    *HZ
}

/// Linux tree and pod accounting use the conventional 100 Hz fallback.
/// Opening evidence must stay unavailable when the frequency is unknown.
#[cfg(target_os = "linux")]
pub(crate) fn accounting_ticks_per_second() -> f64 {
    linux_clk_tck().unwrap_or(100.0)
}
