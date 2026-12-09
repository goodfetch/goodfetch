//! End-to-end wire interoperability between `goodfetch-x402-wire` and the
//! independent `goodfetch-proving-ground` executable's `paid.test` server and
//! facilitator stand-in (ADRs 0032, 0045 and 0087, #4613).

use std::collections::BTreeMap;
use std::time::Duration;

use data_encoding::HEXLOWER;
use goodfetch_test_support::{
    ChainAccounts, LOOPBACK_PORT_0, PROVING_GROUND_DEADLINE, ServeLine, TestEnv, Tool, UNSHAPED,
    reported_address_within, serve_arguments, tools,
};
use goodfetch_x402_wire::{
    DecodeLimits, HEADER_PAYMENT_REQUIRED, HEADER_PAYMENT_RESPONSE, HEADER_PAYMENT_SIGNATURE,
    PaymentPayload, PaymentRequirements, ResourceInfo, X402_VERSION, decode_payment_required,
    decode_payment_response, decode_payment_response_json, encode_payment_signature,
};
use hmac::{Hmac, Mac as _};
use serde_json::{Value, json};
use sha2::Sha256;

const SEED: u64 = 1537;
const VALID_BEFORE: u64 = 1_800_000_000;

struct RunningProvingGround {
    process: goodfetch_test_support::Process,
    _env: TestEnv,
    line: ServeLine,
}

impl Drop for RunningProvingGround {
    fn drop(&mut self) {
        let _ = self.process.interrupt_and_wait(Duration::from_secs(10));
    }
}

impl RunningProvingGround {
    fn start() -> Self {
        let env = TestEnv::new();
        let manifest = tools().expect("test tools manifest");
        let binary = manifest
            .path(Tool::ProvingGround)
            .expect("proving-ground binary");
        let mut command = env.process_command(binary);
        command.args(serve_arguments(SEED, LOOPBACK_PORT_0, UNSHAPED));
        let process = env.spawn(&mut command).expect("spawn proving-ground");
        let reported = reported_address_within(&mut process.child(), PROVING_GROUND_DEADLINE)
            .expect("proving-ground first line");
        let line: ServeLine =
            serde_json::from_value(reported.line).expect("proving-ground ServeLine");
        Self {
            process,
            _env: env,
            line,
        }
    }

    fn get(&self, host: &str, path: &str, headers: &[(&str, &str)]) -> HttpReply {
        let url = format!("http://{}{path}", self.line.address);
        let host_header = format!("{host}:{}", self.line.address.port());
        let mut req = ureq::get(&url)
            .config()
            .http_status_as_error(false)
            .build()
            .header("Host", &host_header);
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        let mut response = req.call().expect("HTTP GET to proving-ground");
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .filter_map(|(k, v)| {
                v.to_str()
                    .ok()
                    .map(|val| (k.as_str().to_ascii_lowercase(), val.to_owned()))
            })
            .collect();
        let body = response
            .body_mut()
            .read_to_string()
            .expect("UTF-8 response body");
        HttpReply {
            status,
            headers,
            body,
        }
    }
}

struct HttpReply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl HttpReply {
    fn header(&self, name: &str) -> Option<&str> {
        let needle = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k == &needle)
            .map(|(_, v)| v.as_str())
    }
}

fn build_signed_payload(
    accounts: &ChainAccounts,
    accepted: PaymentRequirements,
    resource: Option<ResourceInfo>,
    value: u128,
    nonce: &str,
    payment_id: &str,
) -> PaymentPayload {
    let key_bytes = HEXLOWER
        .decode(accounts.payer_key.trim_start_matches("0x").as_bytes())
        .expect("hex payer key");
    let mut mac = Hmac::<Sha256>::new_from_slice(&key_bytes).expect("hmac key");
    let message = format!(
        "{}|{}|{}|{}|{value}|{VALID_BEFORE}|{nonce}",
        accepted.scheme,
        accepted.network,
        accounts.payer_address.to_ascii_lowercase(),
        accounts.payee_address.to_ascii_lowercase(),
    );
    mac.update(message.as_bytes());
    let signature = format!("0x{}", HEXLOWER.encode(&mac.finalize().into_bytes()));
    PaymentPayload {
        x402_version: X402_VERSION,
        resource,
        accepted,
        payload: json!({
            "from": accounts.payer_address,
            "to": accounts.payee_address,
            "value": value.to_string(),
            "validBefore": VALID_BEFORE,
            "nonce": nonce,
            "signature": signature,
        }),
        extensions: BTreeMap::new(),
    }
    .with_payment_identifier(payment_id)
}

