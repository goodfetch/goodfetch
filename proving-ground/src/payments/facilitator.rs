//! x402 facilitator HTTP stand-in (#1537, ADRs 0045 and 0076):
//! verifies and settles `exact`, `upto`, and `batch-settlement` x402 payment
//! payloads against the Proving ground's local chain on loopback, with no
//! external network calls.
#![expect(
    clippy::disallowed_types,
    reason = "the facilitator stand-in opens its own loopback listener outside the engine transport (ADR 0060)"
)]

use std::net::{IpAddr, SocketAddr};

use anyhow::Result;
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::{Method, Request, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::chain::{Chain, NETWORK, NonceState, SigningInput};
use super::http;

const BODY_LIMIT: usize = 256 * 1024;

/// Supported x402 schemes.
pub(crate) const SCHEMES: [&str; 3] = ["exact", "upto", "batch-settlement"];

/// Resource metadata optionally echoed on an x402 v2 [`PaymentPayload`].
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ResourceInfo {
    pub(crate) url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) mime_type: Option<String>,
}

/// Decoded x402 v2 payment payload carried in `payment-signature` (base64 JSON)
/// or submitted to the facilitator's `/verify` and `/settle` endpoints.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PaymentPayload {
    pub(crate) x402_version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) resource: Option<ResourceInfo>,
    pub(crate) accepted: PaymentRequirements,
    pub(crate) payload: Authorization,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) extensions: Option<serde_json::Value>,
}

/// Payment authorization fields inside [`PaymentPayload`].
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Authorization {
    pub(crate) from: String,
    pub(crate) to: String,
    pub(crate) value: String,
    pub(crate) valid_before: u64,
    pub(crate) nonce: String,
    pub(crate) signature: String,
}

/// Requirements against which the facilitator verifies or settles a payment.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PaymentRequirements {
    pub(crate) scheme: String,
    pub(crate) network: String,
    pub(crate) amount: String,
    pub(crate) asset: String,
    pub(crate) pay_to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_timeout_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) extra: Option<serde_json::Value>,
    /// Optional actual amount to settle for `upto` (defaults to `amount`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) settle_amount: Option<String>,
}

/// Result of a facilitator settlement.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Settlement {
    pub(crate) success: bool,
    pub(crate) transaction: String,
    pub(crate) network: String,
    pub(crate) payer: String,
    #[serde(serialize_with = "serialize_u128_as_str")]
    pub(crate) settled_amount: u128,
}

fn serialize_u128_as_str<S: serde::Serializer>(
    value: &u128,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&value.to_string())
}

/// Why a payment failed verification or settlement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Rejection {
    UnsupportedScheme,
    WrongNetwork,
    WrongAsset,
    WrongPayee,
    WrongAmount,
    Unsigned,
    Expired,
    Replay,
    InsufficientFunds,
    Malformed,
}

impl Rejection {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::UnsupportedScheme => "unsupported_scheme",
            Self::WrongNetwork => "wrong_network",
            Self::WrongAsset => "wrong_asset",
            Self::WrongPayee => "wrong_payee",
            Self::WrongAmount => "wrong_amount",
            Self::Unsigned => "unsigned",
            Self::Expired => "expired",
            Self::Replay => "replay",
            Self::InsufficientFunds => "insufficient_funds",
            Self::Malformed => "malformed",
        }
    }
}

/// Shared facilitator logic backed by the local [`Chain`].
#[derive(Clone)]
pub(crate) struct Facilitator {
    chain: Chain,
}

/// Bound facilitator HTTP server.
pub(crate) struct FacilitatorServer {
    listener: TcpListener,
    facilitator: Facilitator,
}

impl Facilitator {
    pub(crate) fn new(chain: Chain) -> Self {
        Self { chain }
    }

    pub(crate) fn chain(&self) -> &Chain {
        &self.chain
    }

    /// Verifies `payment` against `requirements` and returns the atomic amount
    /// that will be settled if valid.
    pub(crate) fn verify(
        &self,
        payment: &PaymentPayload,
        requirements: &PaymentRequirements,
    ) -> Result<u128, Rejection> {
        if payment.x402_version != 2 || !SCHEMES.contains(&payment.accepted.scheme.as_str()) {
            return Err(Rejection::UnsupportedScheme);
        }
        if payment.accepted.scheme != requirements.scheme {
            return Err(Rejection::UnsupportedScheme);
        }
        if payment.accepted.network != NETWORK || payment.accepted.network != requirements.network {
            return Err(Rejection::WrongNetwork);
        }
        if !payment
            .accepted
            .asset
            .eq_ignore_ascii_case(&requirements.asset)
        {
            return Err(Rejection::WrongAsset);
        }
        if !payment
            .accepted
            .pay_to
            .eq_ignore_ascii_case(&requirements.pay_to)
            || !payment
                .payload
                .to
                .eq_ignore_ascii_case(&requirements.pay_to)
        {
            return Err(Rejection::WrongPayee);
        }
        let accepted_amount: u128 = payment
            .accepted
            .amount
            .parse()
            .map_err(|_| Rejection::Malformed)?;
        let required: u128 = requirements
            .amount
            .parse()
            .map_err(|_| Rejection::Malformed)?;
        if accepted_amount != required {
            return Err(Rejection::WrongAmount);
        }
        let offered: u128 = payment
            .payload
            .value
            .parse()
            .map_err(|_| Rejection::Malformed)?;
        let settle_amount = match &requirements.settle_amount {
            Some(amount) => amount.parse().map_err(|_| Rejection::Malformed)?,
            None => required,
        };
        match payment.accepted.scheme.as_str() {
            "exact" | "batch-settlement" => {
                if offered != required {
                    return Err(Rejection::WrongAmount);
                }
            }
            "upto" => {
                if offered < settle_amount || offered < required {
                    return Err(Rejection::WrongAmount);
                }
            }
            _ => return Err(Rejection::UnsupportedScheme),
        }
        let signing_input = SigningInput {
            scheme: &payment.accepted.scheme,
            network: &payment.accepted.network,
            from: &payment.payload.from,
            to: &payment.payload.to,
            value: offered,
            valid_before: payment.payload.valid_before,
            nonce: &payment.payload.nonce,
        };
        if payment.payload.signature.is_empty()
            || !self
                .chain
                .verify_signature(&signing_input, &payment.payload.signature)
        {
            return Err(Rejection::Unsigned);
        }
        if let Some(existing) = self.chain.nonce_record(&payment.payload.nonce) {
            return match existing.state {
                NonceState::Settled => Err(Rejection::Replay),
                NonceState::Expired => Err(Rejection::Expired),
                NonceState::Pending => Ok(settle_amount),
            };
        }
        if self.chain.block_timestamp() >= payment.payload.valid_before {
            return Err(Rejection::Expired);
        }
        Ok(settle_amount)
    }

