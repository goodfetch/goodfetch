//! Single ADR 0127 error classification boundary for Airtable Web API v0.

use goodfetch_sink_http::error::{HttpSinkError, SinkFailureKind};
use http::StatusCode;
use serde_json::Value;

/// Airtable's published 30-second rate-limit backoff window when `Retry-After`
/// is omitted.
pub(crate) const AIRTABLE_DEFAULT_RETRY_AFTER_MS: u64 = 30_000;

/// Classifies Airtable Web API v0 error responses into [`SinkFailureKind`].
#[must_use]
pub(crate) fn classify_airtable_error(status: StatusCode, body: &str) -> Option<SinkFailureKind> {
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Some(SinkFailureKind::QuotaExhausted);
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(body)
        && let Some(err_val) = parsed.get("error")
    {
        let err_type = err_val
            .as_str()
            .or_else(|| err_val.get("type").and_then(Value::as_str))
            .unwrap_or_default();
        match err_type {
            "RATE_LIMIT_REACHED" | "PUBLIC_API_BILLING_LIMIT_EXCEEDED" | "TOO_MANY_REQUESTS" => {
                return Some(SinkFailureKind::QuotaExhausted);
            }
            "AUTHENTICATION_REQUIRED"
            | "INVALID_PERMISSIONS"
            | "INVALID_PERMISSIONS_OR_MODEL_NOT_FOUND" => return Some(SinkFailureKind::Auth),
            "TABLE_NOT_FOUND" | "NOT_FOUND" | "MODEL_ID_NOT_FOUND" => {
                return Some(SinkFailureKind::Gone);
            }
            "INVALID_VALUE_FOR_COLUMN"
            | "UNKNOWN_FIELD_NAME"
            | "INVALID_REQUEST_BODY"
            | "INVALID_RECORDS"
            | "ROW_DOES_NOT_EXIST" => return Some(SinkFailureKind::RejectedRecords),
            "SERVICE_UNAVAILABLE" | "INTERNAL_SERVER_ERROR" => {
                return Some(SinkFailureKind::Transient);
            }
            _ => {}
        }
    }
    None
}

/// Applies Airtable's default 30 s retry-after when a quota error omits `Retry-After`.
#[must_use]
pub(crate) fn with_airtable_backoff(err: HttpSinkError) -> HttpSinkError {
    if err.kind == SinkFailureKind::QuotaExhausted && err.retry_after_ms.is_none() {
        err.with_retry_after_ms(AIRTABLE_DEFAULT_RETRY_AFTER_MS)
    } else {
        err
    }
}

#[cfg(test)]
mod tests {
    use goodfetch_sink_http::error::{SinkFailureKind, classify_http_response};
    use http::StatusCode;
    use rstest::rstest;

    use super::classify_airtable_error;

    #[rstest]
    #[case::rate_limit_429(
        StatusCode::TOO_MANY_REQUESTS,
        r#"{"error":{"type":"RATE_LIMIT_REACHED","message":"5 req/s exceeded"}}"#,
        SinkFailureKind::QuotaExhausted
    )]
    #[case::billing_limit_402(
        StatusCode::PAYMENT_REQUIRED,
        r#"{"error":{"type":"PUBLIC_API_BILLING_LIMIT_EXCEEDED"}}"#,
        SinkFailureKind::QuotaExhausted
    )]
    #[case::auth_401(
        StatusCode::UNAUTHORIZED,
        r#"{"error":{"type":"AUTHENTICATION_REQUIRED"}}"#,
        SinkFailureKind::Auth
    )]
    #[case::table_not_found(
        StatusCode::NOT_FOUND,
        r#"{"error":"TABLE_NOT_FOUND"}"#,
        SinkFailureKind::Gone
    )]
    #[case::rejected_422(
        StatusCode::UNPROCESSABLE_ENTITY,
        r#"{"error":{"type":"INVALID_VALUE_FOR_COLUMN"}}"#,
        SinkFailureKind::RejectedRecords
    )]
    #[case::unrecognized(StatusCode::IM_A_TEAPOT, "mystery", SinkFailureKind::Unrecognized)]
    fn classifies_airtable_failures(
        #[case] status: StatusCode,
        #[case] body: &str,
        #[case] expected: SinkFailureKind,
    ) {
        assert_eq!(
            classify_http_response(status, body, classify_airtable_error),
            expected
        );
    }
}
