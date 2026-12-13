//! Contract, security-bound, forward-compatibility, and fuzz seed-replay tests
//! for `goodfetch-x402-wire` (ADRs 0045 and 0067).

use std::collections::BTreeMap;

use data_encoding::BASE64;
use rstest::rstest;
use serde_json::{Map, json};

use crate::{
    DecodeLimits, EXTENSION_PAYMENT_IDENTIFIER, HEADER_PAYMENT_REQUIRED, HEADER_PAYMENT_RESPONSE,
    HEADER_PAYMENT_SIGNATURE, PaymentPayload, PaymentRequired, PaymentRequirements, ResourceInfo,
    SettleResponse, WireError, X402_VERSION, decode_payment_required, decode_payment_required_json,
    decode_payment_required_with, decode_payment_response, decode_payment_response_json,
    decode_payment_response_with, decode_payment_signature, decode_payment_signature_json,
    decode_payment_signature_with, encode_payment_required, encode_payment_response,
    encode_payment_signature,
};

fn sample_requirements() -> PaymentRequirements {
    PaymentRequirements {
        scheme: "exact".to_owned(),
        network: "eip155:8453".to_owned(),
        amount: "10000".to_owned(),
        asset: "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913".to_owned(),
        pay_to: "0x1111111111111111111111111111111111111111".to_owned(),
        max_timeout_seconds: Some(60),
        extra: Some(Map::from_iter([("name".to_owned(), json!("USDC"))])),
    }
}

#[test]
fn header_constants_match_x402_v2_names() {
    assert_eq!(HEADER_PAYMENT_REQUIRED, "PAYMENT-REQUIRED");
    assert_eq!(HEADER_PAYMENT_SIGNATURE, "PAYMENT-SIGNATURE");
    assert_eq!(HEADER_PAYMENT_RESPONSE, "PAYMENT-RESPONSE");
    assert_eq!(X402_VERSION, 2);
}

#[test]
fn payment_required_round_trips_with_extensions_and_resource() {
    let mut extensions = BTreeMap::new();
    extensions.insert(
        EXTENSION_PAYMENT_IDENTIFIER.to_owned(),
        json!({ "info": { "required": true } }),
    );
    let required = PaymentRequired {
        x402_version: X402_VERSION,
        error: Some("payment required".to_owned()),
        resource: Some(ResourceInfo {
            url: "https://paid.test/article/1".to_owned(),
            description: Some("Premium article".to_owned()),
            mime_type: Some("text/html".to_owned()),
        }),
        accepts: vec![sample_requirements()],
        extensions,
    };

    let encoded = encode_payment_required(&required).unwrap();
    let decoded = decode_payment_required(&encoded).unwrap();
    assert_eq!(decoded, required);
    assert!(decoded.advertises_payment_identifier());
}

#[test]
fn payment_signature_round_trips_and_reads_payment_identifier() {
    let payload = PaymentPayload {
        x402_version: X402_VERSION,
        resource: Some(ResourceInfo {
            url: "https://paid.test/article/1".to_owned(),
            description: None,
            mime_type: None,
        }),
        accepted: sample_requirements(),
        payload: json!({
            "signature": "0xdeadbeef",
            "authorization": {
                "from": "0x2222222222222222222222222222222222222222",
                "to": "0x1111111111111111111111111111111111111111",
                "value": "10000",
                "validBefore": "1900000000",
                "nonce": "0x01"
            }
        }),
        extensions: BTreeMap::new(),
    }
    .with_payment_identifier("pay_01j9example");

    let encoded = encode_payment_signature(&payload).unwrap();
    let decoded = decode_payment_signature(&encoded).unwrap();
    assert_eq!(decoded, payload);
    assert_eq!(decoded.payment_identifier(), Some("pay_01j9example"));
}

