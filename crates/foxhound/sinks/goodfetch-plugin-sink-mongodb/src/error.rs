//! Single ADR 0127 translation module for the MongoDB Sink process: converts
//! every MongoDB driver error, configuration error, or protocol error into a
//! typed [`SinkFailureKind`] and a secret-redacted diagnostic message suitable
//! for JSON-RPC error responses.
//!
//! No other module in this crate inspects MongoDB error codes or error text.

use std::fmt;

use goodfetch_protocol::foxhound::sink::SINK_HANDLER_FAILED;
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject};
use mongodb::error::{
    CommandError, Error as MongoError, ErrorKind, TRANSIENT_TRANSACTION_ERROR,
    UNKNOWN_TRANSACTION_COMMIT_RESULT, WriteError, WriteFailure,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use url::Url;

/// Structured failure kind emitted on JSON-RPC error `data.details.sink_failure_kind`
/// so `goodfetch-sink`'s driver maps it to `FailureKind` without parsing
/// third-party error text (ADR 0127).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SinkFailureKind {
    /// Transient network, server-selection, election, or timeout failure: retried.
    Transient,
    /// Rate limit or request-unit quota exhaustion: reported as `behind`.
    QuotaExhausted,
    /// Destination rejected one or more Records (validation, BSON size, key).
    RejectedRecords,
    /// Authentication or authorization failure: fails the Sink and emits `sink_auth_expired`.
    Auth,
    /// Destination namespace/resource is permanently gone: pauses the Sink.
    Gone,
    /// Non-retried permanent configuration or invalid-argument error.
    Permanent,
    /// Unrecognized MongoDB failure: counted as `transient` and logged at `warn` (ADR 0127).
    Unrecognized,
}

impl SinkFailureKind {
    /// Wire tag carried in `data.details.sink_failure_kind`.
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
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
    pub(crate) const fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::Transient | Self::QuotaExhausted | Self::Unrecognized
        )
    }
}

/// Typed failure of the MongoDB Sink process.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("mongodb sink failure ({kind:?}): {message}")]
pub(crate) struct MongoSinkError {
    /// Structured kind acted on by `goodfetch-sink`'s driver.
    pub(crate) kind: SinkFailureKind,
    /// Optional retry-after duration in milliseconds.
    pub(crate) retry_after_ms: Option<u64>,
    /// Secret-redacted diagnostic message.
    pub(crate) message: String,
}

impl MongoSinkError {
    /// Constructs a failure of `kind` with a safe diagnostic `message`.
    #[must_use]
    pub(crate) fn new(kind: SinkFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            retry_after_ms: None,
            message: message.into(),
        }
    }

    /// Configuration error (missing or invalid URI/target): permanent.
    #[must_use]
    pub(crate) fn config(message: impl Into<String>) -> Self {
        Self::new(SinkFailureKind::Permanent, message)
    }

    /// Translates a `mongodb::error::Error` at this single boundary module
    /// (ADR 0127), logging unrecognized failures at `warn` and stripping any
    /// credential embedded in a URI before storing diagnostic text.
    #[must_use]
    pub(crate) fn from_mongo(error: &MongoError, uri_for_redaction: Option<&str>) -> Self {
        let kind = classify_mongo_error(error);
        let safe_text = redact_uri_credentials(&error.to_string(), uri_for_redaction);
        if kind == SinkFailureKind::Unrecognized {
            tracing::warn!(
                reason = %safe_text,
                "unrecognized MongoDB error; reporting as unrecognized (treated as transient)"
            );
        }
        Self::new(kind, safe_text)
    }

    /// Encodes this failure as an ADR 0033 / ADR 0127 JSON-RPC [`ErrorObject`]
    /// carrying the catalog `sink_handler_failed` code and structured
    /// `sink_failure_kind` details.
    #[must_use]
    pub(crate) fn to_error_object(&self) -> ErrorObject {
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
            message: format!("MongoDB sink failed ({})", self.kind.as_str()),
            data: ErrorData {
                code: SINK_HANDLER_FAILED.name.to_owned(),
                retryable: self.kind.is_retryable(),
                details,
            },
        }
    }
}

/// Classifies a MongoDB server error code into [`SinkFailureKind`].
#[must_use]
pub(crate) const fn classify_server_code(code: i32) -> SinkFailureKind {
    match code {
        // Unauthorized, AuthenticationFailed, RoleNotFound, MechanismUnavailable
        13 | 18 | 31 | 334 => SinkFailureKind::Auth,
        // TooManyRequests (Atlas / Cosmos DB RU throttling)
        16500 => SinkFailureKind::QuotaExhausted,
        // BadValue, FailedToParse, TypeMismatch, DollarPrefixedFieldName,
        // EmptyFieldName, BSONObjectTooLarge, DuplicateKey, DocumentValidationFailure,
        // KeyTooLong
        2 | 9 | 14 | 52 | 55 | 10334 | 11000 | 121 | 17280 => SinkFailureKind::RejectedRecords,
        // HostUnreachable, HostNotFound, LockTimeout, MaxTimeMSExpired,
        // NetworkTimeout, ShutdownInProgress, WriteConflict, PrimarySteppedDown,
        // NoSuchTransaction, SocketException, NotWritablePrimary,
        // InterruptedAtShutdown, InterruptedDueToReplStateChange,
        // NotPrimaryNoSecondaryOk, NotPrimaryOrSecondary
        6 | 7 | 24 | 50 | 89 | 91 | 112 | 189 | 251 | 9001 | 10107 | 11600 | 11602 | 13435
        | 13436 => SinkFailureKind::Transient,
        // IllegalOperation, InvalidNamespace
        20 | 73 => SinkFailureKind::Permanent,
        _ => SinkFailureKind::Unrecognized,
    }
}

