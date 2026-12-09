//! Single ADR 0127 error classification boundary for Notion REST API v1.

use goodfetch_sink_http::error::SinkFailureKind;
use http::StatusCode;
use serde_json::Value;

/// Classifies Notion API v1 error responses into [`SinkFailureKind`].
#[must_use]
pub(crate) fn classify_notion_error(status: StatusCode, body: &str) -> Option<SinkFailureKind> {
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Some(SinkFailureKind::QuotaExhausted);
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(body)
        && let Some(code) = parsed.get("code").and_then(Value::as_str)
    {
        match code {
            "rate_limited" => return Some(SinkFailureKind::QuotaExhausted),
            "unauthorized" | "restricted_resource" => return Some(SinkFailureKind::Auth),
            "object_not_found" => return Some(SinkFailureKind::Gone),
            "validation_error"
            | "invalid_json"
            | "invalid_request"
            | "invalid_request_url"
            | "missing_version" => return Some(SinkFailureKind::RejectedRecords),
            "conflict_error"
            | "service_unavailable"
            | "internal_server_error"
            | "database_connection_unavailable"
            | "gateway_timeout" => return Some(SinkFailureKind::Transient),
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use goodfetch_sink_http::error::{SinkFailureKind, classify_http_response};
    use http::StatusCode;
    use rstest::rstest;

    use super::classify_notion_error;

    #[rstest]
    #[case::rate_limited(
        StatusCode::TOO_MANY_REQUESTS,
        r#"{"object":"error","status":429,"code":"rate_limited","message":"Rate limit exceeded"}"#,
        SinkFailureKind::QuotaExhausted
    )]
    #[case::unauthorized(
        StatusCode::UNAUTHORIZED,
        r#"{"object":"error","status":401,"code":"unauthorized"}"#,
        SinkFailureKind::Auth
    )]
    #[case::not_found(
        StatusCode::NOT_FOUND,
        r#"{"object":"error","status":404,"code":"object_not_found"}"#,
        SinkFailureKind::Gone
    )]
    #[case::validation(
        StatusCode::BAD_REQUEST,
        r#"{"object":"error","status":400,"code":"validation_error"}"#,
        SinkFailureKind::RejectedRecords
    )]
    #[case::conflict(
        StatusCode::CONFLICT,
        r#"{"object":"error","status":409,"code":"conflict_error"}"#,
        SinkFailureKind::Transient
    )]
    #[case::unrecognized(StatusCode::IM_A_TEAPOT, "mystery", SinkFailureKind::Unrecognized)]
    fn classifies_notion_failures(
        #[case] status: StatusCode,
        #[case] body: &str,
        #[case] expected: SinkFailureKind,
    ) {
        assert_eq!(
            classify_http_response(status, body, classify_notion_error),
            expected
        );
    }
}
