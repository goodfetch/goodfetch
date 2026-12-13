//! Deterministic benchmark scenarios for `goodfetch-collie-client` (ADR 0071):
//! Standard Webhooks `v1` signature verification and JSON Schema generation.

use std::time::{Duration, UNIX_EPOCH};

use data_encoding::BASE64;
use goodfetch_collie_client::{Schema, VerifyWebhookOptions, verify_webhook_with};
use goodfetch_protocol::notifications::{
    NOTIFICATION_PAYLOAD_VERSION, NotificationData, NotificationPayload, ThinNotification,
};
use goodfetch_protocol::run::RunId;
use hmac::{Hmac, Mac as _};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

/// Visibly fake constant test key matching `webhook.rs` doctests.
const TEST_WEBHOOK_SECRET: &str = "whsec_AAAAAAAAAAAAAAAAAAAAAAAA";
const TEST_WEBHOOK_ID: &str = "evt_01jdq8x2y50000000000000000";
const TEST_TIMESTAMP_SECS: u64 = 1_767_603_600;
const TEST_TIMESTAMP_STR: &str = "1767603600";

pub(crate) struct WebhookFixture {
    body: Vec<u8>,
    signature: String,
    options: VerifyWebhookOptions,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
struct BenchRecord {
    title: String,
    url: String,
    price_cents: u64,
    in_stock: bool,
    tags: Vec<String>,
}

pub(crate) fn webhook_fixture() -> WebhookFixture {
    let payload = NotificationPayload {
        kind: "notification.run_finished".to_owned(),
        timestamp: UNIX_EPOCH + Duration::from_secs(TEST_TIMESTAMP_SECS),
        format: NOTIFICATION_PAYLOAD_VERSION,
        data: NotificationData::Thin(ThinNotification {
            event_id: TEST_WEBHOOK_ID.to_owned(),
            run_id: Some(
                RunId::parse("run_01jdq8x2y50000000000000000").expect("invariant: valid RunId"),
            ),
            schedule_id: None,
            link: Some("https://goodfetch.example/runs/bench".to_owned()),
        }),
    };
    let body = serde_json::to_vec(&payload).expect("invariant: NotificationPayload serializes");
    let raw_key = BASE64
        .decode(
            TEST_WEBHOOK_SECRET
                .strip_prefix("whsec_")
                .expect("invariant: whsec_ prefix")
                .as_bytes(),
        )
        .expect("invariant: valid base64 key");
    let mut mac = Hmac::<Sha256>::new_from_slice(&raw_key).expect("invariant: HMAC accepts key");
    mac.update(format!("{TEST_WEBHOOK_ID}.{TEST_TIMESTAMP_STR}.").as_bytes());
    mac.update(&body);
    let signature = format!("v1,{}", BASE64.encode(&mac.finalize().into_bytes()));
    let options = VerifyWebhookOptions::default()
        .tolerance(Duration::from_secs(300))
        .at(UNIX_EPOCH + Duration::from_secs(TEST_TIMESTAMP_SECS + 5));
    WebhookFixture {
        body,
        signature,
        options,
    }
}

pub(crate) fn verify_webhooks(fixture: &WebhookFixture, repeats: usize) -> usize {
    let mut verified = 0usize;
    for _ in 0..repeats {
        let headers = [
            ("webhook-id", TEST_WEBHOOK_ID),
            ("webhook-timestamp", TEST_TIMESTAMP_STR),
            ("webhook-signature", fixture.signature.as_str()),
        ];
        let payload = verify_webhook_with(
            &fixture.body,
            headers,
            &[TEST_WEBHOOK_SECRET],
            &fixture.options,
        )
        .expect("invariant: signed webhook verifies");
        verified += payload.kind.len();
    }
    assert!(verified > 0, "webhook verification must decode payloads");
    verified
}

pub(crate) fn build_schemas(repeats: usize) -> usize {
    let mut total = 0usize;
    for _ in 0..repeats {
        let schema = Schema::<BenchRecord>::derived();
        let serialized = serde_json::to_string(schema.wire_schema())
            .expect("invariant: schema JSON value serializes");
        total += serialized.len();
    }
    assert!(total > 0, "schema generation must emit JSON");
    total
}
