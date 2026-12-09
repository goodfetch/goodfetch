//! Bounded Base64 and JSON codecs for Linux Foundation x402 v2 HTTP headers
//! (ADRs 0045 and 0067).

use data_encoding::{BASE64, BASE64_NOPAD};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::types::{
    PaymentPayload, PaymentRequired, PaymentRequirements, SettleResponse, X402_VERSION,
};

/// Default maximum raw Base64 header byte length (64 KiB).
pub const DEFAULT_MAX_ENCODED_BYTES: usize = 64 * 1024;

/// Default maximum decoded JSON byte length (48 KiB).
pub const DEFAULT_MAX_DECODED_BYTES: usize = 48 * 1024;

/// Default maximum JSON nesting depth (`32`).
pub const DEFAULT_MAX_JSON_DEPTH: usize = 32;

/// Explicit safety bounds enforced by every x402 v2 decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeLimits {
    /// Maximum raw Base64 header byte length accepted before decoding.
    pub max_encoded_bytes: usize,
    /// Maximum decoded JSON byte length accepted before parsing.
    pub max_decoded_bytes: usize,
    /// Maximum JSON container nesting depth (`{` / `[`) accepted before
    /// invoking `serde_json`.
    pub max_json_depth: usize,
}

impl Default for DecodeLimits {
    fn default() -> Self {
        Self {
            max_encoded_bytes: DEFAULT_MAX_ENCODED_BYTES,
            max_decoded_bytes: DEFAULT_MAX_DECODED_BYTES,
            max_json_depth: DEFAULT_MAX_JSON_DEPTH,
        }
    }
}