#[test]
fn payment_response_round_trips_success_and_failure_shapes() {
    let settled = SettleResponse {
        success: true,
        error_reason: None,
        error_message: None,
        transaction: "0xabc123".to_owned(),
        network: "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp".to_owned(),
        payer: Some("7xKXtg2CW87d97TXJSDpbD5jBkheTqA83TZRuJosgAsU".to_owned()),
        settled_amount: Some("5000".to_owned()),
        extensions: BTreeMap::new(),
    };
    let encoded = encode_payment_response(&settled).unwrap();
    assert_eq!(decode_payment_response(&encoded).unwrap(), settled);

    let failed = SettleResponse {
        success: false,
        error_reason: Some("insufficient_funds".to_owned()),
        error_message: Some("wallet balance too low".to_owned()),
        transaction: String::new(),
        network: "eip155:8453".to_owned(),
        payer: None,
        settled_amount: None,
        extensions: BTreeMap::new(),
    };
    let encoded_failed = encode_payment_response(&failed).unwrap();
    assert_eq!(decode_payment_response(&encoded_failed).unwrap(), failed);
}

#[test]
fn top_level_and_nested_wire_structs_tolerate_unknown_fields() {
    let required_json = json!({
        "x402Version": 2,
        "futureTopLevel": { "nested": [1, 2, 3] },
        "resource": {
            "url": "https://paid.test/doc",
            "futureResourceField": true
        },
        "accepts": [{
            "scheme": "upto",
            "network": "eip155:84532",
            "amount": "25000",
            "asset": "0xusdc",
            "payTo": "0xpayee",
            "futureAcceptField": "ignored"
        }]
    });
    let required = decode_payment_required_json(
        &serde_json::to_vec(&required_json).unwrap(),
        DecodeLimits::default(),
    )
    .unwrap();
    assert_eq!(required.accepts[0].scheme, "upto");

    let signature_json = json!({
        "x402Version": 2,
        "unknownTop": "ok",
        "accepted": {
            "scheme": "batch-settlement",
            "network": "eip155:1",
            "amount": "100",
            "asset": "USD",
            "payTo": "merchant.test",
            "unknownNested": 42
        },
        "payload": { "proof": "abc" },
        "extensions": { "payment-identifier": "direct-id" }
    });
    let sig = decode_payment_signature_json(
        &serde_json::to_vec(&signature_json).unwrap(),
        DecodeLimits::default(),
    )
    .unwrap();
    assert_eq!(sig.payment_identifier(), Some("direct-id"));

    let response_json = json!({
        "success": true,
        "transaction": "0xtx",
        "network": "eip155:8453",
        "payer": "0xpayer",
        "futureSettlementField": "preserved-compat"
    });
    let resp = decode_payment_response_json(
        &serde_json::to_vec(&response_json).unwrap(),
        DecodeLimits::default(),
    )
    .unwrap();
    assert!(resp.success);
}

#[rstest]
#[case::v1_payment_required(
    json!({
        "x402Version": 1,
        "accepts": [{
            "scheme": "exact",
            "network": "eip155:8453",
            "amount": "100",
            "asset": "0xa",
            "payTo": "0xb"
        }]
    }),
    true
)]
#[case::empty_accepts(json!({ "x402Version": 2, "accepts": [] }), false)]
#[case::non_caip2_network(
    json!({
        "x402Version": 2,
        "accepts": [{
            "scheme": "exact",
            "network": "base-sepolia",
            "amount": "100",
            "asset": "0xa",
            "payTo": "0xb"
        }]
    }),
    false
)]
#[case::non_numeric_amount(
    json!({
        "x402Version": 2,
        "accepts": [{
            "scheme": "exact",
            "network": "eip155:8453",
            "amount": "10.50",
            "asset": "0xa",
            "payTo": "0xb"
        }]
    }),
    false
)]
fn invalid_payment_required_payloads_are_rejected(
    #[case] payload: serde_json::Value,
    #[case] is_version_error: bool,
) {
    let bytes = serde_json::to_vec(&payload).unwrap();
    let err = decode_payment_required_json(&bytes, DecodeLimits::default()).unwrap_err();
    if is_version_error {
        assert!(matches!(
            err,
            WireError::UnsupportedVersion {
                actual: 1,
                expected: 2
            }
        ));
    } else {
        assert!(matches!(err, WireError::InvalidField { .. }), "{err:?}");
    }
}

