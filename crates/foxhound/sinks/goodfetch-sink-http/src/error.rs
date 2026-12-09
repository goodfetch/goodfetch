//! Single ADR 0127 failure translation boundary for HTTP/SaaS Sink processes:
//! converts every HTTP status code, provider error body, transport error, and
//! configuration error into a typed [`SinkFailureKind`] and a secret-redacted
//! diagnostic message suitable for ADR 0033 JSON-RPC error responses.

use std::fmt;
use std::time::SystemTime;

use goodfetch_protocol::foxhound::sink::SINK_HANDLER_FAILED;
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject};
use http::StatusCode;
use http::header::{HeaderMap, RETRY_AFTER};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use url::Url;

/// Structured failure kind emitted on JSON-RPC error
/// `data.details.sink_failure_kind` so `goodfetch-sink`'s driver maps it to
/// `FailureKind` without parsing third-party error text (ADR 0127).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SinkFailureKind {
    /// Transient network, timeout, or 5xx failure: retried on schedule.
    Transient,
    /// Rate limit or destination quota exhaustion: reported as `behind`.
    QuotaExhausted,
    /// Destination rejected one or more Records (validation, schema, size).
    RejectedRecords,
    /// Authentication or authorization failure: fails the Sink and emits
    /// `sink_auth_expired`.
    Auth,
    /// Destination resource (folder, spreadsheet, base, database) is gone:
    /// pauses the Sink.
    Gone,
    /// Non-retried permanent configuration or invalid-argument error.
    Permanent,
    /// Unrecognized service failure: counted as `transient` and logged at
    /// `warn` with its redacted text (ADR 0127).
    Unrecognized,
}

impl SinkFailureKind {
    /// Wire tag carried in `data.details.sink_failure_kind`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Transient => "transient",
            Self::QuotaExhausted => "quota_exhausted",
            Self::RejectedRecords => "rejected_records",
            Self::Auth => "auth",
            Self::Gone => "gone",
            Self::Permanent => "permanent",
            Self::Unrecognized => "unrecognized",
        }
    }

    /// Whether the failure is retryable on the JSON-RPC envelope.
    #[must_use]
    pub const fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::Transient | Self::QuotaExhausted | Self::Unrecognized
        )
    }
}

/// Typed failure returned by a first-party HTTP/SaaS Sink backend.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("sink failure ({kind:?}): {message}")]
pub struct HttpSinkError {
    /// Structured kind acted on by `goodfetch-sink`'s driver.
    pub kind: SinkFailureKind,
    /// Optional retry-after duration in milliseconds (from `Retry-After` or
    /// provider backoff rules).
    pub retry_after_ms: Option<u64>,
    /// Secret-redacted diagnostic message.
    message: String,
}

impl HttpSinkError {
    /// Constructs a failure of `kind` with an already-safe diagnostic `message`.
    #[must_use]
    pub fn new(kind: SinkFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            retry_after_ms: None,
            message: message.into(),
        }
    }

    /// Attaches a `Retry-After` wait in milliseconds.
    #[must_use]
    pub const fn with_retry_after_ms(mut self, retry_after_ms: u64) -> Self {
        self.retry_after_ms = Some(retry_after_ms);
        self
    }

    /// Configuration error (missing or invalid destination/target): permanent.
    #[must_use]
    pub fn config(message: impl Into<String>) -> Self {
        Self::new(SinkFailureKind::Permanent, message)
    }

    /// Diagnostic message (always secret-redacted).
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Translates a `reqwest::Error` into a typed [`HttpSinkError`] with
    /// secret redaction (ADR 0127).
    #[must_use]
    pub fn from_reqwest(
        provider: &str,
        error: &reqwest::Error,
        secrets_to_redact: &[&str],
    ) -> Self {
        let kind = if error.is_timeout() || error.is_connect() || error.is_request() {
            SinkFailureKind::Transient
        } else if error.is_builder() {
            SinkFailureKind::Permanent
        } else {
            SinkFailureKind::Unrecognized
        };
        let safe = redact_secrets(&error.to_string(), secrets_to_redact);
        if kind == SinkFailureKind::Unrecognized {
            tracing::warn!(
                provider,
                reason = %safe,
                "unrecognized HTTP client failure; reporting as unrecognized (counted as transient)"
            );
        }
        Self::new(kind, format!("{provider} HTTP error: {safe}"))
    }

    /// Translates an HTTP non-success response through a provider-specific
    /// classifier plus standard HTTP status semantics (ADRs 0026 and 0127).
    ///
    /// When the resulting kind is [`SinkFailureKind::Unrecognized`], logs the
    /// redacted status and body snippet at `warn`.
    #[must_use]
    pub fn from_http_response(
        provider: &str,
        status: StatusCode,
        headers: &HeaderMap,
        body: &str,
        now: SystemTime,
        secrets_to_redact: &[&str],
        provider_classifier: fn(StatusCode, &str) -> Option<SinkFailureKind>,
    ) -> Self {
        let kind = classify_http_response(status, body, provider_classifier);
        let retry_after_ms = parse_retry_after_ms(headers, now);
        let snippet = truncate_utf8(body.trim(), 512);
        let safe_snippet = redact_secrets(snippet, secrets_to_redact);
        let reason = if safe_snippet.is_empty() {
            format!("{provider} returned HTTP {}", status.as_u16())
        } else {
            format!(
                "{provider} returned HTTP {}: {safe_snippet}",
                status.as_u16()
            )
        };
        if kind == SinkFailureKind::Unrecognized {
            tracing::warn!(
                provider,
                status = status.as_u16(),
                reason = %reason,
                "unrecognized service failure; reporting as unrecognized (counted as transient)"
            );
        }
        let mut err = Self::new(kind, reason);
        if let Some(ms) = retry_after_ms {
            err = err.with_retry_after_ms(ms);
        }
        err
    }

    /// Encodes this failure as an ADR 0033 / ADR 0127 JSON-RPC [`ErrorObject`]
    /// carrying `sink_handler_failed` and structured `sink_failure_kind`.
    #[must_use]
    pub fn to_error_object(&self, label: &str) -> ErrorObject {
        let mut details = Map::new();
        details.insert(
            "sink_failure_kind".to_owned(),
            Value::String(self.kind.as_str().to_owned()),
        );
        details.insert("reason".to_owned(), Value::String(self.message.clone()));
        if let Some(retry_after_ms) = self.retry_after_ms {
            details.insert("retry_after_ms".to_owned(), json!(retry_after_ms));
        }
        ErrorObject {
            code: SINK_HANDLER_FAILED.group.json_rpc_class(),
            message: format!("{label} failed ({})", self.kind.as_str()),
            data: ErrorData {
                code: SINK_HANDLER_FAILED.name.to_owned(),
                retryable: self.kind.is_retryable(),
                details,
            },
        }
    }
}