/// Why an x402 v2 header or JSON payload failed to encode or decode.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum WireError {
    /// The raw Base64 header exceeded [`DecodeLimits::max_encoded_bytes`].
    #[error("x402 header length {actual} exceeds limit of {limit} bytes")]
    EncodedTooLarge {
        /// Actual byte length of the raw header value.
        actual: usize,
        /// Configured byte limit.
        limit: usize,
    },
    /// The decoded JSON payload exceeded [`DecodeLimits::max_decoded_bytes`].
    #[error("x402 decoded JSON length {actual} exceeds limit of {limit} bytes")]
    DecodedTooLarge {
        /// Actual (or upper-bound) decoded JSON byte length.
        actual: usize,
        /// Configured byte limit.
        limit: usize,
    },
    /// The JSON payload nested deeper than [`DecodeLimits::max_json_depth`].
    #[error("x402 JSON nesting depth exceeds limit of {limit}")]
    JsonDepthExceeded {
        /// Configured maximum container nesting depth.
        limit: usize,
    },
    /// The header value was not valid Base64.
    #[error("x402 header is not valid Base64: {0}")]
    InvalidBase64(#[from] data_encoding::DecodeError),
    /// The JSON payload could not be parsed or serialized.
    #[error("x402 JSON error: {0}")]
    InvalidJson(#[from] serde_json::Error),
    /// The payload declared an `x402Version` other than [`X402_VERSION`].
    #[error("unsupported x402Version {actual}; expected {expected}")]
    UnsupportedVersion {
        /// Version declared by the payload.
        actual: u8,
        /// Expected protocol version (`2`).
        expected: u8,
    },
    /// A required wire field failed structural validation.
    #[error("invalid x402 field `{field}`: {reason}")]
    InvalidField {
        /// Canonical JSON field name.
        field: &'static str,
        /// Human-readable validation failure reason.
        reason: &'static str,
    },
}

/// Encodes a [`PaymentRequired`] payload into its Base64 `PAYMENT-REQUIRED`
/// header value after validating its v2 invariants.
///
/// # Errors
///
/// Returns [`WireError`] when validation or JSON serialization fails.
pub fn encode_payment_required(value: &PaymentRequired) -> Result<String, WireError> {
    validate_payment_required(value)?;
    encode_base64_json(value)
}

/// Decodes a `PAYMENT-REQUIRED` header value using [`DecodeLimits::default`].
///
/// # Errors
///
/// Returns [`WireError`] when bounds, Base64, JSON, version, or field
/// validation fails.
pub fn decode_payment_required(header: &str) -> Result<PaymentRequired, WireError> {
    decode_payment_required_with(header, DecodeLimits::default())
}

/// Decodes a `PAYMENT-REQUIRED` header value under explicit `limits`.
///
/// # Errors
///
/// Returns [`WireError`] when bounds, Base64, JSON, version, or field
/// validation fails.
pub fn decode_payment_required_with(
    header: &str,
    limits: DecodeLimits,
) -> Result<PaymentRequired, WireError> {
    let decoded = decode_base64_bounded(header, limits)?;
    decode_payment_required_json(&decoded, limits)
}

/// Decodes raw `PAYMENT-REQUIRED` JSON `bytes` under explicit `limits`.
///
/// # Errors
///
/// Returns [`WireError`] when bounds, JSON, version, or field validation fails.
pub fn decode_payment_required_json(
    bytes: &[u8],
    limits: DecodeLimits,
) -> Result<PaymentRequired, WireError> {
    let value: PaymentRequired = decode_json_bounded(bytes, limits)?;
    validate_payment_required(&value)?;
    Ok(value)
}

/// Encodes a [`PaymentPayload`] into its Base64 `PAYMENT-SIGNATURE` header
/// value after validating its v2 invariants.
///
/// # Errors
///
/// Returns [`WireError`] when validation or JSON serialization fails.
pub fn encode_payment_signature(value: &PaymentPayload) -> Result<String, WireError> {
    validate_payment_payload(value)?;
    encode_base64_json(value)
}

/// Decodes a `PAYMENT-SIGNATURE` header value using [`DecodeLimits::default`].
///
/// # Errors
///
/// Returns [`WireError`] when bounds, Base64, JSON, version, or field
/// validation fails.
pub fn decode_payment_signature(header: &str) -> Result<PaymentPayload, WireError> {
    decode_payment_signature_with(header, DecodeLimits::default())
}

/// Decodes a `PAYMENT-SIGNATURE` header value under explicit `limits`.
///
/// # Errors
///
/// Returns [`WireError`] when bounds, Base64, JSON, version, or field
/// validation fails.
pub fn decode_payment_signature_with(
    header: &str,
    limits: DecodeLimits,
) -> Result<PaymentPayload, WireError> {
    let decoded = decode_base64_bounded(header, limits)?;
    decode_payment_signature_json(&decoded, limits)
}

/// Decodes raw `PAYMENT-SIGNATURE` JSON `bytes` under explicit `limits`.
///
/// # Errors
///
/// Returns [`WireError`] when bounds, JSON, version, or field validation fails.
pub fn decode_payment_signature_json(
    bytes: &[u8],
    limits: DecodeLimits,
) -> Result<PaymentPayload, WireError> {
    let value: PaymentPayload = decode_json_bounded(bytes, limits)?;
    validate_payment_payload(&value)?;
    Ok(value)
}

/// Encodes a [`SettleResponse`] into its Base64 `PAYMENT-RESPONSE` header
/// value after validating its invariants.
///
/// # Errors
///
/// Returns [`WireError`] when validation or JSON serialization fails.
pub fn encode_payment_response(value: &SettleResponse) -> Result<String, WireError> {
    validate_settle_response(value)?;
    encode_base64_json(value)
}

/// Decodes a `PAYMENT-RESPONSE` header value using [`DecodeLimits::default`].
///
/// # Errors
///
/// Returns [`WireError`] when bounds, Base64, JSON, or field validation fails.
pub fn decode_payment_response(header: &str) -> Result<SettleResponse, WireError> {
    decode_payment_response_with(header, DecodeLimits::default())
}

/// Decodes a `PAYMENT-RESPONSE` header value under explicit `limits`.
///
/// # Errors
///
/// Returns [`WireError`] when bounds, Base64, JSON, or field validation fails.
pub fn decode_payment_response_with(
    header: &str,
    limits: DecodeLimits,
) -> Result<SettleResponse, WireError> {
    let decoded = decode_base64_bounded(header, limits)?;
    decode_payment_response_json(&decoded, limits)
}

/// Decodes raw `PAYMENT-RESPONSE` JSON `bytes` under explicit `limits`.
///
/// # Errors
///
/// Returns [`WireError`] when bounds, JSON, or field validation fails.
pub fn decode_payment_response_json(
    bytes: &[u8],
    limits: DecodeLimits,
) -> Result<SettleResponse, WireError> {
    let value: SettleResponse = decode_json_bounded(bytes, limits)?;
    validate_settle_response(&value)?;
    Ok(value)
}

/// Fuzz entrypoint for `PAYMENT-REQUIRED` header and JSON decoding (ADR 0067).
pub fn fuzz_payment_required(data: &[u8]) {
    let limits = DecodeLimits::default();
    if let Ok(decoded) = decode_payment_required_json(data, limits) {
        let _ = encode_payment_required(&decoded);
    }
    if let Ok(header) = std::str::from_utf8(data)
        && let Ok(decoded) = decode_payment_required_with(header, limits)
    {
        let _ = encode_payment_required(&decoded);
    }
}

/// Fuzz entrypoint for `PAYMENT-SIGNATURE` header and JSON decoding (ADR 0067).
pub fn fuzz_payment_signature(data: &[u8]) {
    let limits = DecodeLimits::default();
    if let Ok(decoded) = decode_payment_signature_json(data, limits) {
        let _ = encode_payment_signature(&decoded);
    }
    if let Ok(header) = std::str::from_utf8(data)
        && let Ok(decoded) = decode_payment_signature_with(header, limits)
    {
        let _ = encode_payment_signature(&decoded);
    }
}

/// Fuzz entrypoint for `PAYMENT-RESPONSE` header and JSON decoding (ADR 0067).
pub fn fuzz_payment_response(data: &[u8]) {
    let limits = DecodeLimits::default();
    if let Ok(decoded) = decode_payment_response_json(data, limits) {
        let _ = encode_payment_response(&decoded);
    }
    if let Ok(header) = std::str::from_utf8(data)
        && let Ok(decoded) = decode_payment_response_with(header, limits)
    {
        let _ = encode_payment_response(&decoded);
    }
}

fn encode_base64_json<T: Serialize>(value: &T) -> Result<String, WireError> {
    let json = serde_json::to_vec(value)?;
    Ok(BASE64.encode(&json))
}

fn decode_base64_bounded(header: &str, limits: DecodeLimits) -> Result<Vec<u8>, WireError> {
    if header.len() > limits.max_encoded_bytes {
        return Err(WireError::EncodedTooLarge {
            actual: header.len(),
            limit: limits.max_encoded_bytes,
        });
    }
    let trimmed = header.trim();
    let encoding = if trimmed.contains('=') || trimmed.len().is_multiple_of(4) {
        BASE64
    } else {
        BASE64_NOPAD
    };
    let estimated = encoding.decode_len(trimmed.len())?;
    if estimated > limits.max_decoded_bytes {
        // Exact decoded length can be at most 2 bytes shorter when padded with `==`.
        let pad = trimmed.bytes().rev().take(2).filter(|&b| b == b'=').count();
        let exact = estimated.saturating_sub(pad);
        if exact > limits.max_decoded_bytes {
            return Err(WireError::DecodedTooLarge {
                actual: exact,
                limit: limits.max_decoded_bytes,
            });
        }
    }
    let decoded = encoding.decode(trimmed.as_bytes())?;
    if decoded.len() > limits.max_decoded_bytes {
        return Err(WireError::DecodedTooLarge {
            actual: decoded.len(),
            limit: limits.max_decoded_bytes,
        });
    }
    Ok(decoded)
}

fn decode_json_bounded<T: DeserializeOwned>(
    bytes: &[u8],
    limits: DecodeLimits,
) -> Result<T, WireError> {
    if bytes.len() > limits.max_decoded_bytes {
        return Err(WireError::DecodedTooLarge {
            actual: bytes.len(),
            limit: limits.max_decoded_bytes,
        });
    }
    check_json_depth(bytes, limits.max_json_depth)?;
    Ok(serde_json::from_slice(bytes)?)
}

/// Non-recursive RFC 8259 container depth check executed before `serde_json`
/// sees untrusted bytes, rejecting excessive `{`/`[` nesting in O(n) time and
/// O(1) stack space.
fn check_json_depth(bytes: &[u8], max_depth: usize) -> Result<(), WireError> {
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escaped = false;
    for &byte in bytes {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth = depth.saturating_add(1);
                if depth > max_depth {
                    return Err(WireError::JsonDepthExceeded { limit: max_depth });
                }
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    Ok(())
}

fn validate_payment_required(value: &PaymentRequired) -> Result<(), WireError> {
    check_version(value.x402_version)?;
    if value.accepts.is_empty() {
        return Err(WireError::InvalidField {
            field: "accepts",
            reason: "must contain at least one payment requirement",
        });
    }
    for requirement in &value.accepts {
        validate_requirements(requirement)?;
    }
    Ok(())
}

fn validate_payment_payload(value: &PaymentPayload) -> Result<(), WireError> {
    check_version(value.x402_version)?;
    validate_requirements(&value.accepted)?;
    Ok(())
}

fn validate_settle_response(value: &SettleResponse) -> Result<(), WireError> {
    check_caip2_network(&value.network)?;
    if let Some(amount) = &value.settled_amount {
        check_atomic_amount("settledAmount", amount)?;
    }
    Ok(())
}

fn validate_requirements(req: &PaymentRequirements) -> Result<(), WireError> {
    if req.scheme.trim().is_empty() {
        return Err(WireError::InvalidField {
            field: "scheme",
            reason: "must not be empty",
        });
    }
    check_caip2_network(&req.network)?;
    check_atomic_amount("amount", &req.amount)?;
    if req.asset.trim().is_empty() {
        return Err(WireError::InvalidField {
            field: "asset",
            reason: "must not be empty",
        });
    }
    if req.pay_to.trim().is_empty() {
        return Err(WireError::InvalidField {
            field: "payTo",
            reason: "must not be empty",
        });
    }
    Ok(())
}

fn check_version(actual: u8) -> Result<(), WireError> {
    if actual != X402_VERSION {
        return Err(WireError::UnsupportedVersion {
            actual,
            expected: X402_VERSION,
        });
    }
    Ok(())
}

/// Checks CAIP-2 `<namespace>:<reference>` structure without constraining
/// future chain namespaces.
fn check_caip2_network(network: &str) -> Result<(), WireError> {
    let Some((namespace, reference)) = network.split_once(':') else {
        return Err(WireError::InvalidField {
            field: "network",
            reason: "must be a CAIP-2 `<namespace>:<reference>` identifier",
        });
    };
    if namespace.is_empty()
        || reference.is_empty()
        || reference.contains(':')
        || !namespace
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        || !reference
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(WireError::InvalidField {
            field: "network",
            reason: "must be a valid CAIP-2 `<namespace>:<reference>` identifier",
        });
    }
    Ok(())
}

fn check_atomic_amount(field: &'static str, amount: &str) -> Result<(), WireError> {
    if amount.is_empty() || !amount.bytes().all(|b| b.is_ascii_digit()) {
        return Err(WireError::InvalidField {
            field,
            reason: "must be a non-empty base-10 integer string",
        });
    }
    Ok(())
}
