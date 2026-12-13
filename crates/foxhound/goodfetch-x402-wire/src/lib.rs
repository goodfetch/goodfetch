//! Clean-room Linux Foundation x402 v2 wire types and bounded Base64/JSON
//! HTTP header codecs for Foxhound's Paid fetches (ADRs 0045, 0067, 0087 and
//! 0088).
//!
//! Covers the three canonical x402 v2 HTTP headers:
//! - [`HEADER_PAYMENT_REQUIRED`] (`PAYMENT-REQUIRED` on HTTP `402`):
//!   [`PaymentRequired`]
//! - [`HEADER_PAYMENT_SIGNATURE`] (`PAYMENT-SIGNATURE` on paid retry):
//!   [`PaymentPayload`]
//! - [`HEADER_PAYMENT_RESPONSE`] (`PAYMENT-RESPONSE` on settled `200`):
//!   [`SettleResponse`]
//!
//! Top-level wire structs tolerate unknown fields for forward compatibility
//! with live gateways, while every decoder enforces explicit bounds on raw
//! header length, decoded JSON byte size, and JSON nesting depth without
//! panicking.

mod codec;
mod types;

pub use codec::{
    DEFAULT_MAX_DECODED_BYTES, DEFAULT_MAX_ENCODED_BYTES, DEFAULT_MAX_JSON_DEPTH, DecodeLimits,
    WireError, decode_payment_required, decode_payment_required_json, decode_payment_required_with,
    decode_payment_response, decode_payment_response_json, decode_payment_response_with,
    decode_payment_signature, decode_payment_signature_json, decode_payment_signature_with,
    encode_payment_required, encode_payment_response, encode_payment_signature,
    fuzz_payment_required, fuzz_payment_response, fuzz_payment_signature,
};
pub use types::{
    EXTENSION_PAYMENT_IDENTIFIER, HEADER_PAYMENT_REQUIRED, HEADER_PAYMENT_RESPONSE,
    HEADER_PAYMENT_SIGNATURE, PaymentPayload, PaymentRequired, PaymentRequirements, ResourceInfo,
    SettleResponse, X402_VERSION,
};

#[cfg(test)]
mod tests;