/// Classifies a [`MongoError`] into [`SinkFailureKind`].
fn classify_mongo_error(error: &MongoError) -> SinkFailureKind {
    if error.contains_label(TRANSIENT_TRANSACTION_ERROR)
        || error.contains_label(UNKNOWN_TRANSACTION_COMMIT_RESULT)
    {
        return SinkFailureKind::Transient;
    }

    match error.kind.as_ref() {
        ErrorKind::Authentication { .. } => SinkFailureKind::Auth,
        ErrorKind::Command(CommandError { code, .. }) => classify_server_code(*code),
        ErrorKind::Write(WriteFailure::WriteError(WriteError { code, .. })) => {
            classify_server_code(*code)
        }
        ErrorKind::Write(WriteFailure::WriteConcernError(wce)) => classify_server_code(wce.code),
        ErrorKind::BulkWrite(bw) => {
            if let Some(wce) = bw.write_concern_errors.first() {
                return classify_server_code(wce.code);
            }
            if let Some(first) = bw.write_errors.values().next() {
                return classify_server_code(first.code);
            }
            SinkFailureKind::Unrecognized
        }
        ErrorKind::Io(_)
        | ErrorKind::ServerSelection { .. }
        | ErrorKind::DnsResolve { .. }
        | ErrorKind::ConnectionPoolCleared { .. } => SinkFailureKind::Transient,
        ErrorKind::InvalidArgument { .. } => SinkFailureKind::Permanent,
        ErrorKind::BsonSerialization(_) | ErrorKind::BsonDeserialization(_) => {
            SinkFailureKind::RejectedRecords
        }
        _ => SinkFailureKind::Unrecognized,
    }
}

/// Strips any URI or embedded password/username from diagnostic text so
/// credentials never escape through JSON-RPC errors or stderr logs (ADR 0067).
#[must_use]
pub(crate) fn redact_uri_credentials(raw: &str, uri: Option<&str>) -> String {
    let mut sanitized = raw.to_owned();
    if let Some(uri_text) = uri {
        if !uri_text.is_empty() {
            sanitized = sanitized.replace(uri_text, "<redacted-uri>");
        }
        if let Ok(parsed) = Url::parse(uri_text)
            && let Some(password) = parsed.password()
            && !password.is_empty()
        {
            sanitized = sanitized.replace(password, "<redacted>");
            let decoded = percent_decode(password);
            if decoded != password && !decoded.is_empty() {
                sanitized = sanitized.replace(&decoded, "<redacted>");
            }
        }
    }
    sanitized
}

/// Decodes `%XX` sequences in a URL password so decoded copies echoed by the
/// MongoDB driver are also redacted.
// ADRs 0026 & 0033: first-party Sink processes are standalone executables
// without a library dependency on `goodfetch-sink`.
// jscpd:ignore-start
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
// jscpd:ignore-end

/// Formats a safe error message for startup failures written to stderr.
pub(crate) struct StartupError(pub(crate) String);

impl fmt::Display for StartupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl fmt::Debug for StartupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::{MongoSinkError, SinkFailureKind, classify_server_code, redact_uri_credentials};

    #[rstest]
    #[case::unauthorized(13, SinkFailureKind::Auth)]
    #[case::auth_failed(18, SinkFailureKind::Auth)]
    #[case::too_many_requests(16500, SinkFailureKind::QuotaExhausted)]
    #[case::duplicate_key(11000, SinkFailureKind::RejectedRecords)]
    #[case::doc_validation(121, SinkFailureKind::RejectedRecords)]
    #[case::bson_too_large(10334, SinkFailureKind::RejectedRecords)]
    #[case::max_time_ms(50, SinkFailureKind::Transient)]
    #[case::not_writable_primary(10107, SinkFailureKind::Transient)]
    #[case::write_conflict(112, SinkFailureKind::Transient)]
    #[case::invalid_namespace(73, SinkFailureKind::Permanent)]
    #[case::unknown_code(999_999, SinkFailureKind::Unrecognized)]
    fn classifies_mongodb_server_codes(#[case] code: i32, #[case] expected: SinkFailureKind) {
        assert_eq!(classify_server_code(code), expected);
    }

    #[test]
    fn redacts_full_uri_and_percent_encoded_password() {
        let uri = "mongodb://goodfetch:s3cr%40t%2Fpass@127.0.0.1:27017/goodfetch";
        let raw = "auth failed for mongodb://goodfetch:s3cr%40t%2Fpass@127.0.0.1:27017/goodfetch with s3cr@t/pass and s3cr%40t%2Fpass";
        let redacted = redact_uri_credentials(raw, Some(uri));
        assert!(!redacted.contains("s3cr@t/pass"), "{redacted}");
        assert!(!redacted.contains("s3cr%40t%2Fpass"), "{redacted}");
        assert!(redacted.contains("<redacted-uri>"), "{redacted}");
    }

    #[test]
    fn encodes_structured_failure_kind_on_error_object() {
        let err = MongoSinkError::new(SinkFailureKind::Auth, "authentication failed");
        let obj = err.to_error_object();
        assert_eq!(obj.data.code, "sink_handler_failed");
        assert!(!obj.data.retryable);
        assert_eq!(
            obj.data
                .details
                .get("sink_failure_kind")
                .and_then(|v| v.as_str()),
            Some("auth")
        );

        let unrecognized = MongoSinkError::new(SinkFailureKind::Unrecognized, "novel code");
        assert!(unrecognized.to_error_object().data.retryable);
    }
}
