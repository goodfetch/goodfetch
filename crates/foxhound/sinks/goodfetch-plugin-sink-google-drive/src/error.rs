//! Single ADR 0127 error classification boundary for Google Drive API v3.

use goodfetch_sink_http::error::SinkFailureKind;
use http::StatusCode;
use serde_json::Value;

/// Classifies Google Drive API v3 error bodies into [`SinkFailureKind`].
#[must_use]
pub(crate) fn classify_drive_error(status: StatusCode, body: &str) -> Option<SinkFailureKind> {
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Some(SinkFailureKind::QuotaExhausted);
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(body)
        && let Some(err) = parsed.get("error")
    {
        if let Some(grpc_status) = err.get("status").and_then(Value::as_str)
            && grpc_status.eq_ignore_ascii_case("RESOURCE_EXHAUSTED")
        {
            return Some(SinkFailureKind::QuotaExhausted);
        }
        if let Some(errors) = err.get("errors").and_then(Value::as_array) {
            for item in errors {
                if let Some(reason) = item.get("reason").and_then(Value::as_str) {
                    match reason {
                        "rateLimitExceeded"
                        | "userRateLimitExceeded"
                        | "quotaExceeded"
                        | "storageQuotaExceeded"
                        | "dailyLimitExceeded"
                        | "sharingRateLimitExceeded" => {
                            return Some(SinkFailureKind::QuotaExhausted);
                        }
                        "authError" | "insufficientPermissions" | "forbidden" => {
                            return Some(SinkFailureKind::Auth);
                        }
                        "notFound" => return Some(SinkFailureKind::Gone),
                        "backendError" | "internalError" => {
                            return Some(SinkFailureKind::Transient);
                        }
                        "invalid" | "badRequest" => return Some(SinkFailureKind::RejectedRecords),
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

    use super::classify_drive_error;

    #[rstest]
    #[case::rate_limit_403(
        StatusCode::FORBIDDEN,
        r#"{"error":{"code":403,"errors":[{"reason":"userRateLimitExceeded"}]}}"#,
        SinkFailureKind::QuotaExhausted
    )]
    #[case::storage_quota_403(
        StatusCode::FORBIDDEN,
        r#"{"error":{"code":403,"errors":[{"reason":"storageQuotaExceeded"}]}}"#,
        SinkFailureKind::QuotaExhausted
    )]
    #[case::too_many_requests(StatusCode::TOO_MANY_REQUESTS, "", SinkFailureKind::QuotaExhausted)]
    #[case::auth_401(StatusCode::UNAUTHORIZED, "", SinkFailureKind::Auth)]
    #[case::not_found(StatusCode::NOT_FOUND, "", SinkFailureKind::Gone)]
    #[case::unrecognized(StatusCode::IM_A_TEAPOT, "mystery", SinkFailureKind::Unrecognized)]
    fn classifies_google_drive_failures(
        #[case] status: StatusCode,
        #[case] body: &str,
        #[case] expected: SinkFailureKind,
    ) {
        assert_eq!(
            classify_http_response(status, body, classify_drive_error),
            expected
        );
    }
}
