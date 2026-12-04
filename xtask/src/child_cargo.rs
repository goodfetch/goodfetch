//! The Cargo that `xtask` starts to build or run the workspace's targets,
//! the JSON messages its builds answer with and the dep-info files they
//! write.
//! `cargo run` gives `xtask` its package's variables (`CARGO_MANIFEST_DIR`,
//! `CARGO_PKG_NAME`, …), and a Cargo that inherits them sees each build
//! script that names one in `rerun-if-env-changed`, as `ring`'s does, as
//! changed: it reruns the script and rebuilds every crate above it, which
//! the next Cargo `just` starts, without them, rebuilds again. Every Cargo
//! `xtask` starts therefore starts here, a build's and a query's alike, and
//! runs without them.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-process ban targets async crates (STYLE.md)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "xtask is a synchronous CLI tool outside loom-tested async crates (ADR 0060)"
)]

use std::ffi::OsStr;
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// The variables `cargo run` sets for the program it runs, but `CARGO`,
/// which names Cargo itself (The Cargo Book, "Environment variables Cargo
/// sets for crates").
const RUN_VARIABLES: [&str; 23] = [
    "CARGO_MANIFEST_DIR",
    "CARGO_MANIFEST_PATH",
    "CARGO_MANIFEST_LINKS",
    "CARGO_PKG_VERSION",
    "CARGO_PKG_VERSION_MAJOR",
    "CARGO_PKG_VERSION_MINOR",
    "CARGO_PKG_VERSION_PATCH",
    "CARGO_PKG_VERSION_PRE",
    "CARGO_PKG_AUTHORS",
    "CARGO_PKG_NAME",
    "CARGO_PKG_DESCRIPTION",
    "CARGO_PKG_HOMEPAGE",
    "CARGO_PKG_REPOSITORY",
    "CARGO_PKG_LICENSE",
    "CARGO_PKG_LICENSE_FILE",
    "CARGO_PKG_RUST_VERSION",
    "CARGO_PKG_README",
    "CARGO_CRATE_NAME",
    "CARGO_BIN_NAME",
    "CARGO_PRIMARY_PACKAGE",
    "CARGO_TARGET_TMPDIR",
    "CARGO_RUSTC_CURRENT_DIR",
    "OUT_DIR",
];

/// `cargo` as a command without the variables of the package `cargo run`
/// started `xtask` from.
pub(crate) fn command(cargo: &OsStr) -> Command {
    let mut command = Command::new(cargo);
    for name in RUN_VARIABLES {
        command.env_remove(name);
    }
    command
}

/// One message of a Cargo build's JSON output (`--message-format json…`),
/// the fields `xtask` reads.
#[derive(serde::Deserialize)]
pub(crate) struct Message {
    pub(crate) reason: String,
    pub(crate) target: Option<MessageTarget>,
    /// The executable a `compiler-artifact` message's target built.
    pub(crate) executable: Option<std::path::PathBuf>,
}

/// The target a [`Message`] is about.
#[derive(serde::Deserialize)]
pub(crate) struct MessageTarget {
    pub(crate) name: String,
    pub(crate) kind: Vec<String>,
    #[serde(default)]
    pub(crate) src_path: Option<std::path::PathBuf>,
}

/// Each message of a Cargo build's JSON output, one a line. Cargo passes on
/// what a proc macro or a build's tool prints among them, so a line that opens
/// no JSON object is none of its messages and is left out. A line that does
/// and is no such message fails, so a change of Cargo's format reads as an
/// error, never as a build that made nothing.
pub(crate) fn messages(stdout: &[u8]) -> anyhow::Result<Vec<Message>> {
    use anyhow::Context as _;

    String::from_utf8_lossy(stdout)
        .lines()
        .filter(|line| line.starts_with('{'))
        .map(|line| {
            serde_json::from_str(line)
                .with_context(|| format!("reading cargo's JSON message: {line}"))
        })
        .collect()
}

/// The paths `text`, a Makefile-style dep-info file, names: each target and
/// prerequisite, with `\ ` read as a space.
pub(crate) fn dep_info_paths(text: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for line in text.lines() {
        let mut token = String::new();
        let mut characters = line.chars().peekable();
        while let Some(character) = characters.next() {
            match character {
                '\\' if characters.peek() == Some(&' ') => {
                    token.push(' ');
                    characters.next();
                }
                ' ' | '\t' => {
                    push(&mut paths, &mut token);
                }
                _ => token.push(character),
            }
        }
        push(&mut paths, &mut token);
    }
    paths
}

