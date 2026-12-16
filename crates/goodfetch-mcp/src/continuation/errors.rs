//! Typed error builders, execution-bound resolution, CSPRNG handle generation,
//! and UTC timestamp formatting for MCP call continuation (spec #4770, #4834).

use goodfetch_protocol::catalog::ErrorCodeDefinition;
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject, ProtocolFailure};
use goodfetch_protocol::mcp::{
    CONTINUATION_CAPACITY_EXCEEDED, CONTINUATION_EXPIRED, CONTINUATION_NOT_FOUND,
    CONTINUATION_OWNER_LOST, CONTINUATION_READ_CANCELLED, CONTINUATION_UNSUPPORTED,
    ContinuationCapacityExceededDetails, ContinuationCapacityLimit, ContinuationExpiredDetails,
    ContinuationNotFoundDetails, ContinuationOwnerLostDetails, ContinuationReadCancelledDetails,
    ContinuationUnsupportedDetails, ContinuationUnsupportedReason,
};
use serde::Serialize;
use serde_json::{Map, Value};

use super::types::ExecutionBound;

pub(super) fn resolve_execution_bound(
    arguments: &Map<String, Value>,
    timeout_setting: Option<&'static str>,
    resolved_engine_timeout_ms: Option<u64>,
) -> Result<ExecutionBound, ErrorObject> {
    if let Some(raw_timeout) = arguments.get("timeout") {
        if raw_timeout.is_null() {
            return Err(unsupported_error(
                ContinuationUnsupportedReason::UnboundedExecution,
                "MCP call continuation requires a finite execution bound; `timeout: null` leaves the call unbounded."
                    .to_owned(),
                "Pass a positive finite `timeout` in milliseconds shorter than `mcp.continuation.retention_ms`."
                    .to_owned(),
            ));
        }
        let Some(ms) = raw_timeout.as_u64().filter(|&v| v >= 1) else {
            return Err(unsupported_error(
                ContinuationUnsupportedReason::InvalidBound,
                "`timeout` must be a positive whole number of milliseconds for call continuation."
                    .to_owned(),
                "Pass a positive integer `timeout` in milliseconds.".to_owned(),
            ));
        };
        return Ok(ExecutionBound::ExplicitArgumentMs(ms));
    }

    if let (Some(_setting_key), Some(duration_ms)) = (
        timeout_setting,
        resolved_engine_timeout_ms.filter(|&v| v >= 1),
    ) {
        return Ok(ExecutionBound::EngineTimeoutSetting { duration_ms });
    }

    Err(unsupported_error(
        ContinuationUnsupportedReason::UnboundedExecution,
        "MCP call continuation requires a finite execution bound, and neither a positive `timeout` argument nor a finite engine `timeout.*` setting was resolved."
            .to_owned(),
        "Pass an explicit positive `timeout` argument shorter than `mcp.continuation.retention_ms`."
            .to_owned(),
    ))
}

pub(super) fn generate_continuation_id() -> Result<String, ErrorObject> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(|err| {
        unsupported_error(
            ContinuationUnsupportedReason::UnconfiguredLimits,
            format!("OS CSPRNG failed while generating a continuation handle: {err}"),
            "Retry the request or invoke the tool without `continuation`.".to_owned(),
        )
    })?;
    Ok(data_encoding::HEXLOWER.encode(&bytes))
}

/// Builds a canonical `continuation_unsupported` error for disabled continuation.
#[must_use]
pub(crate) fn continuation_disabled_error() -> ErrorObject {
    unsupported_error(
        ContinuationUnsupportedReason::Disabled,
        "MCP call continuation is disabled (`mcp.continuation.enabled` is false).".to_owned(),
        "Enable `mcp.continuation.enabled` and configure `mcp.continuation.*` Limits, or call the tool without `continuation`."
            .to_owned(),
    )
}

/// Builds a canonical `continuation_unsupported` [`ErrorObject`].
#[must_use]
pub(super) fn unsupported_error(
    reason: ContinuationUnsupportedReason,
    message: String,
    fix: String,
) -> ErrorObject {
    build_error(
        &CONTINUATION_UNSUPPORTED,
        message,
        ContinuationUnsupportedDetails {
            reason,
            fix: Some(fix),
        },
    )
}

