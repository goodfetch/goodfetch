//! Shared Unix `fork` harness for pre-fork SDK tests (ADRs 0062, 0078):
//! runs a closure inside a forked child process, reports its JSON output back
//! to the parent without running parent destructors (`_exit`), polls an async
//! call once without a runtime to prove immediate `connection_forked` failure,
//! and formats the expected error payload.
#![expect(
    unsafe_code,
    reason = "the helper forks its own process with `libc::fork`, waits with `libc::waitpid`, kills stalled children with `libc::kill` and ends the child with `libc::_exit` (STYLE.md, `unsafe`)"
)]

use std::ffi::{CStr, CString};
use std::fmt;
use std::future::{Future as _, IntoFuture};
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// How long a forked child may take to report before being killed.
pub const FORK_PATIENCE: Duration = Duration::from_secs(60);

/// What a use of the parent's Connection fails with in a forked child.
pub const CONNECTION_FORKED_FIX: &str = "Connect in the child process: a Connection and every Run, Session or page under it belong to the process that opened them.";

/// The fields extracted from an SDK error for a forked child's JSON report.
#[derive(Debug)]
pub struct ForkErrorFields<'a> {
    /// Wire error code string (e.g. `"connection_forked"`).
    pub code: String,
    /// Formatted error group (e.g. `"Program"`).
    pub group: String,
    /// Whether the error is retryable.
    pub retryable: bool,
    /// Operation name, when the call names one.
    pub operation: Option<&'a str>,
    /// User-facing fix text, when present.
    pub fix: Option<&'a str>,
}

/// The expected JSON report for a `connection_forked` failure on `operation`.
#[must_use]
pub fn forked_error_json(operation: Option<&str>) -> Value {
    json!({
        "code": "connection_forked",
        "group": "Program",
        "retryable": false,
        "operation": operation,
        "fix": CONNECTION_FORKED_FIX,
    })
}

/// Formats how an SDK call `used` ended in a forked child as JSON.
pub fn fork_outcome_json<E>(
    used: Result<(), E>,
    describe: impl FnOnce(&E) -> ForkErrorFields<'_>,
) -> Value {
    match used {
        Ok(()) => json!("succeeded"),
        Err(error) => {
            let fields = describe(&error);
            json!({
                "code": fields.code,
                "group": fields.group,
                "retryable": fields.retryable,
                "operation": fields.operation,
                "fix": fields.fix,
            })
        }
    }
}

/// Polls `future` once with a no-op waker, without a runtime: in a forked
/// child, the parent's runtime has no thread left to answer it, so an
/// immediate `connection_forked` failure must resolve on the first poll.
///
/// # Panics
///
/// Panics if the future returns `Poll::Pending` instead of failing at once.
pub fn poll_at_once<F: IntoFuture>(future: F) -> F::Output {
    let mut future = pin!(future.into_future());
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("the use waits for the parent's tasks"),
    }
}

/// Forks the test's process, runs `child` in the child (writing its returned
/// JSON to `report` and ending with `_exit` so no parent destructor runs),
/// and returns that report once the child exits, or panics after
/// [`FORK_PATIENCE`] with the child killed.
///
/// # Panics
///
/// Panics if `report` contains an interior NUL byte, `fork` or `waitpid`
/// fails, the child exits non-zero or via a signal, the child exceeds
/// [`FORK_PATIENCE`], or `report` cannot be read.
pub fn in_a_forked_child(report: &Path, child: impl FnOnce() -> Value) -> Value {
    let report_path = CString::new(report.as_os_str().as_bytes())
        .expect("report path must not contain interior NUL bytes");
    // Flush buffered stdio before forking so parent output is not duplicated
    // in the child and stdio locks are not held across the fork.
    #[expect(
        clippy::disallowed_methods,
        reason = "test fork helper flushes parent stdio buffers before libc::fork so they are not duplicated in the child"
    )]
    {
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
    }
    settle_before_fork();

    // SAFETY: the child runs only `child`, catching panics, writes its report
    // with raw POSIX file syscalls, then calls `_exit` so it never returns
    // past the fork into the test harness or runs parent destructors.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "{}", io::Error::last_os_error());
    if pid == 0 {
        let reported = std::panic::catch_unwind(std::panic::AssertUnwindSafe(child))
            .unwrap_or_else(|panic| {
                let message = panic
                    .downcast_ref::<&str>()
                    .map(ToString::to_string)
                    .or_else(|| panic.downcast_ref::<String>().cloned());
                json!({ "panicked": message })
            });
        let payload = reported.to_string();
        let ok = write_report_raw(&report_path, payload.as_bytes());
        // SAFETY: `_exit` ends the child immediately without running parent
        // destructors or `atexit` handlers.
        unsafe { libc::_exit(i32::from(!ok)) }
    }
    let exit = waited(pid);
    assert_eq!(exit, ChildExit::Exited(0), "the child ended with {exit}");
    let raw = std::fs::read_to_string(report)
        .expect("invariant: forked child wrote its JSON report before exiting 0");
    serde_json::from_str(&raw).expect("invariant: forked child wrote valid JSON")
}

/// On macOS, pause briefly before `libc::fork()` so recently completed
/// background worker tasks (such as `BlockingRuntime::wait` tasks) release
/// `os_unfair_lock`-backed mutexes and park before `fork()` snapshots memory.
#[cfg(target_os = "macos")]
#[expect(
    clippy::disallowed_methods,
    reason = "pre-fork settle runs on the test thread outside any async worker"
)]
fn settle_before_fork() {
    std::thread::sleep(Duration::from_millis(50));
}

