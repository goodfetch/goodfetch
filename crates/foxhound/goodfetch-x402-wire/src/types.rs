//! Canonical Linux Foundation x402 v2 wire structures (ADR 0045).
//!
//! Top-level wire structs intentionally omit `#[serde(deny_unknown_fields)]`
//! so newer gateway extensions and optional fields do not break decoding.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Canonical x402 protocol version (`2`).
pub const X402_VERSION: u8 = 2;

/// HTTP response header carrying a Base64-encoded [`PaymentRequired`] payload.
pub const HEADER_PAYMENT_REQUIRED: &str = "PAYMENT-REQUIRED";

/// HTTP request header carrying a Base64-encoded [`PaymentPayload`] payload.
pub const HEADER_PAYMENT_SIGNATURE: &str = "PAYMENT-SIGNATURE";

/// HTTP response header carrying a Base64-encoded [`SettleResponse`] payload.
pub const HEADER_PAYMENT_RESPONSE: &str = "PAYMENT-RESPONSE";

/// Extension key for the x402 v2 `payment-identifier` idempotency extension.
pub const EXTENSION_PAYMENT_IDENTIFIER: &str = "payment-identifier";

/// Metadata describing the paid resource (`resource` object in x402 v2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceInfo {
    /// Target resource URL.
    pub url: String,
    /// Optional human-readable description of the resource.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Optional MIME type of the resource response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// One payment option accepted by a server (`accepts[]` entry in x402 v2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaymentRequirements {
    /// Payment scheme name (for example `exact`, `upto`, or `batch-settlement`).
    pub scheme: String,
    /// CAIP-2 network identifier (for example `eip155:8453` or
    /// `solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp`).
    pub network: String,
    /// Required or maximum amount in atomic asset units as a base-10 integer
    /// string (`accepts[].amount`).
    pub amount: String,
    /// Asset identifier or token contract address.
    pub asset: String,
    /// Recipient wallet or account address (`payTo`).
    pub pay_to: String,
    /// Optional settlement timeout in seconds (`maxTimeoutSeconds`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_timeout_seconds: Option<u64>,
    /// Optional scheme-specific metadata (`extra`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<Map<String, Value>>,
}

/// Server demand carried in [`HEADER_PAYMENT_REQUIRED`] on HTTP `402`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaymentRequired {
    /// Wire protocol version; must equal [`X402_VERSION`] (`2`).
    pub x402_version: u8,
    /// Optional human-readable error or reason accompanying the `402`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Optional resource metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<ResourceInfo>,
    /// Accepted payment requirement options.
    pub accepts: Vec<PaymentRequirements>,
    /// Optional x402 v2 extensions keyed by extension name.
    #[serde(
        default,
        deserialize_with = "deserialize_extensions_or_null",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub extensions: BTreeMap<String, Value>,
}

impl PaymentRequired {
    /// Whether the server advertises the `payment-identifier` extension.
    #[must_use]
    pub fn advertises_payment_identifier(&self) -> bool {
        self.extensions.contains_key(EXTENSION_PAYMENT_IDENTIFIER)
    }
}

/// Signed client payment carried in [`HEADER_PAYMENT_SIGNATURE`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaymentPayload {
    /// Wire protocol version; must equal [`X402_VERSION`] (`2`).
    pub x402_version: u8,
    /// Optional resource metadata echoed from [`PaymentRequired`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<ResourceInfo>,
    /// The chosen requirement copied from `PaymentRequired.accepts`.
    pub accepted: PaymentRequirements,
    /// Scheme- and network-specific authorization payload.
    pub payload: Value,
    /// Optional x402 v2 extensions (such as `extensions["payment-identifier"]`).
    #[serde(
        default,
        deserialize_with = "deserialize_extensions_or_null",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub extensions: BTreeMap<String, Value>,
}

impl PaymentPayload {
    /// Attaches the canonical x402 v2 `payment-identifier` extension value
    /// (`extensions["payment-identifier"] = { "info": { "id": id } }`).
    #[must_use]
    pub fn with_payment_identifier(mut self, id: impl Into<String>) -> Self {
        self.extensions.insert(
            EXTENSION_PAYMENT_IDENTIFIER.to_owned(),
            json!({ "info": { "id": id.into() } }),
        );
        self
    }

    /// Reads the payment identifier from `extensions["payment-identifier"]`,
    /// accepting canonical `{ "info": { "id": "..." } }`, `{ "id": "..." }`,
    /// or a direct string value.
    #[must_use]
    pub fn payment_identifier(&self) -> Option<&str> {
        let entry = self.extensions.get(EXTENSION_PAYMENT_IDENTIFIER)?;
        entry
            .get("info")
            .and_then(|info| info.get("id"))
            .and_then(Value::as_str)
            .or_else(|| entry.get("id").and_then(Value::as_str))
            .or_else(|| entry.as_str())
    }
}

/// Facilitator or server settlement outcome carried in
/// [`HEADER_PAYMENT_RESPONSE`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettleResponse {
    /// Whether settlement succeeded.
    pub success: bool,
    /// Machine-readable rejection or failure reason when `success` is `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_reason: Option<String>,
    /// Optional human-readable error detail when `success` is `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// Settled transaction hash or identifier (may be empty on failure).
    #[serde(default)]
    pub transaction: String,
    /// CAIP-2 network identifier where settlement occurred.
    pub network: String,
    /// Optional payer address (`payer`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payer: Option<String>,
    /// Optional actual settled amount in atomic units (for example on `upto`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_amount: Option<String>,
    /// Optional x402 v2 extensions.
    #[serde(
        default,
        deserialize_with = "deserialize_extensions_or_null",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub extensions: BTreeMap<String, Value>,
}

/// Deserializes `extensions` treating explicit JSON `null` as an empty map so
/// live gateways sending `"extensions": null` decode cleanly.
fn deserialize_extensions_or_null<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<BTreeMap<String, Value>>::deserialize(deserializer)?.unwrap_or_default())
}
