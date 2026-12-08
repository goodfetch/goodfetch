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
    message: String,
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
        // NamespaceNotFound, DatabaseDropPending
        26 | 215 => SinkFailureKind::Gone,
        // IllegalOperation, InvalidNamespace
        20 | 73 => SinkFailureKind::Permanent,
        _ => SinkFailureKind::Unrecognized,
    }
}

/// Returns `true` strictly when `error` is a MongoDB duplicate-key violation
/// (server error code `11000`, `DuplicateKey`).
///
/// Kept inside this single ADR 0127 translation module so `mongo.rs` never
/// inspects MongoDB error codes directly and never mistakes other
/// `RejectedRecords` errors (`BadValue`, `DocumentValidationFailure`,
/// `BSONObjectTooLarge`, serialization errors) for an idempotent key race.
#[must_use]
pub(crate) fn is_duplicate_key(error: &MongoError) -> bool {
    const DUPLICATE_KEY: i32 = 11000;
    match error.kind.as_ref() {
        ErrorKind::Command(CommandError { code, .. }) => *code == DUPLICATE_KEY,
        ErrorKind::Write(WriteFailure::WriteError(WriteError { code, .. })) => {
            *code == DUPLICATE_KEY
        }
        ErrorKind::BulkWrite(bw) => {
            bw.write_concern_errors.is_empty()
                && !bw.write_errors.is_empty()
                && bw.write_errors.values().all(|e| e.code == DUPLICATE_KEY)
        }
        _ => false,
    }
}

/// Returns `true` when MongoDB marked `error` as a retryable transaction
/// conflict or transient transaction failure (`TransientTransactionError`).
#[must_use]
pub(crate) fn is_transient_transaction_error(error: &MongoError) -> bool {
    error.contains_label(TRANSIENT_TRANSACTION_ERROR)
        || matches!(
            error.kind.as_ref(),
            ErrorKind::Command(CommandError {
                code: 112 | 251,
                ..
            }) | ErrorKind::Write(WriteFailure::WriteError(WriteError {
                code: 112 | 251,
                ..
            }))
        )
}

/// Returns `true` when MongoDB marked a transaction commit result as unknown
/// (`UnknownTransactionCommitResult`).
#[must_use]
pub(crate) fn is_unknown_transaction_commit_result(error: &MongoError) -> bool {
    error.contains_label(UNKNOWN_TRANSACTION_COMMIT_RESULT)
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

/// Strips any URI or embedded password/username/query credentials from
/// diagnostic text so credentials never escape through JSON-RPC errors or
/// stderr logs (ADR 0067).
///
/// Parses userinfo (`user:pass@`, including multi-host replica-set seed lists
/// and unescaped `#` fragments where `url::Url::parse` fails) and sensitive
/// query parameters (`tlsCertificateKeyFilePassword`, `proxyPassword`,
/// `authMechanismProperties` tokens) directly.
#[must_use]
pub(crate) fn redact_uri_credentials(raw: &str, uri: Option<&str>) -> String {
    let mut sanitized = raw.to_owned();
    if let Some(uri_text) = uri {
        let trimmed = uri_text.trim();
        if !uri_text.is_empty() {
            sanitized = sanitized.replace(uri_text, "<redacted-uri>");
        }
        if !trimmed.is_empty() && trimmed != uri_text {
            sanitized = sanitized.replace(trimmed, "<redacted-uri>");
        }
        let mut secrets = extract_uri_secrets(trimmed);
        if let Ok(parsed) = Url::parse(trimmed) {
            if !parsed.username().is_empty() {
                push_secret_variants(&mut secrets, parsed.username());
            }
            if let Some(password) = parsed.password() {
                push_secret_variants(&mut secrets, password);
            }
            for (k, v) in parsed.query_pairs() {
                collect_query_secret(&mut secrets, &k, &v);
            }
        }
        // Scrub longer secrets first so shorter substrings do not partially
        // corrupt replacement of longer tokens.
        secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        secrets.dedup();
        for secret in secrets {
            if !secret.is_empty() {
                sanitized = sanitized.replace(&secret, "<redacted>");
            }
        }
    }
    scrub_inline_mongo_userinfo(&sanitized)
}

fn push_secret_variants(out: &mut Vec<String>, raw: &str) {
    if raw.is_empty() {
        return;
    }
    out.push(raw.to_owned());
    let decoded = percent_decode(raw);
    if !decoded.is_empty() && decoded != raw {
        out.push(decoded);
    }
}

fn extract_uri_secrets(uri: &str) -> Vec<String> {
    let mut secrets = Vec::new();
    let Some(scheme_pos) = uri.find("://") else {
        return secrets;
    };
    let after_scheme = &uri[scheme_pos + 3..];
    let authority_end = after_scheme.find(['/', '?']).unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    if let Some(at_pos) = authority.rfind('@') {
        let userinfo = &authority[..at_pos];
        if let Some(colon_pos) = userinfo.find(':') {
            let username = &userinfo[..colon_pos];
            let password = &userinfo[colon_pos + 1..];
            push_secret_variants(&mut secrets, username);
            push_secret_variants(&mut secrets, password);
            if let Some((_, suffix)) = password.split_once('#') {
                push_secret_variants(&mut secrets, suffix);
            }
        } else {
            push_secret_variants(&mut secrets, userinfo);
        }
    }

    if let Some(q_offset) = after_scheme[authority_end..].find('?') {
        let query_start = authority_end + q_offset + 1;
        let query = &after_scheme[query_start..];
        for pair in query.split('&') {
            if let Some((key, value)) = pair.split_once('=') {
                collect_query_secret(&mut secrets, key, value);
            }
        }
    }
    secrets
}

fn collect_query_secret(out: &mut Vec<String>, raw_key: &str, raw_value: &str) {
    if raw_value.is_empty() {
        return;
    }
    let key_lower = percent_decode(raw_key).to_ascii_lowercase();
    if key_lower == "authmechanismproperties" {
        for candidate in [raw_value.to_owned(), percent_decode(raw_value)] {
            for prop in candidate.split(',') {
                if let Some((prop_key, prop_val)) = prop.split_once(':') {
                    let prop_lower = prop_key.trim().to_ascii_lowercase();
                    if prop_lower == "aws_session_token"
                        || prop_lower.contains("token")
                        || prop_lower.contains("secret")
                        || prop_lower.contains("password")
                        || prop_lower.contains("credential")
                        || prop_lower.contains("key")
                    {
                        push_secret_variants(out, prop_val.trim());
                    }
                }
            }
        }
        return;
    }
    if is_sensitive_query_key(&key_lower) {
        push_secret_variants(out, raw_value);
    }
}

fn is_sensitive_query_key(lower: &str) -> bool {
    matches!(
        lower,
        "token"
            | "secret"
            | "key"
            | "api_key"
            | "apikey"
            | "password"
            | "passwd"
            | "pass"
            | "pwd"
            | "access_token"
            | "auth"
            | "sig"
            | "signature"
            | "sas"
            | "secret_access_key"
            | "aws_secret_access_key"
            | "aws_session_token"
            | "client_secret"
            | "credentials"
            | "service_account_key"
            | "tlscertificatekeyfilepassword"
            | "proxypassword"
    )
}

/// Scrubs userinfo from any reformatted `mongodb://` or `mongodb+srv://` URI
/// echoed in driver error text.
fn scrub_inline_mongo_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = find_mongo_scheme(rest) {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        let scheme_end = after
            .find("://")
            .expect("invariant: find_mongo_scheme matched ://")
            + 3;
        out.push_str(&after[..scheme_end]);
        let tail = &after[scheme_end..];
        let token_end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>'))
            .unwrap_or(tail.len());
        let token = &tail[..token_end];
        let authority_end = token.find(['/', '?']).unwrap_or(token.len());
        let authority = &token[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            out.push_str("<redacted>@");
            out.push_str(&token[at_pos + 1..]);
        } else {
            out.push_str(token);
        }
        rest = &tail[token_end..];
    }
    out.push_str(rest);
    out
}

