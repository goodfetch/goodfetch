//! Newline-delimited JSON-RPC wire encoding, control notification builders,
//! and queued wire-timeout rewriting (ADRs 0038 and 0080).

use goodfetch_protocol::connection::{CANCEL, CancelParams};
use goodfetch_protocol::events::{CREDIT, CreditParams};
use goodfetch_protocol::jsonrpc::{Notification, RequestId, Version};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::error::WireError;

/// The `params` field name carrying an operation's own wire timeout (ADR 0080).
pub const WIRE_TIMEOUT: &str = "timeout";

/// Borrowed JSON-RPC request shape for single-pass off-lock encoding without
/// cloning `method` or `params`.
#[derive(Serialize)]
pub struct BorrowedRequest<'a> {
    /// JSON-RPC protocol version (`"2.0"`).
    pub jsonrpc: Version,
    /// Numeric or string request identifier.
    pub id: RequestId,
    /// Canonical catalog method name.
    pub method: &'a str,
    /// Borrowed request parameters.
    pub params: &'a Value,
}

impl<'a> BorrowedRequest<'a> {
    /// Constructs a borrowed numeric-ID JSON-RPC request.
    #[must_use]
    pub const fn new(id: i64, method: &'a str, params: &'a Value) -> Self {
        Self {
            jsonrpc: Version,
            id: RequestId::Number(id),
            method,
            params,
        }
    }
}

/// Encodes `message` straight into a single newline-terminated JSON byte line
/// without an intermediate [`Value`] copy.
///
/// # Errors
///
/// Returns [`WireError::Serialize`] if `serde_json` cannot serialize `message`.
pub fn encode_line(message: &impl Serialize) -> Result<Vec<u8>, WireError> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    Ok(line)
}

/// Encodes a JSON-RPC request directly from borrowed `method` and `params`
/// into a single newline-terminated byte line.
///
/// # Errors
///
/// Returns [`WireError::Serialize`] if `serde_json` cannot serialize the frame.
pub fn encode_request_line(id: i64, method: &str, params: &Value) -> Result<Vec<u8>, WireError> {
    encode_line(&BorrowedRequest::new(id, method, params))
}

/// Builds the canonical `$/cancel` JSON-RPC notification for request `id`.
#[must_use]
pub fn cancel_notification(id: i64) -> Notification {
    Notification {
        jsonrpc: Version,
        method: CANCEL.to_owned(),
        params: Some(
            serde_json::to_value(CancelParams {
                id: RequestId::Number(id),
            })
            .expect("invariant: CancelParams serializes to JSON"),
        ),
    }
}

/// Builds the canonical `$/credit` JSON-RPC notification granting `credits`
/// items to streaming request `id`.
#[must_use]
pub fn credit_notification(id: i64, credits: u32) -> Notification {
    Notification {
        jsonrpc: Version,
        method: CREDIT.to_owned(),
        params: Some(
            serde_json::to_value(CreditParams {
                id: RequestId::Number(id),
                credits,
            })
            .expect("invariant: CreditParams serializes to JSON"),
        ),
    }
}

/// Encodes a canonical `$/cancel` notification straight into a newline-terminated
/// byte line.
///
/// # Errors
///
/// Returns [`WireError::Serialize`] if serialization fails.
pub fn encode_cancel_line(id: i64) -> Result<Vec<u8>, WireError> {
    encode_line(&cancel_notification(id))
}

/// Encodes a canonical `$/credit` notification straight into a newline-terminated
/// byte line.
///
/// # Errors
///
/// Returns [`WireError::Serialize`] if serialization fails.
pub fn encode_credit_line(id: i64, credits: u32) -> Result<Vec<u8>, WireError> {
    encode_line(&credit_notification(id, credits))
}

/// Rewrites `params["timeout"]` in an already-encoded JSON-RPC request line to
/// `left_ms`, preserving every other field and the trailing newline.
///
/// Only called on a queued call whose explicit wire timeout actually decreased
/// while waiting behind `max_calls_in_flight`.
#[must_use]
pub fn rewrite_wire_timeout(encoded_line: &[u8], left_ms: u64) -> Option<Vec<u8>> {
    let mut message: Value = serde_json::from_slice(encoded_line).ok()?;
    let params = message.get_mut("params")?.as_object_mut()?;
    patch_map_timeout(params, left_ms);
    encode_line(&message).ok()
}

