//! Single ADR 0127 error classification boundary for Google Sheets API v4.

use goodfetch_sink_http::error::SinkFailureKind;
use http::StatusCode;
use serde_json::Value;

/// Classifies Google Sheets API v4 error bodies into [`SinkFailureKind`].
#[must_use]
pub(crate) fn classify_sheets_error(status: StatusCode, body: &str) -> Option<SinkFailureKind> {
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Some(SinkFailureKind::QuotaExhausted);
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(body)
        && let Some(err) = parsed.get("error")
    {
        if let Some(grpc_status) = err.get("status").and_then(Value::as_str) {
            match grpc_status {
                "RESOURCE_EXHAUSTED" => return Some(SinkFailureKind::QuotaExhausted),
                "UNAUTHENTICATED" | "PERMISSION_DENIED" => return Some(SinkFailureKind::Auth),
                "NOT_FOUND" => return Some(SinkFailureKind::Gone),
                "INVALID_ARGUMENT" => return Some(SinkFailureKind::RejectedRecords),
                "UNAVAILABLE" | "DEADLINE_EXCEEDED" | "ABORTED" | "INTERNAL" => {
                    return Some(SinkFailureKind::Transient);
                }
                _ => {}
            }
        }
        if let Some(errors) = err.get("errors").and_then(Value::as_array) {
            for item in errors {
                if let Some(reason) = item.get("reason").and_then(Value::as_str) {
                    match reason {
                        "rateLimitExceeded"
                        | "userRateLimitExceeded"
                        | "quotaExceeded"
                        | "RATE_LIMIT_EXCEEDED"
                        | "QUOTA_EXCEEDED" => return Some(SinkFailureKind::QuotaExhausted),
                        "authError" | "forbidden" => return Some(SinkFailureKind::Auth),
                        "notFound" => return Some(SinkFailureKind::Gone),
                        "badRequest" | "invalid" => return Some(SinkFailureKind::RejectedRecords),
                        "backendError" | "internalError" => {
                            return Some(SinkFailureKind::Transient);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use goodfetch_sink_http::error::{SinkFailureKind, classify_http_response};
    use http::StatusCode;
    use rstest::rstest;

    use super::classify_sheets_error;

    #[rstest]
    #[case::quota_429(
        StatusCode::TOO_MANY_REQUESTS,
        r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED"}}"#,
        SinkFailureKind::QuotaExhausted
    )]
    #[case::quota_403(
        StatusCode::FORBIDDEN,
        r#"{"error":{"code":403,"errors":[{"reason":"rateLimitExceeded"}]}}"#,
        SinkFailureKind::QuotaExhausted
    )]
    #[case::auth_401(
        StatusCode::UNAUTHORIZED,
        r#"{"error":{"code":401,"status":"UNAUTHENTICATED"}}"#,
        SinkFailureKind::Auth
    )]
    #[case::not_found(
        StatusCode::NOT_FOUND,
        r#"{"error":{"code":404,"status":"NOT_FOUND"}}"#,
        SinkFailureKind::Gone
    )]
    #[case::unrecognized(StatusCode::IM_A_TEAPOT, "mystery", SinkFailureKind::Unrecognized)]
    fn classifies_google_sheets_failures(
        #[case] status: StatusCode,
        #[case] body: &str,
        #[case] expected: SinkFailureKind,
    ) {
        assert_eq!(
            classify_http_response(status, body, classify_sheets_error),
            expected
        );
    }
}