pub(super) fn capacity_exceeded_error(
    limit: ContinuationCapacityLimit,
    max: u64,
    message: String,
    fix: String,
) -> ErrorObject {
    build_error(
        &CONTINUATION_CAPACITY_EXCEEDED,
        message,
        ContinuationCapacityExceededDetails {
            limit,
            max,
            fix: Some(fix),
        },
    )
}

/// Builds a canonical `continuation_not_found` [`ErrorObject`] that reveals
/// nothing about whether another caller owns the handle.
#[must_use]
pub(super) fn not_found_error() -> ErrorObject {
    build_error(
        &CONTINUATION_NOT_FOUND,
        "No continued call matching that handle is visible to this caller and profile.".to_owned(),
        ContinuationNotFoundDetails {
            uncertain_effect: true,
            fix: Some(
                "Do not replay an Effect automatically. Inspect an authorized outcome reference (such as `run_progress` or `run_report`) if one exists."
                    .to_owned(),
            ),
        },
    )
}

pub(super) fn expired_error(expires_at: &str) -> ErrorObject {
    build_error(
        &CONTINUATION_EXPIRED,
        format!("The continued call expired at {expires_at} and its retained output was evicted."),
        ContinuationExpiredDetails {
            expires_at: expires_at.to_owned(),
            fix: Some(
                "Inspect an authorized outcome reference if one exists, or explicitly decide whether starting a new call is safe."
                    .to_owned(),
            ),
        },
    )
}

pub(super) fn read_cancelled_error(continuation_id: &str, expires_at: &str) -> ErrorObject {
    build_error(
        &CONTINUATION_READ_CANCELLED,
        "The waiting `continuation_read` request was cancelled; the underlying call keeps running with its original expiry."
            .to_owned(),
        ContinuationReadCancelledDetails {
            continuation_id: continuation_id.to_owned(),
            expires_at: expires_at.to_owned(),
            fix: Some(
                "Call `continuation_read` again with the same `cursor` before `expires_at`, or call `continuation_cancel` to stop the underlying call."
                    .to_owned(),
            ),
        },
    )
}

pub(super) fn owner_lost_error(uncertain_effect: bool, reason: &str) -> ErrorObject {
    build_error(
        &CONTINUATION_OWNER_LOST,
        reason.to_owned(),
        ContinuationOwnerLostDetails {
            uncertain_effect,
            fix: Some(
                "The server did not replay or restart the call. Inspect an authorized outcome reference before deciding whether to invoke again."
                    .to_owned(),
            ),
        },
    )
}

pub(super) fn invalid_params_error(message: String, fix: String) -> ErrorObject {
    let mut details = Map::new();
    details.insert("fix".to_owned(), Value::String(fix));
    ErrorObject {
        code: ProtocolFailure::InvalidParams.code(),
        message,
        data: ErrorData {
            code: ProtocolFailure::InvalidParams.name().to_owned(),
            retryable: false,
            details,
        },
    }
}

fn build_error<T: Serialize>(
    definition: &ErrorCodeDefinition,
    message: String,
    details: T,
) -> ErrorObject {
    let map = serde_json::to_value(details)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    ErrorObject::from_definition(definition, message, map)
}

/// Formats a Unix epoch timestamp in milliseconds as an RFC 3339 UTC string
/// (`YYYY-MM-DDTHH:MM:SS.sssZ`) without calling `SystemTime::now()`.
#[must_use]
pub(super) fn format_rfc3339_utc_ms(epoch_ms: u64) -> String {
    let total_secs = epoch_ms / 1_000;
    let millis = epoch_ms % 1_000;
    let days = i64::try_from(total_secs / 86_400).unwrap_or(i64::MAX / 2);
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    // Civil date from Unix days (Howard Hinnant's Euclidean affine algorithm).
    let z = days.saturating_add(719_468);
    let era = z.div_euclid(146_097);
    let doe = u64::try_from(z.rem_euclid(146_097)).unwrap_or(0);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = i64::try_from(yoe).unwrap_or(0) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}
