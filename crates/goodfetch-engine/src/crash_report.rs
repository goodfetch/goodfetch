//! Crash reports (ADR 0043): a panic in any thread of the process writes a
//! report into a folder on the machine, its message, where it happened, the
//! thread and a backtrace, and logs where the report is. Nothing reads the
//! folder but a person: no report is ever sent.

use std::borrow::Cow;
use std::cell::Cell;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use goodfetch_protocol::connection::{ENGINE_PANICKED, EnginePanickedDetails, PanicEnded};

use crate::CallError;
use crate::clock::Clock;
use crate::mask::{Masks, Scope};
use crate::metrics::Metrics;

/// Writes a crash report into `folder` for each panic of this process,
/// headed by `executable`, its name and version, and timed by `clock`, in
/// place of the panic's line on stderr; every value a live Run resolved is
/// masked in it by `masks`, the engine's, as what the engine keeps.
pub fn record_panics(folder: PathBuf, executable: String, clock: Clock, masks: Masks) {
    std::panic::set_hook(Box::new(move |panic| {
        let report = report(&executable, clock, panic, &masks);
        match write(&folder, &report) {
            Ok((path, name)) => {
                LAST_WRITTEN.set(Some(name));
                tracing::error!(
                    report = %path.display(),
                    "the process panicked; its crash report stays on this machine"
                );
            }
            Err(error) => {
                LAST_WRITTEN.set(None);
                tracing::error!(
                    %error,
                    folder = %folder.display(),
                    "the process panicked, and its crash report cannot be written"
                );
            }
        }
    }));
}

thread_local! {
    /// The file name of the crash report of this thread's latest panic,
    /// until whoever caught that panic takes it; `None` when its report
    /// could not be written.
    static LAST_WRITTEN: Cell<Option<String>> = const { Cell::new(None) };
}

/// The file name of the crash report written for the panic the caller just
/// caught, on the thread that panicked: `None` when the process records
/// no panics ([`record_panics`]), or when the report could not be written.
/// The hook runs on the panicking thread before it unwinds, and
/// [`resume_unwind`] hands the name on with a panic it moves to another
/// thread, so a caller that takes it where it caught the unwind reads its
/// own panic's.
pub(crate) fn take_written() -> Option<String> {
    LAST_WRITTEN.take()
}

/// A copy of the file name of this thread's latest crash report without
/// clearing it: used when an interrupted lock's guard tells its owner during
/// unwind, so the call watch still reads the name too (ADR 0148).
pub(crate) fn last_written() -> Option<String> {
    LAST_WRITTEN.with(|written| {
        let name = written.take();
        written.set(name.clone());
        name
    })
}

/// `engine_panicked` for a panic the caller just caught, on the thread that
/// panicked, which ended what `ended` names, as `message` tells it: counted
/// on `metrics`, it names the crash report the panic left, when one was
/// written, and never the panic's own text (ADR 0148).
pub fn engine_panicked(metrics: &Metrics, ended: PanicEnded, message: &str) -> CallError {
    engine_panicked_told(
        metrics,
        &EnginePanickedDetails {
            ended,
            id: None,
            crash_report: take_written(),
        },
        message,
    )
}

/// `engine_panicked` for a panic told to an owner on another thread
/// ([`TaskOwner::panicked_crash_report`](crate::tasks::TaskOwner::panicked_crash_report)),
/// as `message` tells it, with `details`: what it ended, that one's ID,
/// and the name of the crash report the panic left. It is counted on
/// `metrics` as [`engine_panicked`] counts its own.
pub fn engine_panicked_told(
    metrics: &Metrics,
    details: &EnginePanickedDetails,
    message: &str,
) -> CallError {
    metrics.panicked(details.ended);
    CallError::new(&ENGINE_PANICKED, message, details)
}

/// Resumes `panic`, caught on another thread, on this one, with `written`,
/// the name [`take_written`] took where it was caught: resuming runs no
/// panic hook, so the panic's report is named here for whoever catches it.
pub(crate) fn resume_unwind(panic: Box<dyn std::any::Any + Send>, written: Option<String>) -> ! {
    LAST_WRITTEN.set(written);
    std::panic::resume_unwind(panic)
}

/// The report of `panic`.
fn report(
    executable: &str,
    clock: Clock,
    panic: &std::panic::PanicHookInfo<'_>,
    masks: &Masks,
) -> Report {
    let at = clock.timestamp();
    let message = panic
        .payload()
        .downcast_ref::<&str>()
        .map(|message| (*message).to_owned())
        .or_else(|| panic.payload().downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic with no message".to_owned());
    let mut text = String::new();
    let _ = writeln!(text, "Crash report of {executable}");
    let _ = writeln!(text, "time: {at}");
    let _ = writeln!(
        text,
        "thread: {}",
        std::thread::current().name().unwrap_or("unnamed")
    );
    if let Some(location) = panic.location() {
        let _ = writeln!(text, "location: {location}");
    }
    let _ = writeln!(text, "message: {message}");
    let _ = writeln!(
        text,
        "backtrace:\n{}",
        std::backtrace::Backtrace::force_capture()
    );
    Report {
        name: format!(
            "crash-{}-{}.txt",
            at.strftime("%Y%m%dT%H%M%S%.fZ"),
            std::process::id()
        ),
        // A panic may break off a change of the masks, whose lock it then
        // holds: the report never waits for it, and withholds its text.
        text: masks.try_apply(&text, Scope::Kept).map_or_else(
            || format!("Crash report of {executable}\n(withheld: the panic broke off a change of the engine's masks)\n"),
            Cow::into_owned,
        ),
    }
}

/// A crash report: its file's name and its text.
struct Report {
    name: String,
    text: String,
}

#[expect(
    clippy::disallowed_methods,
    reason = "a panic hook writes its report where it runs, on the panicking thread, outside any await"
)]
fn write(folder: &Path, report: &Report) -> std::io::Result<(PathBuf, String)> {
    use std::io::Write as _;

    std::fs::create_dir_all(folder)?;
    let stem = report.name.strip_suffix(".txt").unwrap_or(&report.name);
    for attempt in 1_u32..=1024 {
        let name = if attempt == 1 {
            report.name.clone()
        } else {
            format!("{stem}-{attempt}.txt")
        };
        let path = folder.join(&name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                file.write_all(report.text.as_bytes())?;
                return Ok((path, name));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    let path = folder.join(&report.name);
    std::fs::write(&path, &report.text)?;
    Ok((path, report.name.clone()))
}

#[cfg(test)]
mod tests;
