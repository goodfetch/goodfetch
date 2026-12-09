//! Single ADR 0127 error classification boundary for Box Content API v2.0.

use goodfetch_sink_http::error::SinkFailureKind;
use http::StatusCode;
use serde_json::Value;

/// Classifies Box Content API error responses into [`SinkFailureKind`].
#[must_use]
pub(crate) fn classify_box_error(status: StatusCode, body: &str) -> Option<SinkFailureKind> {
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Some(SinkFailureKind::QuotaExhausted);
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(body)
        && let Some(code) = parsed.get("code").and_then(Value::as_str)
    {
        match code {
            "rate_limit_exceeded"
            | "storage_limit_exceeded"
            | "file_size_limit_exceeded"
            | "max_users_exceeded" => return Some(SinkFailureKind::QuotaExhausted),
            "access_denied_insufficient_permissions"
            | "unauthorized"
            | "forbidden"
            | "invalid_token" => return Some(SinkFailureKind::Auth),
            "not_found" | "trashed" | "item_trashed" => return Some(SinkFailureKind::Gone),
            "bad_request" | "item_name_invalid" | "item_name_too_long" => {
                return Some(SinkFailureKind::RejectedRecords);
            }
            "internal_server_error" | "unavailable" | "operation_blocked_temporary" => {
                return Some(SinkFailureKind::Transient);
            }
            _ => {}
        }
    }
    None
}

/// Returns `true` when Box `409` indicates `item_name_in_use`.
#[must_use]
pub(crate) fn is_box_name_conflict(status: StatusCode, body: &str) -> bool {
    status == StatusCode::CONFLICT && body.contains("item_name_in_use")
}

#[cfg(test)]
mod tests {
    use goodfetch_sink_http::error::{SinkFailureKind, classify_http_response};
    use http::StatusCode;
    use rstest::rstest;

    use super::classify_box_error;

    #[rstest]
    #[case::rate_limit_429(
        StatusCode::TOO_MANY_REQUESTS,
        r#"{"code":"rate_limit_exceeded","status":429}"#,
        SinkFailureKind::QuotaExhausted
    )]
    #[case::storage_limit_403(
        StatusCode::FORBIDDEN,
        r#"{"code":"storage_limit_exceeded","status":403}"#,
        SinkFailureKind::QuotaExhausted
    )]
    #[case::auth_401(
        StatusCode::UNAUTHORIZED,
        r#"{"code":"unauthorized","status":401}"#,
        SinkFailureKind::Auth
    )]
    #[case::not_found(
        StatusCode::NOT_FOUND,
        r#"{"code":"not_found","status":404}"#,
        SinkFailureKind::Gone
    )]
    #[case::unrecognized(StatusCode::IM_A_TEAPOT, "mystery", SinkFailureKind::Unrecognized)]
    fn classifies_box_failures(
        #[case] status: StatusCode,
        #[case] body: &str,
        #[case] expected: SinkFailureKind,
    ) {
        assert_eq!(
            classify_http_response(status, body, classify_box_error),
            expected
        );
    }
}