fn push(paths: &mut Vec<String>, token: &mut String) {
    let path = token.trim_end_matches(':');
    if !path.is_empty() {
        paths.push(path.to_owned());
    }
    token.clear();
}

/// Typed error marking a child command aborted because a sibling build failed.
#[derive(Debug)]
pub(crate) struct CancelledError(pub(crate) String);

impl std::fmt::Display for CancelledError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cancelled after sibling build failure: {}", self.0)
    }
}

impl std::error::Error for CancelledError {}

/// Returns `true` when `error` is a [`CancelledError`] caused by sibling
/// cancellation rather than a root build failure.
pub(crate) fn is_cancelled_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<CancelledError>().is_some()
}

/// Sets `cancel` when `result` is `Err`, returning `result` unchanged.
pub(crate) fn record_cancel_on_err<T>(
    cancel: &AtomicBool,
    result: anyhow::Result<T>,
) -> anyhow::Result<T> {
    if result.is_err() {
        cancel.store(true, Ordering::Release);
    }
    result
}

/// Waits for `child` to exit while polling `cancel`. On cancellation or a
/// `try_wait` error, kills the child's process group and reaps the child.
pub(crate) fn wait_cancellable(
    child: &mut Child,
    cancel: &AtomicBool,
    what: &str,
) -> anyhow::Result<ExitStatus> {
    use anyhow::Context as _;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {}
            Err(err) => {
                kill_process_group(child);
                let _ = child.wait();
                return Err(err).with_context(|| format!("{what}: waiting"));
            }
        }
        if cancel.load(Ordering::Acquire) {
            kill_process_group(child);
            let _ = child.wait();
            return Err(anyhow::Error::new(CancelledError(what.to_owned())));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Places `command` in its own Unix process group so [`kill_process_group`]
/// terminates the entire child process tree.
#[cfg(unix)]
pub(crate) fn set_own_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt as _;
    command.process_group(0);
}

/// No-op on non-Unix platforms where `CommandExt::process_group` is unavailable.
#[cfg(not(unix))]
pub(crate) fn set_own_process_group(_command: &mut Command) {}

/// Sends `SIGKILL` to `child`'s process group on Unix (created by
/// [`set_own_process_group`]) and falls back to `child.kill()`.
#[cfg(unix)]
#[expect(
    unsafe_code,
    reason = "terminates the entire child process group created by CommandExt::process_group(0)"
)]
pub(crate) fn kill_process_group(child: &mut Child) {
    if let Ok(pgid) = i32::try_from(child.id())
        && pgid > 0
    {
        // SAFETY: `pgid > 0` targets a child process group created by this
        // process via `CommandExt::process_group(0)`.
        unsafe {
            let _ = libc::kill(-pgid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
}

/// Terminates `child` on non-Unix platforms.
#[cfg(not(unix))]
pub(crate) fn kill_process_group(child: &mut Child) {
    let _ = child.kill();
}

#[cfg(test)]
mod tests {
    use super::{dep_info_paths, messages};

    const ARTIFACT: &str = r#"{"reason":"compiler-artifact","target":{"name":"collie","kind":["bin"]},"executable":"/target/collie"}"#;

    #[test]
    fn a_line_a_proc_macro_printed_among_the_messages_is_left_out() {
        let output = format!("a line a macro printed\n{ARTIFACT}\n\n");

        let read = messages(output.as_bytes()).unwrap();

        assert_eq!(
            read.iter()
                .map(|message| message.reason.as_str())
                .collect::<Vec<_>>(),
            ["compiler-artifact"]
        );
    }

    #[test]
    fn a_line_that_opens_an_object_cargo_never_writes_is_an_error() {
        let output = format!("{ARTIFACT}\n{{\"kind\":\"no reason\"}}\n");

        assert!(messages(output.as_bytes()).is_err());
    }

    #[test]
    fn dep_info_lists_each_target_and_prerequisite() {
        let text = "/r/target/debug/deps/it-1.d: crates/a/tests/it/main.rs /r/TESTING.md my\\ file.rs\n\ncrates/a/tests/it/main.rs:\n/r/TESTING.md:\n";

        assert_eq!(
            dep_info_paths(text),
            [
                "/r/target/debug/deps/it-1.d",
                "crates/a/tests/it/main.rs",
                "/r/TESTING.md",
                "my file.rs",
                "crates/a/tests/it/main.rs",
                "/r/TESTING.md",
            ]
        );
    }
}