/// Classifies an HTTP status and body using `provider_classifier` first, then
/// standard ADR 0026 HTTP rules. Any unknown status falls through to
/// [`SinkFailureKind::Unrecognized`].
#[must_use]
pub fn classify_http_response(
    status: StatusCode,
    body: &str,
    provider_classifier: fn(StatusCode, &str) -> Option<SinkFailureKind>,
) -> SinkFailureKind {
    if let Some(kind) = provider_classifier(status, body) {
        return kind;
    }
    match status.as_u16() {
        429 => SinkFailureKind::QuotaExhausted,
        401 | 403 => SinkFailureKind::Auth,
        410 => SinkFailureKind::Gone,
        404 => SinkFailureKind::Gone,
        400 | 422 => SinkFailureKind::RejectedRecords,
        408 | 500 | 502 | 503 | 504 => SinkFailureKind::Transient,
        _ => SinkFailureKind::Unrecognized,
    }
}

/// Parses an HTTP `Retry-After` header (either integer seconds or IMF-fixdate)
/// into milliseconds relative to `now`.
#[must_use]
pub fn parse_retry_after_ms(headers: &HeaderMap, now: SystemTime) -> Option<u64> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(seconds) = raw.parse::<u64>() {
        return Some(seconds.saturating_mul(1_000));
    }
    if let Ok(at) = httpdate::parse_http_date(raw) {
        let delta = at.duration_since(now).unwrap_or_default();
        return Some(u64::try_from(delta.as_millis()).unwrap_or(u64::MAX));
    }
    None
}

/// Strips bearer tokens, configured secret values, and embedded URI
/// credentials from diagnostic text so credentials never escape into JSON-RPC
/// errors or stderr logs (ADR 0067).
#[must_use]
pub fn redact_secrets(raw: &str, secrets: &[&str]) -> String {
    let mut out = raw.to_owned();
    let mut expanded: Vec<String> = Vec::new();
    for &secret in secrets {
        let trimmed = secret.trim();
        if trimmed.is_empty() {
            continue;
        }
        expanded.push(trimmed.to_owned());
        if let Ok(url) = Url::parse(trimmed) {
            if !url.username().is_empty() {
                expanded.push(url.username().to_owned());
            }
            if let Some(pass) = url.password()
                && !pass.is_empty()
            {
                expanded.push(pass.to_owned());
            }
            for (k, v) in url.query_pairs() {
                let kl = k.to_ascii_lowercase();
                if matches!(
                    kl.as_str(),
                    "access_token"
                        | "refresh_token"
                        | "token"
                        | "api_key"
                        | "apikey"
                        | "secret"
                        | "client_secret"
                        | "password"
                        | "key"
                ) && !v.is_empty()
                {
                    expanded.push(v.into_owned());
                }
            }
        }
    }
    // Redact longest secrets first so substrings do not corrupt longer matches.
    expanded.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    expanded.dedup();
    for secret in expanded {
        out = out.replace(&secret, "<redacted>");
    }
    scrub_bearer_tokens(&out)
}