    /// Verifies and settles `payment` on the local chain.
    pub(crate) fn settle(
        &self,
        payment: &PaymentPayload,
        requirements: &PaymentRequirements,
    ) -> Result<Settlement, Rejection> {
        let settled_amount = self.verify(payment, requirements)?;
        let tx = self
            .chain
            .settle(
                &payment.accepted.scheme,
                &payment.payload.from,
                &payment.payload.to,
                settled_amount,
                payment.payload.valid_before,
                &payment.payload.nonce,
            )
            .map_err(|err| match err.as_str() {
                "replay" => Rejection::Replay,
                "expired" => Rejection::Expired,
                "insufficient_funds" => Rejection::InsufficientFunds,
                _ => Rejection::Malformed,
            })?;
        Ok(Settlement {
            success: true,
            transaction: tx,
            network: NETWORK.to_owned(),
            payer: payment.payload.from.to_ascii_lowercase(),
            settled_amount,
        })
    }
}

impl FacilitatorServer {
    pub(crate) async fn bind(host: IpAddr, facilitator: Facilitator) -> Result<Self> {
        let listener = http::bind(host, "the x402 facilitator stand-in").await?;
        Ok(Self {
            listener,
            facilitator,
        })
    }

    pub(crate) fn address(&self) -> Result<SocketAddr> {
        http::address(&self.listener, "the facilitator")
    }

    pub(crate) async fn run(self, tracker: TaskTracker, stop: CancellationToken) {
        http::serve(self.listener, self.facilitator, handle_http, tracker, stop).await;
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FacilitatorRequest {
    payment_payload: PaymentPayload,
    payment_requirements: PaymentRequirements,
}

async fn handle_http(
    facilitator: Facilitator,
    request: Request<Incoming>,
) -> Response<Full<Bytes>> {
    match (request.method(), request.uri().path()) {
        (&Method::GET, "/supported") => {
            let kinds = facilitator.chain().supported_kinds(&SCHEMES);
            http::json_response(StatusCode::OK, &json!({ "kinds": kinds }))
        }
        (&Method::POST, "/verify") => {
            let Some(req) = read_body(request).await else {
                return http::json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({"isValid": false, "invalidReason": "malformed"}),
                );
            };
            match facilitator.verify(&req.payment_payload, &req.payment_requirements) {
                Ok(amount) => http::json_response(
                    StatusCode::OK,
                    &json!({
                        "isValid": true,
                        "payer": req.payment_payload.payload.from,
                        "settledAmount": amount.to_string(),
                    }),
                ),
                Err(reason) => http::json_response(
                    StatusCode::OK,
                    &json!({
                        "isValid": false,
                        "invalidReason": reason.code(),
                    }),
                ),
            }
        }
        (&Method::POST, "/settle") => {
            let Some(req) = read_body(request).await else {
                return http::json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({
                        "success": false,
                        "errorReason": "malformed",
                        "transaction": "",
                        "network": NETWORK,
                    }),
                );
            };
            match facilitator.settle(&req.payment_payload, &req.payment_requirements) {
                Ok(settlement) => http::json_response(
                    StatusCode::OK,
                    &serde_json::to_value(settlement)
                        .expect("invariant: settlement serializes to JSON"),
                ),
                Err(reason) => http::json_response(
                    StatusCode::OK,
                    &json!({
                        "success": false,
                        "errorReason": reason.code(),
                        "transaction": "",
                        "network": NETWORK,
                    }),
                ),
            }
        }
        _ => http::json_response(StatusCode::NOT_FOUND, &json!({"error": "not_found"})),
    }
}

async fn read_body(request: Request<Incoming>) -> Option<FacilitatorRequest> {
    let collected = Limited::new(request.into_body(), BODY_LIMIT)
        .collect()
        .await
        .ok()?;
    serde_json::from_slice(&collected.to_bytes()).ok()
}