#[test]
fn paid_test_exact_and_upto_round_trip_with_wire_codecs() {
    let pg = RunningProvingGround::start();
    let accounts = &pg.line.fixtures.chain_accounts;

    // `exact` (2.paid.test): decode 402 PAYMENT-REQUIRED, send PAYMENT-SIGNATURE, decode 200 PAYMENT-RESPONSE.
    let unpaid_exact = pg.get("2.paid.test", "/page", &[]);
    assert_eq!(unpaid_exact.status, 402);
    let required_exact = decode_payment_required(
        unpaid_exact
            .header(HEADER_PAYMENT_REQUIRED)
            .expect("PAYMENT-REQUIRED header on 402"),
    )
    .expect("402 PAYMENT-REQUIRED decodes via goodfetch-x402-wire");
    assert_eq!(required_exact.x402_version, X402_VERSION);
    assert!(
        required_exact.advertises_payment_identifier(),
        "402 PAYMENT-REQUIRED must advertise extensions[\"payment-identifier\"]: {required_exact:?}"
    );
    assert_eq!(required_exact.accepts.len(), 1);
    let exact_req = required_exact.accepts[0].clone();
    assert_eq!(exact_req.scheme, "exact");
    assert_eq!(exact_req.amount, "10000");
    assert_eq!(exact_req.network, accounts.network);

    let exact_payload = build_signed_payload(
        accounts,
        exact_req,
        required_exact.resource.clone(),
        10_000,
        "0x0000000000000000000000000000000000000000000000000000000000000201",
        "pay_exact_001",
    );
    let exact_sig_header =
        encode_payment_signature(&exact_payload).expect("encode PAYMENT-SIGNATURE");
    let paid_exact = pg.get(
        "2.paid.test",
        "/page",
        &[(HEADER_PAYMENT_SIGNATURE, &exact_sig_header)],
    );
    assert_eq!(paid_exact.status, 200, "body={}", paid_exact.body);
    let settled_exact = decode_payment_response(
        paid_exact
            .header(HEADER_PAYMENT_RESPONSE)
            .expect("PAYMENT-RESPONSE header on 200"),
    )
    .expect("200 PAYMENT-RESPONSE decodes via goodfetch-x402-wire");
    assert!(settled_exact.success);
    assert_eq!(settled_exact.network, accounts.network);
    assert_eq!(settled_exact.settled_amount.as_deref(), Some("10000"));
    assert_eq!(
        settled_exact.payer.as_deref(),
        Some(accounts.payer_address.as_str())
    );
    assert!(!settled_exact.transaction.is_empty());

    let replay_exact = pg.get(
        "2.paid.test",
        "/page",
        &[(HEADER_PAYMENT_SIGNATURE, &exact_sig_header)],
    );
    assert_eq!(replay_exact.status, 402);
    let replay_required = decode_payment_required(
        replay_exact
            .header(HEADER_PAYMENT_REQUIRED)
            .expect("PAYMENT-REQUIRED on replay"),
    )
    .expect("replay PAYMENT-REQUIRED decodes");
    assert_eq!(replay_required.error.as_deref(), Some("replay"));

    // `upto` (3.paid.test): authorize max 20000, settle at actual 10000.
    let unpaid_upto = pg.get("3.paid.test", "/page", &[]);
    assert_eq!(unpaid_upto.status, 402);
    let required_upto = decode_payment_required(
        unpaid_upto
            .header(HEADER_PAYMENT_REQUIRED)
            .expect("PAYMENT-REQUIRED header on upto 402"),
    )
    .expect("upto PAYMENT-REQUIRED decodes");
    assert_eq!(required_upto.accepts[0].scheme, "upto");
    assert_eq!(required_upto.accepts[0].amount, "20000");

    let upto_payload = build_signed_payload(
        accounts,
        required_upto.accepts[0].clone(),
        required_upto.resource.clone(),
        20_000,
        "0x0000000000000000000000000000000000000000000000000000000000000202",
        "pay_upto_001",
    );
    let upto_sig_header = encode_payment_signature(&upto_payload).expect("encode upto signature");
    let paid_upto = pg.get(
        "3.paid.test",
        "/page",
        &[(HEADER_PAYMENT_SIGNATURE, &upto_sig_header)],
    );
    assert_eq!(paid_upto.status, 200, "body={}", paid_upto.body);
    let settled_upto = decode_payment_response(
        paid_upto
            .header(HEADER_PAYMENT_RESPONSE)
            .expect("PAYMENT-RESPONSE header on upto 200"),
    )
    .expect("upto PAYMENT-RESPONSE decodes");
    assert!(settled_upto.success);
    assert_eq!(settled_upto.settled_amount.as_deref(), Some("10000"));
}