fn scrub_bearer_tokens(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let needle = "bearer ";
    let mut result = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(rel) = lower[cursor..].find(needle) {
        let start = cursor + rel;
        let token_start = start + needle.len();
        result.push_str(&text[cursor..token_start]);
        let token_len = text[token_start..]
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | '}' | ']'))
            .unwrap_or(text.len() - token_start);
        if token_len > 0 {
            result.push_str("<redacted>");
        }
        cursor = token_start + token_len;
    }
    result.push_str(&text[cursor..]);
    result
}

/// Truncates `text` to at most `max_bytes` on a UTF-8 character boundary.
#[must_use]
pub fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Startup refusal error written only to stderr via `tracing` (never stdout).
#[derive(Debug)]
pub struct StartupError(pub String);

impl fmt::Display for StartupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StartupError {}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use http::StatusCode;
    use http::header::{HeaderMap, HeaderValue, RETRY_AFTER};
    use rstest::rstest;

    use super::{
        HttpSinkError, SinkFailureKind, classify_http_response, parse_retry_after_ms,
        redact_secrets,
    };

    fn no_override(_: StatusCode, _: &str) -> Option<SinkFailureKind> {
        None
    }

    #[rstest]
    #[case::rate_limit(StatusCode::TOO_MANY_REQUESTS, SinkFailureKind::QuotaExhausted)]
    #[case::unauthorized(StatusCode::UNAUTHORIZED, SinkFailureKind::Auth)]
    #[case::forbidden(StatusCode::FORBIDDEN, SinkFailureKind::Auth)]
    #[case::gone(StatusCode::GONE, SinkFailureKind::Gone)]
    #[case::not_found(StatusCode::NOT_FOUND, SinkFailureKind::Gone)]
    #[case::bad_request(StatusCode::BAD_REQUEST, SinkFailureKind::RejectedRecords)]
    #[case::unprocessable(StatusCode::UNPROCESSABLE_ENTITY, SinkFailureKind::RejectedRecords)]
    #[case::timeout(StatusCode::REQUEST_TIMEOUT, SinkFailureKind::Transient)]
    #[case::internal(StatusCode::INTERNAL_SERVER_ERROR, SinkFailureKind::Transient)]
    #[case::bad_gateway(StatusCode::BAD_GATEWAY, SinkFailureKind::Transient)]
    #[case::unavailable(StatusCode::SERVICE_UNAVAILABLE, SinkFailureKind::Transient)]
    #[case::gateway_timeout(StatusCode::GATEWAY_TIMEOUT, SinkFailureKind::Transient)]
    #[case::teapot_unrecognized(StatusCode::IM_A_TEAPOT, SinkFailureKind::Unrecognized)]
    #[case::legal_unrecognized(
        StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
        SinkFailureKind::Unrecognized
    )]
    fn standard_http_status_classification(
        #[case] status: StatusCode,
        #[case] expected: SinkFailureKind,
    ) {
        assert_eq!(classify_http_response(status, "", no_override), expected);
    }

    #[test]
    fn provider_classifier_overrides_403_quota_exhaustion() {
        fn google_style(status: StatusCode, body: &str) -> Option<SinkFailureKind> {
            if status == StatusCode::FORBIDDEN && body.contains("rateLimitExceeded") {
                return Some(SinkFailureKind::QuotaExhausted);
            }
            None
        }
        let err = HttpSinkError::from_http_response(
            "google_drive",
            StatusCode::FORBIDDEN,
            &HeaderMap::new(),
            r#"{"error":{"errors":[{"reason":"rateLimitExceeded"}]}}"#,
            UNIX_EPOCH,
            &[],
            google_style,
        );
        assert_eq!(err.kind, SinkFailureKind::QuotaExhausted);
        let obj = err.to_error_object("Google Drive sink");
        assert_eq!(
            obj.data
                .details
                .get("sink_failure_kind")
                .and_then(|v| v.as_str()),
            Some("quota_exhausted")
        );
        assert!(obj.data.retryable);
    }

    #[test]
    fn retry_after_parses_delta_seconds_and_http_date() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("45"));
        assert_eq!(parse_retry_after_ms(&headers, UNIX_EPOCH), Some(45_000));

        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let future = now + Duration::from_secs(12);
        let date_str = httpdate::fmt_http_date(future);
        headers.insert(RETRY_AFTER, HeaderValue::from_str(&date_str).unwrap());
        assert_eq!(parse_retry_after_ms(&headers, now), Some(12_000));
    }

    #[test]
    fn redacts_tokens_and_bearer_headers() {
        let raw = "upstream rejected Authorization: Bearer tok-secret-999 for https://api.example.com?access_token=tok-secret-999";
        let redacted = redact_secrets(raw, &["tok-secret-999"]);
        assert!(!redacted.contains("tok-secret-999"), "{redacted}");
        assert!(redacted.contains("<redacted>"), "{redacted}");
    }
}
