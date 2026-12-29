//! Run `Lifecycle` termination classification for automatic Daemon Response
//! recording publication (ADR 0102, 2026-12-28 amendment).
//!
//! Automatic publication runs only when an ending call (`run.finish`,
//! `run.stop`, `run.abort`, `run.report`, `crawl.serve`) confirms that the Run
//! reached a terminal lifecycle: an `Ok` reply whose `lifecycle` is no longer
//! `running`, `run_ended`, or a terminal engine-answered failure outside the
//! closed non-terminal set. Wait-only timeouts, caller cancellations,
//! transport/overload failures, local pre-send validation errors, and
//! non-terminal refusals leave automatic publication armed and write nothing.

use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::Lifecycle;
use serde::Deserialize as _;
use serde_json::Value;

use crate::error::Error;

/// Whether `method` can confirm Run termination and settle an armed Daemon
/// Response recording.
pub(super) fn is_recording_ending_method(method: &str) -> bool {
    matches!(
        method,
        "run.finish" | "run.stop" | "run.abort" | "run.report" | "crawl.serve"
    )
}

/// Whether `lifecycle` confirms the Run is no longer `running`.
pub(super) fn is_ended_lifecycle(lifecycle: Lifecycle) -> bool {
    lifecycle != Lifecycle::Running
}

/// Whether `reply` reports a Run `lifecycle` other than `running`.
pub(super) fn says_ended(reply: &Value) -> bool {
    reply
        .get("lifecycle")
        .and_then(|lifecycle| Lifecycle::deserialize(lifecycle).ok())
        .is_some_and(is_ended_lifecycle)
}

/// Whether `code` is in the closed non-terminal ending error set (ADR 0102):
/// wait-only deadlines, cancellations, transport/overload failures, and
/// non-terminal refusals or contention that do not confirm Run termination.
pub(super) fn is_non_terminal_ending_code(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::DEADLINE_EXCEEDED
            | ErrorCode::CALL_CANCELLED
            | ErrorCode::CONNECTION_LOST
            | ErrorCode::CLOSED
            | ErrorCode::ENGINE_EXITED
            | ErrorCode::CONNECTION_OVERLOADED
            | ErrorCode::TOO_MANY_CALLS
            | ErrorCode::RUN_IN_USE
            | ErrorCode::RUN_BUSY
            | ErrorCode::RUN_CONFLICT
            | ErrorCode::RUN_NOT_FOUND
            | ErrorCode::RUN_INTERRUPTED
            | ErrorCode::RUN_STATE_UNAVAILABLE
            | ErrorCode::RUN_MOVED
            | ErrorCode::TOKEN_NOT_AUTHORIZED
            | ErrorCode::SETTING_INVALID
            | ErrorCode::SETTING_NOT_APPLICABLE
    ) || code.as_str() == ProtocolFailure::InvalidParams.name()
}

/// Whether an ending call's error confirms that the Run reached a terminal
/// lifecycle (`run_ended`, or an engine-answered failure outside the closed
/// non-terminal set). Local client/validation errors (`!is_answer()`) never
/// confirm termination except `run_ended`.
pub(super) fn confirms_run_ended_error(error: &Error) -> bool {
    error.code() == ErrorCode::RUN_ENDED
        || (error.is_answer() && !is_non_terminal_ending_code(error.code()))
}

/// Whether an ending call's outcome confirms Run termination.
pub(super) fn confirms_run_ended(outcome: &Result<Value, Error>) -> bool {
    match outcome {
        Ok(reply) => says_ended(reply),
        Err(error) => confirms_run_ended_error(error),
    }
}

#[cfg(test)]
mod tests;