fn find_mongo_scheme(haystack: &str) -> Option<usize> {
    let lower = haystack.to_ascii_lowercase();
    let a = lower.find("mongodb://");
    let b = lower.find("mongodb+srv://");
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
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
    #[case::namespace_not_found(26, SinkFailureKind::Gone)]
    #[case::database_drop_pending(215, SinkFailureKind::Gone)]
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
        assert!(!redacted.contains("goodfetch"), "{redacted}");
        assert!(redacted.contains("<redacted-uri>"), "{redacted}");
    }

    #[test]
    fn redacts_multi_host_uri_credentials_query_secrets_and_hash_suffix() {
        let uri = "  mongodb://svc_user:p%40ss#hashpart@169.254.169.254:27017,replica2.internal:27017/goodfetch?replicaSet=rs0&tlsCertificateKeyFilePassword=tls%2Fsecret99&proxyPassword=proxy_pw_77&authMechanismProperties=SERVICE_NAME:mongo,AWS_SESSION_TOKEN:aws%2Btok_88  ";
        let raw = concat!(
            "connect failed for mongodb://svc_user:p%40ss#hashpart@169.254.169.254:27017,replica2.internal:27017/goodfetch?replicaSet=rs0&tlsCertificateKeyFilePassword=tls%2Fsecret99&proxyPassword=proxy_pw_77&authMechanismProperties=SERVICE_NAME:mongo,AWS_SESSION_TOKEN:aws%2Btok_88: ",
            "user=svc_user raw_pw=p%40ss#hashpart dec_pw=p@ss#hashpart ",
            "tls=tls/secret99 tls_raw=tls%2Fsecret99 proxy=proxy_pw_77 ",
            "aws_raw=aws%2Btok_88 aws_dec=aws+tok_88"
        );
        let redacted = redact_uri_credentials(raw, Some(uri));
        for leaked in [
            "svc_user",
            "p%40ss#hashpart",
            "p@ss#hashpart",
            "hashpart",
            "tls/secret99",
            "tls%2Fsecret99",
            "proxy_pw_77",
            "aws%2Btok_88",
            "aws+tok_88",
        ] {
            assert!(
                !redacted.contains(leaked),
                "secret `{leaked}` leaked in: {redacted}"
            );
        }
        assert!(redacted.contains("<redacted-uri>"), "{redacted}");
    }

    #[test]
    fn redacts_query_secrets_after_hash_in_query() {
        let uri = "mongodb://host1.example:27017/goodfetch?appName=a#b&authMechanismProperties=AWS_SESSION_TOKEN:aws_hash_tok_99&proxyPassword=proxy_after_hash_44";
        let raw = "auth failed: token=aws_hash_tok_99 proxy=proxy_after_hash_44";
        let redacted = redact_uri_credentials(raw, Some(uri));
        for leaked in ["aws_hash_tok_99", "proxy_after_hash_44"] {
            assert!(
                !redacted.contains(leaked),
                "secret `{leaked}` leaked in: {redacted}"
            );
        }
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