#[test]
fn decoders_enforce_raw_size_decoded_size_and_json_nesting_bounds() {
    let limits = DecodeLimits {
        max_encoded_bytes: 32,
        max_decoded_bytes: 20,
        max_json_depth: 4,
    };

    // Raw header too large.
    let huge_header = "A".repeat(33);
    assert!(matches!(
        decode_payment_required_with(&huge_header, limits),
        Err(WireError::EncodedTooLarge {
            actual: 33,
            limit: 32
        })
    ));

    // Whitespace-padded raw header exceeding max_encoded_bytes is rejected BEFORE trimming.
    let padded_small = format!("{}e30={}", " ".repeat(20), " ".repeat(20));
    assert!(matches!(
        decode_payment_required_with(&padded_small, limits),
        Err(WireError::EncodedTooLarge {
            actual: 44,
            limit: 32
        })
    ));

    // Decoded JSON too large (21 bytes raw JSON -> 28 bytes base64 <= 32, decoded 21 > 20).
    let over_decoded_b64 = BASE64.encode(&[b' '; 21]);
    assert!(matches!(
        decode_payment_signature_with(&over_decoded_b64, limits),
        Err(WireError::DecodedTooLarge {
            actual: 21,
            limit: 20
        })
    ));

    // Deeply nested JSON rejected before serde_json recursion.
    let deep = format!("{}{}", "[".repeat(5), "]".repeat(5));
    assert!(matches!(
        decode_payment_response_with(&BASE64.encode(deep.as_bytes()), limits),
        Err(WireError::JsonDepthExceeded { limit: 4 })
    ));

    // Escaped braces inside JSON strings do not trip depth accounting.
    let with_braces_in_string = json!({
        "success": true,
        "transaction": "{{{{[[[[",
        "network": "eip155:8453"
    });
    let bytes = serde_json::to_vec(&with_braces_in_string).unwrap();
    let shallow_limits = DecodeLimits {
        max_encoded_bytes: 1024,
        max_decoded_bytes: 1024,
        max_json_depth: 2,
    };
    assert!(decode_payment_response_json(&bytes, shallow_limits).is_ok());
}

#[test]
fn wire_structs_tolerate_explicit_null_extensions() {
    let required_json = json!({
        "x402Version": 2,
        "accepts": [{
            "scheme": "exact",
            "network": "eip155:8453",
            "amount": "100",
            "asset": "0xusdc",
            "payTo": "0xpayee"
        }],
        "extensions": null
    });
    let required = decode_payment_required_json(
        &serde_json::to_vec(&required_json).unwrap(),
        DecodeLimits::default(),
    )
    .unwrap();
    assert!(required.extensions.is_empty());

    let signature_json = json!({
        "x402Version": 2,
        "accepted": {
            "scheme": "exact",
            "network": "eip155:8453",
            "amount": "100",
            "asset": "0xusdc",
            "payTo": "0xpayee"
        },
        "payload": { "sig": "0x1" },
        "extensions": null
    });
    let signature = decode_payment_signature_json(
        &serde_json::to_vec(&signature_json).unwrap(),
        DecodeLimits::default(),
    )
    .unwrap();
    assert!(signature.extensions.is_empty());

    let response_json = json!({
        "success": true,
        "transaction": "0xtx",
        "network": "eip155:8453",
        "extensions": null
    });
    let response = decode_payment_response_json(
        &serde_json::to_vec(&response_json).unwrap(),
        DecodeLimits::default(),
    )
    .unwrap();
    assert!(response.extensions.is_empty());
}

mod payment_required_replay {
    goodfetch_test_support::fuzz_replay!(crate::fuzz_payment_required, "fuzz/payment_required");
}

mod payment_signature_replay {
    goodfetch_test_support::fuzz_replay!(crate::fuzz_payment_signature, "fuzz/payment_signature");
}

mod payment_response_replay {
    goodfetch_test_support::fuzz_replay!(crate::fuzz_payment_response, "fuzz/payment_response");
}
