//! Lock-holder diagnostics for `xtask sweep-target` (spec #4542 / ticket #4544).
//!
//! On Linux, resolves the process holding an advisory lock on a `.cargo-lock`
//! file by matching the file's `(major, minor, inode)` in `/proc/locks` and
//! reading `/proc/<pid>/comm`. Falls back to a neutral message whenever procfs
//! metadata is unavailable or on non-Linux hosts.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::path::Path;

/// Human-readable reason explaining why `lock_name` at `path` could not be
/// acquired.
pub(super) fn describe_holder(path: &Path, lock_name: &str) -> String {
    let holder = lookup_holder(path);
    format_reason(holder.as_ref(), lock_name)
}

#[derive(Debug, PartialEq, Eq)]
struct Holder {
    pid: u32,
    comm: Option<String>,
}

fn format_reason(holder: Option<&Holder>, lock_name: &str) -> String {
    match holder {
        Some(Holder {
            pid,
            comm: Some(comm),
        }) => format!("pid {pid} ({comm}) holds its {lock_name}"),
        Some(Holder { pid, comm: None }) => format!("pid {pid} holds its {lock_name}"),
        None => format!("another process holds its {lock_name}"),
    }
}

#[cfg(target_os = "linux")]
fn lookup_holder(path: &Path) -> Option<Holder> {
    use std::os::unix::fs::MetadataExt as _;

    let metadata = std::fs::metadata(path).ok()?;
    let dev = metadata.dev();
    let major = u64::from(libc::major(dev));
    let minor = u64::from(libc::minor(dev));
    let ino = metadata.ino();
    let proc_locks = std::fs::read_to_string("/proc/locks").ok()?;
    let pid = parse_holder_pid(&proc_locks, major, minor, ino)?;
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty());
    Some(Holder { pid, comm })
}

#[cfg(not(target_os = "linux"))]
fn lookup_holder(_path: &Path) -> Option<Holder> {
    None
}

/// Parses `/proc/locks` text and returns the PID of the first held lock matching
/// `(major, minor, ino)`, ignoring blocked waiter lines (`->`) and OFD locks
/// with non-positive PIDs (`-1`).
#[cfg(any(target_os = "linux", test))]
fn parse_holder_pid(proc_locks: &str, major: u64, minor: u64, ino: u64) -> Option<u32> {
    for line in proc_locks.lines() {
        let mut fields = line.split_whitespace();
        let Some(_ordinal) = fields.next() else {
            continue;
        };
        let Some(kind) = fields.next() else {
            continue;
        };
        if kind == "->" {
            continue;
        }
        let Some(_mode) = fields.next() else {
            continue;
        };
        let Some(_access) = fields.next() else {
            continue;
        };
        let Some(pid_str) = fields.next() else {
            continue;
        };
        let Some(dev_ino) = fields.next() else {
            continue;
        };
        let Some((maj, min, entry_ino)) = parse_dev_ino(dev_ino) else {
            continue;
        };
        if maj == major
            && min == minor
            && entry_ino == ino
            && let Ok(pid) = pid_str.parse::<i64>()
            && let Ok(pid) = u32::try_from(pid)
            && pid > 0
        {
            return Some(pid);
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn parse_dev_ino(field: &str) -> Option<(u64, u64, u64)> {
    let mut parts = field.split(':');
    let major = u64::from_str_radix(parts.next()?, 16).ok()?;
    let minor = u64::from_str_radix(parts.next()?, 16).ok()?;
    let ino = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, ino))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flock_and_posix_holders_and_skips_waiters_and_ofd() {
        let sample = "\
1: FLOCK  ADVISORY  WRITE -1 00:1b:514820 0 EOF
2: -> FLOCK  ADVISORY  WRITE 99999 00:1b:514820 0 EOF
3: FLOCK  ADVISORY  WRITE 4242 00:1b:514820 0 EOF
4: POSIX  ADVISORY  READ 7777 fe:02:123456 0 EOF
";
        assert_eq!(parse_holder_pid(sample, 0x00, 0x1b, 514_820), Some(4242));
        assert_eq!(parse_holder_pid(sample, 0xfe, 0x02, 123_456), Some(7777));
        assert_eq!(parse_holder_pid(sample, 0x00, 0x1b, 999_999), None);
    }

    #[test]
    fn skips_blank_and_short_lines_before_matching_lock_entry() {
        let sample = "\n\
1: FLOCK\n\
2: POSIX ADVISORY\n\
3: FLOCK  ADVISORY  WRITE 4242 00:1b:514820 0 EOF\n";
        assert_eq!(parse_holder_pid(sample, 0x00, 0x1b, 514_820), Some(4242));
    }

    #[test]
    fn formats_holder_with_and_without_comm_and_fallback() {
        assert_eq!(
            format_reason(
                Some(&Holder {
                    pid: 1234,
                    comm: Some(String::from("cargo")),
                }),
                ".cargo-lock"
            ),
            "pid 1234 (cargo) holds its .cargo-lock"
        );
        assert_eq!(
            format_reason(
                Some(&Holder {
                    pid: 1234,
                    comm: None,
                }),
                ".cargo-lock"
            ),
            "pid 1234 holds its .cargo-lock"
        );
        assert_eq!(
            format_reason(None, ".cargo-lock"),
            "another process holds its .cargo-lock"
        );
    }
}