#[test]
fn batch_challenge_facilitator_and_interrupted_round_trip_with_wire_codecs() {
    let pg = RunningProvingGround::start();
    let accounts = &pg.line.fixtures.chain_accounts;

    // `batch-settlement` (4.paid.test) 402 challenge decodes cleanly.
    let unpaid_batch = pg.get("4.paid.test", "/page", &[]);
    assert_eq!(unpaid_batch.status, 402);
    let required_batch = decode_payment_required(
        unpaid_batch
            .header(HEADER_PAYMENT_REQUIRED)
            .expect("PAYMENT-REQUIRED header on batch 402"),
    )
    .expect("batch PAYMENT-REQUIRED decodes");
    assert_eq!(required_batch.accepts[0].scheme, "batch-settlement");
    assert_eq!(required_batch.accepts[0].amount, "10000");
    assert!(required_batch.advertises_payment_identifier());

    // Facilitator `/settle` success and replay failure both decode as canonical SettleResponse.
    let fac_req = PaymentRequirements {
        scheme: "exact".to_owned(),
        network: accounts.network.clone(),
        amount: "10000".to_owned(),
        asset: accounts.token.clone(),
        pay_to: accounts.payee_address.clone(),
        max_timeout_seconds: Some(60),
        extra: None,
    };
    let fac_payload = build_signed_payload(
        accounts,
        fac_req.clone(),
        Some(ResourceInfo {
            url: "/page".to_owned(),
            description: None,
            mime_type: Some("text/html; charset=utf-8".to_owned()),
        }),
        10_000,
        "0x0000000000000000000000000000000000000000000000000000000000000203",
        "pay_fac_001",
    );
    let settle_body = json!({
        "paymentPayload": fac_payload,
        "paymentRequirements": fac_req,
    });
    let settle_ok_bytes = ureq::post(&format!("{}/settle", pg.line.fixtures.facilitator))
        .send_json(&settle_body)
        .expect("POST /settle")
        .into_body()
        .read_to_vec()
        .expect("settle body bytes");
    let settled_fac = decode_payment_response_json(&settle_ok_bytes, DecodeLimits::default())
        .expect("POST /settle success decodes as SettleResponse");
    assert!(settled_fac.success);
    assert_eq!(settled_fac.settled_amount.as_deref(), Some("10000"));

    let settle_replay_bytes = ureq::post(&format!("{}/settle", pg.line.fixtures.facilitator))
        .send_json(&settle_body)
        .expect("POST /settle replay")
        .into_body()
        .read_to_vec()
        .expect("settle replay bytes");
    let failed_fac = decode_payment_response_json(&settle_replay_bytes, DecodeLimits::default())
        .expect("POST /settle failure decodes as SettleResponse");
    assert!(!failed_fac.success);
    assert_eq!(failed_fac.error_reason.as_deref(), Some("replay"));
    assert_eq!(failed_fac.network, accounts.network);

    // Interrupted payment task (6.paid.test) accepts canonical wire-encoded PAYMENT-SIGNATURE.
    let interrupted_payload = build_signed_payload(
        accounts,
        fac_req,
        Some(ResourceInfo {
            url: "/page".to_owned(),
            description: None,
            mime_type: Some("text/html; charset=utf-8".to_owned()),
        }),
        10_000,
        "0x0000000000000000000000000000000000000000000000000000000000000204",
        "pay_int_001",
    );
    let interrupted_header =
        encode_payment_signature(&interrupted_payload).expect("encode interrupted signature");
    let interrupted_reply = pg.get(
        "6.paid.test",
        "/page",
        &[(HEADER_PAYMENT_SIGNATURE, &interrupted_header)],
    );
    assert_eq!(interrupted_reply.status, 503);
    assert_eq!(
        interrupted_reply.header("x-payment-interrupted"),
        Some("settled")
    );
    let parsed: Value = serde_json::from_str(&interrupted_reply.body).expect("interrupted json");
    assert_eq!(parsed["interrupted"], "settled");
}
