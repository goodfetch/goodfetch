//! Single ADR 0127 error classification boundary for Microsoft Graph OneDrive/SharePoint API.

use goodfetch_sink_http::error::SinkFailureKind;
use http::StatusCode;
use serde_json::Value;

/// Classifies Microsoft Graph API error responses into [`SinkFailureKind`].
#[must_use]
pub(crate) fn classify_onedrive_error(status: StatusCode, body: &str) -> Option<SinkFailureKind> {
    if status == StatusCode::TOO_MANY_REQUESTS || status.as_u16() == 509 {
        return Some(SinkFailureKind::QuotaExhausted);
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(body)
        && let Some(code) = parsed
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str)
    {
        match code {
            "activityLimitReached" | "throttledRequest" | "quotaLimitReached" | "limitExceeded" => {
                return Some(SinkFailureKind::QuotaExhausted);
            }
            "InvalidAuthenticationToken" | "unauthenticated" | "accessDenied" => {
                return Some(SinkFailureKind::Auth);
            }
            "itemNotFound" => return Some(SinkFailureKind::Gone),
            "invalidRequest" | "nameAlreadyExists" | "malwareDetected" => {
                return Some(SinkFailureKind::RejectedRecords);
            }
            "serviceNotAvailable" | "generalException" | "resourceLocked" => {
                return Some(SinkFailureKind::Transient);
            }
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

    use super::classify_onedrive_error;

    #[rstest]
    #[case::throttled_429(
        StatusCode::TOO_MANY_REQUESTS,
        r#"{"error":{"code":"activityLimitReached","message":"throttled"}}"#,
        SinkFailureKind::QuotaExhausted
    )]
    #[case::bandwidth_509(
        StatusCode::from_u16(509).unwrap(),
        r#"{"error":{"code":"quotaLimitReached"}}"#,
        SinkFailureKind::QuotaExhausted
    )]
    #[case::auth_401(
        StatusCode::UNAUTHORIZED,
        r#"{"error":{"code":"InvalidAuthenticationToken"}}"#,
        SinkFailureKind::Auth
    )]
    #[case::gone_410(StatusCode::GONE, "", SinkFailureKind::Gone)]
    #[case::unrecognized(StatusCode::IM_A_TEAPOT, "mystery", SinkFailureKind::Unrecognized)]
    fn classifies_onedrive_failures(
        #[case] status: StatusCode,
        #[case] body: &str,
        #[case] expected: SinkFailureKind,
    ) {
        assert_eq!(
            classify_http_response(status, body, classify_onedrive_error),
            expected
        );
    }
}