/// Cold-path helper patching `params["timeout"]` in a JSON object map to
/// `timeout_ms` (ADR 0038, 2026-12-28).
///
/// Invoked only when following a `run_moved` redirect after first-dispatch
/// queue reduction lowered an explicit wire timeout, keeping nominal calls
/// free of extra clones, allocations, or re-encodes.
pub fn patch_map_timeout(params: &mut Map<String, Value>, timeout_ms: u64) {
    params.insert(WIRE_TIMEOUT.to_owned(), Value::from(timeout_ms));
}

/// Cold-path helper patching `params["timeout"]` in a JSON [`Value`] object to
/// `timeout_ms` (ADR 0038, 2026-12-28). No-op if `params` is not a JSON object.
pub fn patch_params_timeout(params: &mut Value, timeout_ms: u64) {
    if let Some(map) = params.as_object_mut() {
        patch_map_timeout(map, timeout_ms);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde::{Serialize, Serializer};
    use serde_json::{Value, json};

    use super::{
        BorrowedRequest, cancel_notification, credit_notification, encode_cancel_line,
        encode_credit_line, encode_line, encode_request_line, rewrite_wire_timeout,
    };
    use crate::sync::{AtomicUsize, Ordering};

    struct CountingPayload {
        serializations: Arc<AtomicUsize>,
        method: &'static str,
    }

    impl Serialize for CountingPayload {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            self.serializations.fetch_add(1, Ordering::AcqRel);
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": self.method,
                "params": { "url": "https://example.com", "timeout": 5000 }
            })
            .serialize(serializer)
        }
    }

    #[test]
    fn nominal_request_encoding_performs_exactly_one_encode_and_zero_reparses() {
        let count = Arc::new(AtomicUsize::new(0));
        let payload = CountingPayload {
            serializations: Arc::clone(&count),
            method: "page.goto",
        };
        let encoded = encode_line(&payload).unwrap();
        assert_eq!(
            count.load(Ordering::Acquire),
            1,
            "nominal path must serialize exactly once"
        );
        assert_eq!(encoded.last(), Some(&b'\n'));

        let params = json!({ "page": "p1", "timeout": 1000 });
        let borrowed = encode_request_line(3, "page.goto", &params).unwrap();
        let via_struct = encode_line(&BorrowedRequest::new(3, "page.goto", &params)).unwrap();
        assert_eq!(borrowed, via_struct);
        assert_eq!(borrowed.last(), Some(&b'\n'));
    }

    #[test]
    fn cancel_and_credit_notifications_encode_canonical_frames() {
        let cancel_bytes = encode_cancel_line(42).unwrap();
        assert_eq!(cancel_bytes.last(), Some(&b'\n'));
        let cancel_json: Value = serde_json::from_slice(&cancel_bytes).unwrap();
        assert_eq!(cancel_json["jsonrpc"], "2.0");
        assert_eq!(cancel_json["method"], "$/cancel");
        assert_eq!(cancel_json["params"]["id"], 42);
        assert_eq!(cancel_notification(42).method, "$/cancel");

        let credit_bytes = encode_credit_line(9, 16).unwrap();
        assert_eq!(credit_bytes.last(), Some(&b'\n'));
        let credit_json: Value = serde_json::from_slice(&credit_bytes).unwrap();
        assert_eq!(credit_json["jsonrpc"], "2.0");
        assert_eq!(credit_json["method"], "$/credit");
        assert_eq!(credit_json["params"]["id"], 9);
        assert_eq!(credit_json["params"]["credits"], 16);
        assert_eq!(credit_notification(9, 16).method, "$/credit");
    }

    #[test]
    fn rewrite_wire_timeout_updates_only_timeout_and_preserves_newline() {
        let params = json!({ "page": "p1", "timeout": 1000, "_meta": { "traceparent": "00-abc" } });
        let original = encode_request_line(5, "page.goto", &params).unwrap();
        let rewritten = rewrite_wire_timeout(&original, 250).unwrap();
        assert_eq!(rewritten.last(), Some(&b'\n'));
        let parsed: Value = serde_json::from_slice(&rewritten).unwrap();
        assert_eq!(parsed["id"], 5);
        assert_eq!(parsed["method"], "page.goto");
        assert_eq!(parsed["params"]["page"], "p1");
        assert_eq!(parsed["params"]["timeout"], 250);
        assert_eq!(parsed["params"]["_meta"]["traceparent"], "00-abc");
    }

    #[test]
    fn patch_params_and_map_timeout_overwrite_only_timeout_field() {
        let mut value = json!({ "page": "p1", "timeout": 1000 });
        super::patch_params_timeout(&mut value, 321);
        assert_eq!(value, json!({ "page": "p1", "timeout": 321 }));

        let mut non_object = json!("not-an-object");
        super::patch_params_timeout(&mut non_object, 100);
        assert_eq!(non_object, json!("not-an-object"));
    }
}