#[cfg(not(target_os = "macos"))]
fn settle_before_fork() {}

/// Writes `bytes` to `path` using raw POSIX `open`/`write`/`close` so the
/// forked child does not touch Rust `std::fs` path machinery right before
/// `_exit`.
fn write_report_raw(path: &CStr, bytes: &[u8]) -> bool {
    let fd = loop {
        // SAFETY: `path` is a valid NUL-terminated C string prepared before
        // `fork()`. `0o600 as libc::c_uint` matches C's default argument promotion
        // for variadic `open(..., mode_t)` on both Linux (`u32`) and macOS (`u16`).
        let fd = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
                0o600 as libc::c_uint,
            )
        };
        if fd >= 0 {
            break fd;
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return false;
        }
    };
    let mut written = 0;
    let mut ok = true;
    while written < bytes.len() {
        let remaining = &bytes[written..];
        // SAFETY: `fd` is an open writable file descriptor and `remaining` is
        // valid for `remaining.len()` readable bytes.
        let count = unsafe { libc::write(fd, remaining.as_ptr().cast(), remaining.len()) };
        if count < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            ok = false;
            break;
        }
        if count == 0 {
            ok = false;
            break;
        }
        let Ok(step) = usize::try_from(count) else {
            ok = false;
            break;
        };
        written += step;
    }
    // SAFETY: `fd` was opened above and is closed once here.
    let closed = unsafe { libc::close(fd) };
    ok && closed == 0
}

/// How a forked child process terminated, decoded from `waitpid`'s raw status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChildExit {
    /// Exited normally with `WEXITSTATUS`.
    Exited(i32),
    /// Terminated by signal `WTERMSIG` (plus whether `WCOREDUMP` was set).
    Signaled { signal: i32, core_dumped: bool },
    /// Any other raw `waitpid` status.
    Other(i32),
}

impl ChildExit {
    fn from_wait_status(status: libc::c_int) -> Self {
        if libc::WIFEXITED(status) {
            Self::Exited(libc::WEXITSTATUS(status))
        } else if libc::WIFSIGNALED(status) {
            Self::Signaled {
                signal: libc::WTERMSIG(status),
                core_dumped: libc::WCOREDUMP(status),
            }
        } else {
            Self::Other(status)
        }
    }
}

impl fmt::Display for ChildExit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Exited(code) => write!(formatter, "exit status {code}"),
            Self::Signaled {
                signal,
                core_dumped,
            } => {
                let core = if core_dumped { " (core dumped)" } else { "" };
                match signal_name(signal) {
                    Some(name) => write!(formatter, "signal {name} ({signal}){core}"),
                    None => write!(formatter, "signal {signal}{core}"),
                }
            }
            Self::Other(raw) => write!(formatter, "raw wait status {raw:#x}"),
        }
    }
}

fn signal_name(signal: i32) -> Option<&'static str> {
    Some(match signal {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGILL => "SIGILL",
        libc::SIGTRAP => "SIGTRAP",
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGFPE => "SIGFPE",
        libc::SIGKILL => "SIGKILL",
        libc::SIGUSR1 => "SIGUSR1",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGUSR2 => "SIGUSR2",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGALRM => "SIGALRM",
        libc::SIGTERM => "SIGTERM",
        libc::SIGXCPU => "SIGXCPU",
        libc::SIGXFSZ => "SIGXFSZ",
        libc::SIGSYS => "SIGSYS",
        _ => return None,
    })
}

/// How the child `pid` ended once reaped, or a panic once [`FORK_PATIENCE`]
/// runs out, the child then killed.
#[expect(
    clippy::disallowed_methods,
    reason = "the parent waits for its forked child on its own thread, outside any async worker"
)]
fn waited(pid: libc::pid_t) -> ChildExit {
    let mut status = 0;
    let deadline = Instant::now() + FORK_PATIENCE;
    loop {
        // SAFETY: `status` outlives the call, which writes one `c_int`.
        let ended = unsafe { libc::waitpid(pid, &raw mut status, libc::WNOHANG) };
        if ended < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            panic!("waitpid({pid}) failed: {error}");
        }
        if ended == pid {
            return ChildExit::from_wait_status(status);
        }
        if Instant::now() >= deadline {
            // SAFETY: `pid` is the child this test forked, not yet reaped.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
            loop {
                // SAFETY: `status` outlives the call, which writes one `c_int`.
                let reaped = unsafe { libc::waitpid(pid, &raw mut status, 0) };
                if reaped >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    break;
                }
            }
            panic!(
                "the child did not report within {FORK_PATIENCE:?}: it waits for its parent's tasks"
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_a_forked_child_returns_json_report_from_child() {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("child.json");
        let value = in_a_forked_child(&report, || json!({ "ok": true, "n": 42 }));
        assert_eq!(value, json!({ "ok": true, "n": 42 }));
    }

    #[test]
    fn waited_reports_terminating_signal_number_and_name() {
        // SAFETY: child immediately terminates itself with SIGTERM without
        // touching any parent state or destructors.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "{}", io::Error::last_os_error());
        if pid == 0 {
            // SAFETY: terminating our own forked child with SIGTERM.
            unsafe {
                libc::kill(libc::getpid(), libc::SIGTERM);
                libc::_exit(1);
            }
        }
        let exit = waited(pid);
        assert!(
            matches!(
                exit,
                ChildExit::Signaled {
                    signal: libc::SIGTERM,
                    ..
                }
            ),
            "expected SIGTERM, got {exit}"
        );
        assert!(exit.to_string().contains("SIGTERM"), "{exit}");
    }
}
