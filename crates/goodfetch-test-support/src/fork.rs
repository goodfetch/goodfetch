//! Shared Unix `fork` harness for pre-fork SDK tests (ADRs 0062, 0078):
//! runs a closure inside a forked child process, reports its JSON output back
//! to the parent without running parent destructors (`_exit`), polls an async
//! call once without a runtime to prove immediate `connection_forked` failure,
//! and formats the expected error payload.
#![expect(
    unsafe_code,
    reason = "the helper forks its own process with `libc::fork`, waits with `libc::waitpid`, kills stalled children with `libc::kill` and ends the child with `libc::_exit` (STYLE.md, `unsafe`)"
)]

use std::future::{Future as _, IntoFuture};
use std::path::Path;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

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
/// Panics if `fork` or `waitpid` fails, the child exits non-zero or via a
/// signal, the child exceeds [`FORK_PATIENCE`], or `report` cannot be read.
#[expect(
    clippy::disallowed_methods,
    reason = "the child writes its report, and the parent reads it, outside any async worker"
)]
pub fn in_a_forked_child(report: &Path, child: impl FnOnce() -> Value) -> Value {
    // SAFETY: the child runs only `child`, catching panics, then calls
    // `_exit` so it never returns past the fork into the test harness.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "{}", std::io::Error::last_os_error());
    if pid == 0 {
        let reported = std::panic::catch_unwind(std::panic::AssertUnwindSafe(child))
            .unwrap_or_else(|panic| {
                let message = panic
                    .downcast_ref::<&str>()
                    .map(ToString::to_string)
                    .or_else(|| panic.downcast_ref::<String>().cloned());
                json!({ "panicked": message })
            });
        let written = std::fs::write(report, reported.to_string());
        // SAFETY: `_exit` ends the child immediately without running parent
        // destructors or `atexit` handlers.
        unsafe { libc::_exit(i32::from(written.is_err())) }
    }
    let status = waited(pid);
    assert_eq!(status, Some(0), "the child ended with {status:?}");
    let raw = std::fs::read_to_string(report)
        .expect("invariant: forked child wrote its JSON report before exiting 0");
    serde_json::from_str(&raw).expect("invariant: forked child wrote valid JSON")
}

/// The exit code of the child `pid` once it exits, `None` when a signal ended
/// it, or a panic once [`FORK_PATIENCE`] runs out, the child then killed.
#[expect(
    clippy::disallowed_methods,
    reason = "the parent waits for its forked child on its own thread, outside any async worker"
)]
fn waited(pid: libc::pid_t) -> Option<i32> {
    let mut status = 0;
    let mut elapsed = Duration::ZERO;
    loop {
        // SAFETY: `status` outlives the call, which writes one `c_int`.
        let ended = unsafe { libc::waitpid(pid, &raw mut status, libc::WNOHANG) };
        assert!(ended >= 0, "{}", std::io::Error::last_os_error());
        if ended == pid {
            return libc::WIFEXITED(status).then(|| libc::WEXITSTATUS(status));
        }
        if elapsed >= FORK_PATIENCE {
            // SAFETY: `pid` is the child this test forked, not yet reaped.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, &raw mut status, 0);
            }
            panic!(
                "the child did not report within {FORK_PATIENCE:?}: it waits for its parent's tasks"
            );
        }
        std::thread::sleep(Duration::from_millis(10));
        elapsed += Duration::from_millis(10);
    }
}
