//! Single ADR 0127 error classification boundary for Dropbox API v2.

use goodfetch_sink_http::error::SinkFailureKind;
use http::StatusCode;
use serde_json::Value;

/// Classifies Dropbox API v2 errors into [`SinkFailureKind`].
#[must_use]
pub(crate) fn classify_dropbox_error(status: StatusCode, body: &str) -> Option<SinkFailureKind> {
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Some(SinkFailureKind::QuotaExhausted);
    }
    let summary = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            v.get("error_summary")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| body.to_owned());
    let lower = summary.to_ascii_lowercase();
    if lower.contains("too_many_requests")
        || lower.contains("too_many_write_operations")
        || lower.contains("insufficient_space")
        || lower.contains("rate_limit")
    {
        return Some(SinkFailureKind::QuotaExhausted);
    }
    if lower.contains("expired_access_token")
        || lower.contains("invalid_access_token")
        || lower.contains("missing_scope")
        || lower.contains("no_write_permission")
    {
        return Some(SinkFailureKind::Auth);
    }
    if lower.contains("path/not_found") || lower.contains("path_lookup/not_found") {
        return Some(SinkFailureKind::Gone);
    }
    if lower.contains("malformed_path") || lower.contains("disallowed_name") {
        return Some(SinkFailureKind::RejectedRecords);
    }
    None
}

/// Returns `true` when Dropbox `409` indicates a missing folder/file (`not_found`).
#[must_use]
pub(crate) fn is_dropbox_not_found(status: StatusCode, body: &str) -> bool {
    status == StatusCode::CONFLICT && body.contains("not_found")
}

/// Returns `true` when Dropbox `409` indicates a conditional-write conflict (`conflict`).
#[must_use]
pub(crate) fn is_dropbox_conflict(status: StatusCode, body: &str) -> bool {
    status == StatusCode::CONFLICT && body.contains("conflict")
}

#[cfg(test)]
mod tests {
    use goodfetch_sink_http::error::{SinkFailureKind, classify_http_response};
    use http::StatusCode;
    use rstest::rstest;

    use super::classify_dropbox_error;

    #[rstest]
    #[case::rate_limit_429(
        StatusCode::TOO_MANY_REQUESTS,
        r#"{"error_summary":"too_many_write_operations/..."}"#,
        SinkFailureKind::QuotaExhausted
    )]
    #[case::insufficient_space_409(
        StatusCode::CONFLICT,
        r#"{"error_summary":"path/insufficient_space/."}"#,
        SinkFailureKind::QuotaExhausted
    )]
    #[case::expired_token(
        StatusCode::UNAUTHORIZED,
        r#"{"error_summary":"expired_access_token/."}"#,
        SinkFailureKind::Auth
    )]
    #[case::gone_410(StatusCode::GONE, "", SinkFailureKind::Gone)]
    #[case::unrecognized(StatusCode::IM_A_TEAPOT, "mystery", SinkFailureKind::Unrecognized)]
    fn classifies_dropbox_failures(
        #[case] status: StatusCode,
        #[case] body: &str,
        #[case] expected: SinkFailureKind,
    ) {
        assert_eq!(
            classify_http_response(status, body, classify_dropbox_error),
            expected
        );
    }
}
