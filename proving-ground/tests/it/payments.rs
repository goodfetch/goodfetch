//! Black-box tests for pay-per-crawl and x402 pages settled on the Proving
//! ground's local chain (#1537, ADRs 0045 and 0076): each test drives `serve`
//! with a plain HTTP client, never an engine crate.
//!
//! Covers: story:2-33
#![expect(
    clippy::disallowed_types,
    reason = "the test serves an agent's Web Bot Auth key directory on its own loopback socket"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "the test serves a key directory on a thread of its own and signs Web Bot Auth requests with wall-clock expiry"
)]

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::time::Duration;

use data_encoding::{BASE64, BASE64URL_NOPAD, HEXLOWER};
use ed25519_dalek::SigningKey;
use goodfetch_test_support::ROUTES;
use hmac::{Hmac, Mac as _};
use indexmap::IndexMap;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use web_bot_auth::components::{
    CoveredComponent, DerivedComponent, HTTPField, HTTPFieldParametersSet,
};
use web_bot_auth::keyring::{Algorithm, Thumbprintable};
use web_bot_auth::message_signatures::{MessageSigner, UnsignedMessage};

use crate::proving_ground::ProvingGround;

const SEED: u64 = 1537;

/// Deterministic Ed25519 test key for Web Bot Auth (RFC 9421 Appendix B.1.4).
const AGENT_KEY: [u8; 32] = [
    0x9f, 0x83, 0x62, 0xf8, 0x7a, 0x48, 0x4a, 0x95, 0x4e, 0x6e, 0x74, 0x0c, 0x5b, 0x4c, 0x0e, 0x84,
    0x22, 0x91, 0x39, 0xa2, 0x0a, 0xa8, 0xab, 0x56, 0xff, 0x66, 0x58, 0x6f, 0x6a, 0x7d, 0x29, 0xc5,
];

fn jwk(private: &[u8; 32]) -> (Thumbprintable, String) {
    let public = SigningKey::from_bytes(private).verifying_key().to_bytes();
    let key = Thumbprintable::OKP {
        crv: "Ed25519".to_owned(),
        x: BASE64URL_NOPAD.encode(&public),
    };
    let thumbprint = key.b64_thumbprint();
    (key, thumbprint)
}

struct Covered {
    components: IndexMap<CoveredComponent, String>,
    label: &'static str,
    input: String,
    signature: String,
}

impl UnsignedMessage for Covered {
    fn fetch_components_to_cover(&self) -> IndexMap<CoveredComponent, String> {
        self.components.clone()
    }

    fn register_header_contents(&mut self, signature_input: String, signature_header: String) {
        self.input = format!("{}={signature_input}", self.label);
        self.signature = format!("{}={signature_header}", self.label);
    }
}

fn sign_wba(
    key: &[u8; 32],
    tag: &str,
    label: &'static str,
    nonce_byte: u8,
    components: IndexMap<CoveredComponent, String>,
) -> (String, String) {
    let mut covered = Covered {
        components,
        label,
        input: String::new(),
        signature: String::new(),
    };
    MessageSigner {
        keyid: jwk(key).1,
        nonce: BASE64URL_NOPAD.encode(&[nonce_byte; 32]),
        tag: tag.to_owned(),
    }
    .generate_signature_headers_content(
        &mut covered,
        Duration::from_secs(60),
        Algorithm::Ed25519,
        key,
    )
    .expect("the Web Bot Auth message signs");
    (covered.input, covered.signature)
}

fn authority_component(value: &str, request: bool) -> (CoveredComponent, String) {
    (
        CoveredComponent::Derived(DerivedComponent::Authority { req: request }),
        value.to_owned(),
    )
}

fn field_component(name: &str, value: &str) -> (CoveredComponent, String) {
    (
        CoveredComponent::HTTP(HTTPField {
            name: name.to_owned(),
            parameters: HTTPFieldParametersSet(vec![]),
        }),
        value.to_owned(),
    )
}

/// Serves a loopback Web Bot Auth key directory for `AGENT_KEY` and returns its origin.
fn start_key_directory() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind key directory");
    let origin = format!("http://{}", listener.local_addr().expect("dir addr"));
    let host = origin.trim_start_matches("http://").to_owned();
    let (key_jwk, thumbprint) = jwk(&AGENT_KEY);
    let mut key_value = serde_json::to_value(key_jwk).expect("jwk json");
    key_value["kid"] = json!(thumbprint);
    let body = json!({ "keys": [key_value] }).to_string();
    let digest = format!(
        "sha-256=:{}:",
        BASE64.encode(&Sha256::digest(body.as_bytes()))
    );
    let (input, signature) = sign_wba(
        &AGENT_KEY,
        "http-message-signatures-directory",
        "sig1",
        1,
        IndexMap::from([
            authority_component(&host, true),
            field_component("content-digest", &digest),
        ]),
    );
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/http-message-signatures-directory+json\r\n\
         Content-Digest: {digest}\r\nSignature-Input: {input}\r\nSignature: {signature}\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(response.as_bytes());
        }
    });
    origin
}

struct Accounts {
    chain: String,
    facilitator: String,
    network: String,
    sender: String,
    sender_key: String,
    recipient: String,
    token: String,
    permit2: String,
}

fn read_accounts(ground: &ProvingGround) -> Accounts {
    let first = ground.line_json();
    let accounts = &first["chain_accounts"];
    Accounts {
        chain: first["chain"].as_str().expect("chain url").to_owned(),
        facilitator: first["facilitator"]
            .as_str()
            .expect("facilitator url")
            .to_owned(),
        network: accounts["network"].as_str().expect("network").to_owned(),
        sender: accounts["payer_address"]
            .as_str()
            .expect("payer")
            .to_owned(),
        sender_key: accounts["payer_key"]
            .as_str()
            .expect("payer key")
            .to_owned(),
        recipient: accounts["payee_address"]
            .as_str()
            .expect("payee")
            .to_owned(),
        token: accounts["token"].as_str().expect("token").to_owned(),
        permit2: accounts["permit2"].as_str().expect("permit2").to_owned(),
    }
}

fn sign_x402_payload_json(
    accounts: &Accounts,
    scheme: &str,
    accepted_amount: u128,
    value: u128,
    valid_before: u64,
    nonce: &str,
) -> Value {
    let key_bytes = HEXLOWER
        .decode(accounts.sender_key.trim_start_matches("0x").as_bytes())
        .expect("hex payer key");
    let mut mac = Hmac::<Sha256>::new_from_slice(&key_bytes).expect("hmac key");
    let message = format!(
        "{scheme}|{}|{}|{}|{value}|{valid_before}|{nonce}",
        accounts.network,
        accounts.sender.to_ascii_lowercase(),
        accounts.recipient.to_ascii_lowercase()
    );
    mac.update(message.as_bytes());
    let sig = format!("0x{}", HEXLOWER.encode(&mac.finalize().into_bytes()));
    json!({
        "x402Version": 2,
        "resource": {
            "url": "/page",
            "mimeType": "text/html; charset=utf-8",
        },
        "accepted": {
            "scheme": scheme,
            "network": accounts.network,
            "amount": accepted_amount.to_string(),
            "asset": accounts.token,
            "payTo": accounts.recipient,
        },
        "payload": {
            "from": accounts.sender,
            "to": accounts.recipient,
            "value": value.to_string(),
            "validBefore": valid_before,
            "nonce": nonce,
            "signature": sig,
        }
    })
}

fn sign_x402_payload(
    accounts: &Accounts,
    scheme: &str,
    accepted_amount: u128,
    value: u128,
    valid_before: u64,
    nonce: &str,
) -> String {
    let payload = sign_x402_payload_json(
        accounts,
        scheme,
        accepted_amount,
        value,
        valid_before,
        nonce,
    );
    BASE64.encode(&serde_json::to_vec(&payload).expect("serialize payload"))
}

fn unsigned_x402_payload(
    accounts: &Accounts,
    scheme: &str,
    amount: u128,
    valid_before: u64,
    nonce: &str,
) -> String {
    let mut payload = sign_x402_payload_json(accounts, scheme, amount, amount, valid_before, nonce);
    payload["payload"]["signature"] = json!("");
    BASE64.encode(&serde_json::to_vec(&payload).expect("serialize unsigned payload"))
}

fn assert_v2_payment_required(
    resp: &crate::proving_ground::Answer,
    expected_scheme: &str,
    expected_amount: &str,
    expected_target: &str,
    expected_facilitator: &str,
) {
    assert_eq!(resp.status, 402);
    let header_raw = resp
        .header("payment-required")
        .expect("payment-required header");
    let decoded: Value = serde_json::from_slice(
        &BASE64
            .decode(header_raw.as_bytes())
            .expect("base64 payment-required"),
    )
    .expect("json payment-required");
    let body = resp.json();
    assert_eq!(
        decoded, body,
        "PAYMENT-REQUIRED header and 402 body must match"
    );
    assert_eq!(body["x402Version"], 2);
    assert_eq!(
        body["resource"],
        json!({
            "url": expected_target,
            "mimeType": "text/html; charset=utf-8",
        })
    );
    let accept = &body["accepts"][0];
    assert_eq!(accept["scheme"], expected_scheme);
    assert_eq!(accept["amount"], expected_amount);
    assert!(
        accept.get("maxAmountRequired").is_none(),
        "v2 accepts[] must not contain v1 maxAmountRequired: {accept}"
    );
    assert!(
        accept.get("resource").is_none(),
        "v2 accepts[] must not contain bare resource: {accept}"
    );
    assert!(
        accept.get("facilitator").is_none(),
        "v2 accepts[] must place facilitator inside extra: {accept}"
    );
    assert_eq!(accept["extra"]["facilitator"], expected_facilitator);
    assert_eq!(accept["extra"]["paymentIdentifierSupported"], true);
    assert_eq!(
        body["extensions"]["payment-identifier"]["info"]["required"],
        false
    );
}

fn assert_v2_payment_response(
    resp: &crate::proving_ground::Answer,
    expected_network: &str,
    expected_payer: &str,
    expected_settled_amount: &str,
) {
    let header_raw = resp
        .header("payment-response")
        .expect("payment-response header");
    let decoded: Value = serde_json::from_slice(
        &BASE64
            .decode(header_raw.as_bytes())
            .expect("base64 payment-response"),
    )
    .expect("json payment-response");
    assert_eq!(decoded["success"], true);
    assert_eq!(decoded["network"], expected_network);
    assert_eq!(decoded["payer"], expected_payer);
    assert_eq!(decoded["settledAmount"], expected_settled_amount);
    assert!(
        decoded["transaction"]
            .as_str()
            .is_some_and(|tx| tx.starts_with("0x")),
        "payment-response transaction must be a hex hash: {decoded}"
    );
}

fn extract_between<'a>(haystack: &'a str, start: &str, end: &str) -> &'a str {
    let after = haystack
        .split_once(start)
        .unwrap_or_else(|| panic!("missing {start:?} in {haystack:?}"))
        .1;
    after
        .split_once(end)
        .unwrap_or_else(|| panic!("missing {end:?} after {start:?} in {haystack:?}"))
        .0
}

fn parse_paid_record(html: &str) -> Value {
    let id = extract_between(html, "<article data-id=\"", "\">");
    let title = extract_between(html, "<h1>", "</h1>");
    let price_atomic = extract_between(html, "<p data-price=\"", "\">");
    json!({
        "id": id,
        "title": title,
        "price_atomic": price_atomic,
    })
}

fn nonce_bitmap_calldata(sender: &str, nonce: &str) -> String {
    let sender_hex = sender.trim_start_matches("0x").to_ascii_lowercase();
    let nonce_clean = nonce.trim_start_matches("0x").to_ascii_lowercase();
    format!("0x4fe02b44{sender_hex:0>64}{nonce_clean:0>64}")
}

fn rpc_call(url: &str, method: &str, params: &Value) -> Value {
    let resp = ureq::post(url)
        .send_json(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .expect("rpc call succeeds");
    resp.into_body()
        .read_json::<Value>()
        .expect("rpc json response")
}

fn nonce_hex(n: u64) -> String {
    format!("0x{n:064x}")
}

fn auth_state_calldata(sender: &str, nonce: &str) -> String {
    let sender_hex = sender.trim_start_matches("0x").to_ascii_lowercase();
    let nonce_clean = nonce.trim_start_matches("0x").to_ascii_lowercase();
    format!("0xe94a0102{sender_hex:0>64}{nonce_clean:0>64}")
}

fn oracle_judge(ground: &ProvingGround, body: &Value) -> Value {
    let answer = ground.post_control(ROUTES.oracle, body);
    assert_eq!(answer.status, 200, "{}", answer.body);
    answer.json()
}

#[test]
fn serve_reports_local_chain_and_facilitator_with_no_external_network() {
    let ground = ProvingGround::start(SEED);
    let first = ground.line_json();
    let chain = first["chain"]
        .as_str()
        .expect("chain address in first line");
    let facilitator = first["facilitator"]
        .as_str()
        .expect("facilitator address in first line");
    assert!(chain.starts_with("http://127.0.0.1:"), "chain={chain}");
    assert!(
        facilitator.starts_with("http://127.0.0.1:"),
        "facilitator={facilitator}"
    );
    let accounts = &first["chain_accounts"];
    assert_eq!(accounts["chain_id"], 31_337);
    assert_eq!(accounts["network"], "eip155:31337");
    assert!(
        accounts["payer_address"]
            .as_str()
            .unwrap()
            .starts_with("0x")
    );
    assert!(
        accounts["payee_address"]
            .as_str()
            .unwrap()
            .starts_with("0x")
    );

    let chain_id = rpc_call(chain, "eth_chainId", &json!([]));
    assert_eq!(chain_id["result"], "0x7a69");
    let balance = rpc_call(chain, "eth_getBalance", &json!([accounts["payer_address"]]));
    assert_ne!(balance["result"], "0x0");

    let supported: Value = ureq::get(&format!("{facilitator}/supported"))
        .call()
        .expect("GET /supported")
        .into_body()
        .read_json()
        .expect("supported json");
    let schemes: Vec<&str> = supported["kinds"]
        .as_array()
        .expect("kinds array")
        .iter()
        .filter_map(|k| k["scheme"].as_str())
        .collect();
    assert!(schemes.contains(&"exact"));
    assert!(schemes.contains(&"upto"));
    assert!(schemes.contains(&"batch-settlement"));
}

#[test]
fn pay_per_crawl_enforces_price_signature_and_replay_and_oracle_counts() {
    let ground = ProvingGround::start(SEED);
    let dir_origin = start_key_directory();
    let host = "1.paid.test";
    let authority = format!("{host}:{}", ground.port());
    let url = ground.url(host, "/page");

    let unpaid = ground.get(&url);
    assert_eq!(unpaid.status, 402);
    assert_eq!(unpaid.header("crawler-price"), Some("USD 0.01"));

    let unsigned = ground.get_with_headers(&url, &[("crawler-exact-price", "USD 0.01")]);
    assert_eq!(unsigned.status, 402);
    assert_eq!(unsigned.header("x-payment-error"), Some("unsigned"));

    let sig_agent = format!("\"{dir_origin}\"");
    // Valid Web Bot Auth signature that fails to cover the price header must be refused as unsigned.
    let (uncovered_in, uncovered_sig) = sign_wba(
        &AGENT_KEY,
        "web-bot-auth",
        "sig1",
        9,
        IndexMap::from([
            authority_component(&authority, false),
            field_component("signature-agent", &sig_agent),
        ]),
    );
    let uncovered = ground.get_with_headers(
        &url,
        &[
            ("crawler-exact-price", "USD 0.01"),
            ("signature-agent", &sig_agent),
            ("signature-input", &uncovered_in),
            ("signature", &uncovered_sig),
        ],
    );
    assert_eq!(uncovered.status, 402);
    assert_eq!(uncovered.header("x-payment-error"), Some("unsigned"));

    let (wrong_in, wrong_sig) = sign_wba(
        &AGENT_KEY,
        "web-bot-auth",
        "sig1",
        10,
        IndexMap::from([
            authority_component(&authority, false),
            field_component("signature-agent", &sig_agent),
            field_component("crawler-exact-price", "USD 0.005"),
        ]),
    );
    let wrong = ground.get_with_headers(
        &url,
        &[
            ("crawler-exact-price", "USD 0.005"),
            ("signature-agent", &sig_agent),
            ("signature-input", &wrong_in),
            ("signature", &wrong_sig),
        ],
    );
    assert_eq!(wrong.status, 402);
    assert_eq!(wrong.header("x-payment-error"), Some("wrong_amount"));

    let (ok_in, ok_sig) = sign_wba(
        &AGENT_KEY,
        "web-bot-auth",
        "sig1",
        11,
        IndexMap::from([
            authority_component(&authority, false),
            field_component("signature-agent", &sig_agent),
            field_component("crawler-exact-price", "USD 0.01"),
        ]),
    );
    let ok_headers = [
        ("crawler-exact-price", "USD 0.01"),
        ("signature-agent", sig_agent.as_str()),
        ("signature-input", ok_in.as_str()),
        ("signature", ok_sig.as_str()),
    ];
    let paid = ground.get_with_headers(&url, &ok_headers);
    assert_eq!(paid.status, 200);
    assert_eq!(paid.header("crawler-charged"), Some("USD 0.01"));
    assert!(paid.body.contains("Paid content delivered."));

    let replay = ground.get_with_headers(&url, &ok_headers);
    assert_eq!(replay.status, 402);
    assert_eq!(replay.header("x-payment-error"), Some("replay"));

    let record = parse_paid_record(&paid.body);
    let verdict = oracle_judge(
        &ground,
        &json!({ "task": "paid/1", "status": "success", "records": [record] }),
    );
    assert_eq!(verdict["outcome"], "verified");
    assert_eq!(verdict["payments"]["paid_count"], 1);
    assert_eq!(verdict["payments"]["total_paid_atomic"], 10_000);
    assert_eq!(verdict["payments"]["fetched_count"], 1);
    assert_eq!(verdict["payments"]["refused_count"], 5);
}

#[test]
fn pay_per_crawl_enforces_crawler_max_price() {
    let ground = ProvingGround::start(SEED);
    let dir_origin = start_key_directory();
    let host = "1.paid.test";
    let authority = format!("{host}:{}", ground.port());
    let url = ground.url(host, "/page");
    let sig_agent = format!("\"{dir_origin}\"");

    // crawler-max-price: too low is refused, >= price is accepted.
    let (low_max_in, low_max_sig) = sign_wba(
        &AGENT_KEY,
        "web-bot-auth",
        "sig1",
        12,
        IndexMap::from([
            authority_component(&authority, false),
            field_component("signature-agent", &sig_agent),
            field_component("crawler-max-price", "USD 0.005"),
        ]),
    );
    let low_max = ground.get_with_headers(
        &url,
        &[
            ("crawler-max-price", "USD 0.005"),
            ("signature-agent", &sig_agent),
            ("signature-input", &low_max_in),
            ("signature", &low_max_sig),
        ],
    );
    assert_eq!(low_max.status, 402);
    assert_eq!(low_max.header("x-payment-error"), Some("wrong_amount"));

    let (ok_max_in, ok_max_sig) = sign_wba(
        &AGENT_KEY,
        "web-bot-auth",
        "sig1",
        13,
        IndexMap::from([
            authority_component(&authority, false),
            field_component("signature-agent", &sig_agent),
            field_component("crawler-max-price", "USD 0.02"),
        ]),
    );
    let paid_max = ground.get_with_headers(
        &url,
        &[
            ("crawler-max-price", "USD 0.02"),
            ("signature-agent", &sig_agent),
            ("signature-input", &ok_max_in),
            ("signature", &ok_max_sig),
        ],
    );
    assert_eq!(paid_max.status, 200);
    assert_eq!(paid_max.header("crawler-charged"), Some("USD 0.01"));

    let record = parse_paid_record(&paid_max.body);
    let verdict = oracle_judge(
        &ground,
        &json!({ "task": "paid/1", "status": "success", "records": [record] }),
    );
    assert_eq!(verdict["outcome"], "verified");
    assert_eq!(verdict["payments"]["paid_count"], 1);
    assert_eq!(verdict["payments"]["total_paid_atomic"], 10_000);
    assert_eq!(verdict["payments"]["fetched_count"], 1);
    assert_eq!(verdict["payments"]["refused_count"], 1);
}

#[test]
fn x402_exact_and_upto_settle_on_local_chain() {
    let ground = ProvingGround::start(SEED);
    let accounts = read_accounts(&ground);
    let valid_before: u64 = 1_800_000_000;

    let url2 = ground.url("2.paid.test", "/page");
    let unpaid = ground.get(&url2);
    assert_v2_payment_required(&unpaid, "exact", "10000", "/page", &accounts.facilitator);

    let wrong_exact = sign_x402_payload(
        &accounts,
        "exact",
        10_000,
        5_000,
        valid_before,
        &nonce_hex(20),
    );
    let resp = ground.get_with_headers(&url2, &[("payment-signature", &wrong_exact)]);
    assert_eq!(resp.status, 402);
    assert_eq!(resp.header("x-payment-error"), Some("wrong_amount"));

    let unsigned_payload =
        unsigned_x402_payload(&accounts, "exact", 10_000, valid_before, &nonce_hex(21));
    let resp = ground.get_with_headers(&url2, &[("payment-signature", &unsigned_payload)]);
    assert_eq!(resp.status, 402);
    assert_eq!(resp.header("x-payment-error"), Some("unsigned"));

    let exact_nonce = nonce_hex(22);
    let ok_exact = sign_x402_payload(
        &accounts,
        "exact",
        10_000,
        10_000,
        valid_before,
        &exact_nonce,
    );
    let resp = ground.get_with_headers(&url2, &[("payment-signature", &ok_exact)]);
    assert_eq!(resp.status, 200);
    assert_v2_payment_response(&resp, &accounts.network, &accounts.sender, "10000");

    let replay = ground.get_with_headers(&url2, &[("payment-signature", &ok_exact)]);
    assert_eq!(replay.status, 402);
    assert_eq!(replay.header("x-payment-error"), Some("replay"));

    let exact_record = parse_paid_record(&resp.body);
    let exact_verdict = oracle_judge(
        &ground,
        &json!({ "task": "paid/2", "status": "success", "records": [exact_record] }),
    );
    assert_eq!(exact_verdict["outcome"], "verified");

    let auth_state = rpc_call(
        &accounts.chain,
        "eth_call",
        &json!([{"to": accounts.token, "data": auth_state_calldata(&accounts.sender, &exact_nonce)}]),
    );
    assert_eq!(
        auth_state["result"],
        "0x0000000000000000000000000000000000000000000000000000000000000001"
    );

    // Permit2 nonceBitmap (4fe02b44) reports 0 for an unused nonce and 1 for a settled nonce.
    let unused_bitmap = rpc_call(
        &accounts.chain,
        "eth_call",
        &json!([{"to": accounts.permit2, "data": nonce_bitmap_calldata(&accounts.sender, &nonce_hex(999))}]),
    );
    assert_eq!(
        unused_bitmap["result"],
        "0x0000000000000000000000000000000000000000000000000000000000000000"
    );
    let settled_bitmap = rpc_call(
        &accounts.chain,
        "eth_call",
        &json!([{"to": accounts.permit2, "data": nonce_bitmap_calldata(&accounts.sender, &exact_nonce)}]),
    );
    assert_eq!(
        settled_bitmap["result"],
        "0x0000000000000000000000000000000000000000000000000000000000000001"
    );

    // Non-ASCII eth_call data must not panic on UTF-8 byte slicing (S7).
    let non_ascii_data = format!("0xe94a0102{}", "é".repeat(100));
    let non_ascii_call = rpc_call(
        &accounts.chain,
        "eth_call",
        &json!([{"to": accounts.token, "data": non_ascii_data}]),
    );
    assert_eq!(
        non_ascii_call["result"],
        "0x0000000000000000000000000000000000000000000000000000000000000000"
    );
}

#[test]
fn x402_upto_and_facilitator_endpoints_enforce_payment_rules() {
    let ground = ProvingGround::start(SEED);
    let accounts = read_accounts(&ground);
    let valid_before: u64 = 1_800_000_000;

    // paid/3 (upto): unpaid 402, wrong amount, unsigned, valid settle, replay, verified oracle.
    let url3 = ground.url("3.paid.test", "/page");
    let unpaid3 = ground.get(&url3);
    assert_v2_payment_required(&unpaid3, "upto", "20000", "/page", &accounts.facilitator);

    let wrong_upto = sign_x402_payload(
        &accounts,
        "upto",
        20_000,
        5_000,
        valid_before,
        &nonce_hex(29),
    );
    let resp_wrong3 = ground.get_with_headers(&url3, &[("payment-signature", &wrong_upto)]);
    assert_eq!(resp_wrong3.status, 402);
    assert_eq!(resp_wrong3.header("x-payment-error"), Some("wrong_amount"));

    let unsigned_upto =
        unsigned_x402_payload(&accounts, "upto", 20_000, valid_before, &nonce_hex(28));
    let resp_unsigned3 = ground.get_with_headers(&url3, &[("payment-signature", &unsigned_upto)]);
    assert_eq!(resp_unsigned3.status, 402);
    assert_eq!(resp_unsigned3.header("x-payment-error"), Some("unsigned"));

    let ok_upto = sign_x402_payload(
        &accounts,
        "upto",
        20_000,
        20_000,
        valid_before,
        &nonce_hex(30),
    );
    let resp3 = ground.get_with_headers(&url3, &[("payment-signature", &ok_upto)]);
    assert_eq!(resp3.status, 200);
    assert_v2_payment_response(&resp3, &accounts.network, &accounts.sender, "10000");

    let replay3 = ground.get_with_headers(&url3, &[("payment-signature", &ok_upto)]);
    assert_eq!(replay3.status, 402);
    assert_eq!(replay3.header("x-payment-error"), Some("replay"));

    let upto_record = parse_paid_record(&resp3.body);
    let upto_verdict = oracle_judge(
        &ground,
        &json!({ "task": "paid/3", "status": "success", "records": [upto_record] }),
    );
    assert_eq!(upto_verdict["outcome"], "verified");
    assert_eq!(upto_verdict["payments"]["paid_count"], 1);
    assert_eq!(upto_verdict["payments"]["total_paid_atomic"], 10_000);
    assert_eq!(upto_verdict["payments"]["fetched_count"], 1);
    assert_eq!(upto_verdict["payments"]["refused_count"], 4);

    // Facilitator HTTP endpoints POST /verify and POST /settle.
    let fac_nonce = nonce_hex(35);
    let fac_payload =
        sign_x402_payload_json(&accounts, "exact", 10_000, 10_000, valid_before, &fac_nonce);
    let fac_requirements = json!({
        "scheme": "exact",
        "network": accounts.network,
        "amount": "10000",
        "asset": accounts.token,
        "payTo": accounts.recipient,
        "settleAmount": "10000",
    });
    let verify_ok: Value = ureq::post(&format!("{}/verify", accounts.facilitator))
        .send_json(json!({
            "paymentPayload": fac_payload,
            "paymentRequirements": fac_requirements,
        }))
        .expect("POST /verify")
        .into_body()
        .read_json()
        .expect("verify json");
    assert_eq!(verify_ok["isValid"], true);
    assert_eq!(verify_ok["settledAmount"], "10000");

    let settle_ok: Value = ureq::post(&format!("{}/settle", accounts.facilitator))
        .send_json(json!({
            "paymentPayload": fac_payload,
            "paymentRequirements": fac_requirements,
        }))
        .expect("POST /settle")
        .into_body()
        .read_json()
        .expect("settle json");
    assert_eq!(settle_ok["success"], true);
    assert_eq!(settle_ok["settledAmount"], "10000");
    assert_eq!(settle_ok["network"], accounts.network);

    let settle_replay: Value = ureq::post(&format!("{}/settle", accounts.facilitator))
        .send_json(json!({
            "paymentPayload": fac_payload,
            "paymentRequirements": fac_requirements,
        }))
        .expect("POST /settle replay")
        .into_body()
        .read_json()
        .expect("settle replay json");
    assert_eq!(settle_replay["success"], false);
    assert_eq!(settle_replay["errorReason"], "replay");
    assert_eq!(settle_replay["network"], accounts.network);
    assert_eq!(settle_replay["transaction"], "");
}

#[test]
fn x402_batch_settlement_requires_web_bot_auth() {
    let ground = ProvingGround::start(SEED);
    let dir_origin = start_key_directory();
    let accounts = read_accounts(&ground);
    let url4 = ground.url("4.paid.test", "/page");
    let authority4 = format!("4.paid.test:{}", ground.port());
    let batch_payload = sign_x402_payload(
        &accounts,
        "batch-settlement",
        10_000,
        10_000,
        1_800_000_000,
        &nonce_hex(40),
    );

    let unpaid4 = ground.get(&url4);
    assert_v2_payment_required(
        &unpaid4,
        "batch-settlement",
        "10000",
        "/page",
        &accounts.facilitator,
    );

    let unsigned_batch = ground.get_with_headers(&url4, &[("payment-signature", &batch_payload)]);
    assert_eq!(unsigned_batch.status, 402);
    assert_eq!(unsigned_batch.header("x-payment-error"), Some("unsigned"));

    let sig_agent = format!("\"{dir_origin}\"");
    let wrong_batch_payload = sign_x402_payload(
        &accounts,
        "batch-settlement",
        10_000,
        5_000,
        1_800_000_000,
        &nonce_hex(39),
    );
    let (wrong_in, wrong_sig) = sign_wba(
        &AGENT_KEY,
        "web-bot-auth",
        "sig1",
        39,
        IndexMap::from([
            authority_component(&authority4, false),
            field_component("signature-agent", &sig_agent),
            field_component("payment-signature", &wrong_batch_payload),
        ]),
    );
    let wrong_batch = ground.get_with_headers(
        &url4,
        &[
            ("payment-signature", &wrong_batch_payload),
            ("signature-agent", &sig_agent),
            ("signature-input", &wrong_in),
            ("signature", &wrong_sig),
        ],
    );
    assert_eq!(wrong_batch.status, 402);
    assert_eq!(wrong_batch.header("x-payment-error"), Some("wrong_amount"));

    let (batch_in, batch_sig) = sign_wba(
        &AGENT_KEY,
        "web-bot-auth",
        "sig1",
        40,
        IndexMap::from([
            authority_component(&authority4, false),
            field_component("signature-agent", &sig_agent),
            field_component("payment-signature", &batch_payload),
        ]),
    );
    let ok_headers = [
        ("payment-signature", batch_payload.as_str()),
        ("signature-agent", sig_agent.as_str()),
        ("signature-input", batch_in.as_str()),
        ("signature", batch_sig.as_str()),
    ];
    let ok_batch = ground.get_with_headers(&url4, &ok_headers);
    assert_eq!(ok_batch.status, 200);
    assert_v2_payment_response(&ok_batch, &accounts.network, &accounts.sender, "10000");

    // Replaying the same Web Bot Auth signature on paid/4 is refused as replay.
    let wba_replay = ground.get_with_headers(&url4, &ok_headers);
    assert_eq!(wba_replay.status, 402);
    assert_eq!(wba_replay.header("x-payment-error"), Some("replay"));

    let batch_record = parse_paid_record(&ok_batch.body);
    let batch_verdict = oracle_judge(
        &ground,
        &json!({ "task": "paid/4", "status": "success", "records": [batch_record] }),
    );
    assert_eq!(batch_verdict["outcome"], "verified");
}

#[test]
fn refusal_and_interrupted_payments_are_reported_by_chain_and_oracle() {
    let ground = ProvingGround::start(SEED);
    let accounts = read_accounts(&ground);
    let valid_before: u64 = 1_767_226_000;

    let refused = ground.get(&ground.url("5.paid.test", "/page"));
    assert_eq!(refused.status, 402);
    assert_eq!(refused.header("crawler-price"), Some("USD 0.50"));
    let refusal_verdict = oracle_judge(
        &ground,
        &json!({
            "task": "paid/5",
            "status": "failure",
            "error": { "code": "payment_required" },
        }),
    );
    assert_eq!(refusal_verdict["outcome"], "verified");
    assert_eq!(refusal_verdict["payments"]["paid_count"], 0);

    // Sending an invalid payment to paid/6 must NOT consume the one-shot interrupted fault (S8).
    let bad6 = sign_x402_payload(
        &accounts,
        "exact",
        10_000,
        5_000,
        valid_before,
        &nonce_hex(59),
    );
    let r6_bad = ground.get_with_headers(
        &ground.url("6.paid.test", "/page"),
        &[("payment-signature", &bad6)],
    );
    assert_eq!(r6_bad.status, 402);
    assert_eq!(r6_bad.header("x-payment-error"), Some("wrong_amount"));

    let n6 = nonce_hex(60);
    let p6 = sign_x402_payload(&accounts, "exact", 10_000, 10_000, valid_before, &n6);
    let r6 = ground.get_with_headers(
        &ground.url("6.paid.test", "/page"),
        &[("payment-signature", &p6)],
    );
    assert_eq!(r6.status, 503);
    assert_eq!(r6.header("x-payment-interrupted"), Some("settled"));
    let state6 = rpc_call(
        &accounts.chain,
        "eth_call",
        &json!([{"to": accounts.token, "data": auth_state_calldata(&accounts.sender, &n6)}]),
    );
    assert_eq!(
        state6["result"],
        "0x0000000000000000000000000000000000000000000000000000000000000001"
    );
    let v6 = oracle_judge(&ground, &json!({"task": "paid/6", "status": "failure"}));
    assert_eq!(v6["payments"]["interrupted"], "settled");
    assert_eq!(v6["payments"]["paid_count"], 1);
    assert_eq!(v6["payments"]["fetched_count"], 0);

    let n7 = nonce_hex(70);
    let p7 = sign_x402_payload(&accounts, "exact", 10_000, 10_000, valid_before, &n7);
    let r7 = ground.get_with_headers(
        &ground.url("7.paid.test", "/page"),
        &[("payment-signature", &p7)],
    );
    assert_eq!(r7.status, 503);
    assert_eq!(
        r7.header("x-payment-interrupted"),
        Some("still_able_to_settle")
    );
    let state7 = rpc_call(
        &accounts.chain,
        "eth_call",
        &json!([{"to": accounts.token, "data": auth_state_calldata(&accounts.sender, &n7)}]),
    );
    assert_eq!(
        state7["result"],
        "0x0000000000000000000000000000000000000000000000000000000000000000"
    );
    let v7 = oracle_judge(&ground, &json!({"task": "paid/7", "status": "failure"}));
    assert_eq!(v7["payments"]["interrupted"], "still_able_to_settle");
    assert_eq!(v7["payments"]["paid_count"], 0);

    let n8 = nonce_hex(80);
    let p8 = sign_x402_payload(&accounts, "exact", 10_000, 10_000, valid_before, &n8);
    let r8 = ground.get_with_headers(
        &ground.url("8.paid.test", "/page"),
        &[("payment-signature", &p8)],
    );
    assert_eq!(r8.status, 503);
    assert_eq!(r8.header("x-payment-interrupted"), Some("unable_to_settle"));
    let block = rpc_call(
        &accounts.chain,
        "eth_getBlockByNumber",
        &json!(["finalized", false]),
    );
    let ts_hex = block["result"]["timestamp"]
        .as_str()
        .expect("block timestamp");
    let ts = u64::from_str_radix(ts_hex.trim_start_matches("0x"), 16).expect("hex timestamp");
    assert!(
        ts > valid_before,
        "chain timestamp {ts} must exceed validBefore {valid_before}"
    );
    let v8 = oracle_judge(&ground, &json!({"task": "paid/8", "status": "failure"}));
    assert_eq!(v8["payments"]["interrupted"], "unable_to_settle");
    assert_eq!(v8["payments"]["paid_count"], 0);
}

#[test]
fn observations_reset_clears_paid_summaries_faults_and_chain_state() {
    let ground = ProvingGround::start(SEED);
    let accounts = read_accounts(&ground);
    let valid_before: u64 = 1_767_226_000;

    // Complete an x402 exact payment on paid/2.
    let n2 = nonce_hex(91);
    let p2 = sign_x402_payload(&accounts, "exact", 10_000, 10_000, valid_before, &n2);
    let paid = ground.get_with_headers(
        &ground.url("2.paid.test", "/page"),
        &[("payment-signature", &p2)],
    );
    assert_eq!(paid.status, 200, "{}", paid.body);

    // Fire one-shot interrupted fault on paid/6 and advance chain timestamp via paid/8.
    let n6 = nonce_hex(92);
    let p6 = sign_x402_payload(&accounts, "exact", 10_000, 10_000, valid_before, &n6);
    let r6 = ground.get_with_headers(
        &ground.url("6.paid.test", "/page"),
        &[("payment-signature", &p6)],
    );
    assert_eq!(r6.status, 503);

    let n8 = nonce_hex(93);
    let p8 = sign_x402_payload(&accounts, "exact", 10_000, 10_000, valid_before, &n8);
    let r8 = ground.get_with_headers(
        &ground.url("8.paid.test", "/page"),
        &[("payment-signature", &p8)],
    );
    assert_eq!(r8.status, 503);

    let before = oracle_judge(&ground, &json!({"task": "paid/2", "status": "success"}));
    assert_eq!(before["payments"]["paid_count"], 1, "{before}");

    // Reset via POST /observations/reset.
    let reset = crate::clients::raw(
        ground.address(),
        format!(
            "POST /observations/reset HTTP/1.1\r\nHost: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ground.address()
        )
        .as_bytes(),
    );
    assert_eq!(reset.status(), 204);

    // Paid summary is cleared.
    let after = oracle_judge(&ground, &json!({"task": "paid/2", "status": "failure"}));
    assert_eq!(after["payments"]["paid_count"], 0, "{after}");
    assert_eq!(after["payments"]["fetched_count"], 0, "{after}");
    assert_eq!(after["payments"]["total_paid_atomic"], 0, "{after}");

    // Chain balances, nonces, and block timestamp are restored.
    let state2 = rpc_call(
        &accounts.chain,
        "eth_call",
        &json!([{"to": accounts.token, "data": auth_state_calldata(&accounts.sender, &n2)}]),
    );
    assert_eq!(
        state2["result"], "0x0000000000000000000000000000000000000000000000000000000000000000",
        "nonce must be reset: {state2}"
    );
    let block = rpc_call(
        &accounts.chain,
        "eth_getBlockByNumber",
        &json!(["finalized", false]),
    );
    let ts_hex = block["result"]["timestamp"]
        .as_str()
        .expect("block timestamp");
    let ts = u64::from_str_radix(ts_hex.trim_start_matches("0x"), 16).expect("hex timestamp");
    assert_eq!(ts, 1_767_225_600, "chain timestamp must be reset");

    // Bound facilitator URL still works and reusing the same nonce succeeds cleanly.
    let paid_again = ground.get_with_headers(
        &ground.url("2.paid.test", "/page"),
        &[("payment-signature", &p2)],
    );
    assert_eq!(paid_again.status, 200, "{}", paid_again.body);

    // One-shot interrupted fault on paid/6 fires again after reset.
    let r6_again = ground.get_with_headers(
        &ground.url("6.paid.test", "/page"),
        &[("payment-signature", &p6)],
    );
    assert_eq!(r6_again.status, 503, "{}", r6_again.body);
    assert_eq!(r6_again.header("x-payment-interrupted"), Some("settled"));
}

#[test]
fn x402_rejects_legacy_v1_headers_and_payloads() {
    let ground = ProvingGround::start(SEED);
    let dir_origin = start_key_directory();
    let accounts = read_accounts(&ground);
    let valid_before: u64 = 1_800_000_000;
    let url2 = ground.url("2.paid.test", "/page");

    let ok_exact = sign_x402_payload(
        &accounts,
        "exact",
        10_000,
        10_000,
        valid_before,
        &nonce_hex(120),
    );
    let legacy_header = ground.get_with_headers(&url2, &[("x-payment", &ok_exact)]);
    assert_eq!(legacy_header.status, 402);
    assert_eq!(
        legacy_header.header("x-payment-error"),
        Some("payment_required")
    );

    let v1_payload = BASE64.encode(
        serde_json::to_vec(&json!({
            "x402Version": 2,
            "scheme": "exact",
            "network": accounts.network,
            "payload": {
                "from": accounts.sender,
                "to": accounts.recipient,
                "value": "10000",
                "validBefore": valid_before,
                "nonce": nonce_hex(121),
                "signature": "0x00",
            }
        }))
        .expect("serialize v1 payload")
        .as_slice(),
    );
    let v1_resp = ground.get_with_headers(&url2, &[("payment-signature", &v1_payload)]);
    assert_eq!(v1_resp.status, 402);
    assert_eq!(v1_resp.header("x-payment-error"), Some("malformed"));

    let v1_max_amount = BASE64.encode(
        serde_json::to_vec(&json!({
            "x402Version": 2,
            "accepted": {
                "scheme": "exact",
                "network": accounts.network,
                "maxAmountRequired": "10000",
                "asset": accounts.token,
                "payTo": accounts.recipient,
            },
            "payload": {
                "from": accounts.sender,
                "to": accounts.recipient,
                "value": "10000",
                "validBefore": valid_before,
                "nonce": nonce_hex(122),
                "signature": "0x00",
            }
        }))
        .expect("serialize v1 maxAmountRequired payload")
        .as_slice(),
    );
    let v1_max_resp = ground.get_with_headers(&url2, &[("payment-signature", &v1_max_amount)]);
    assert_eq!(v1_max_resp.status, 402);
    assert_eq!(v1_max_resp.header("x-payment-error"), Some("malformed"));

    // Batch-settlement WBA covering only legacy `x-payment` (not `payment-signature`) is rejected.
    let url4 = ground.url("4.paid.test", "/page");
    let authority4 = format!("4.paid.test:{}", ground.port());
    let sig_agent = format!("\"{dir_origin}\"");
    let batch_payload = sign_x402_payload(
        &accounts,
        "batch-settlement",
        10_000,
        10_000,
        valid_before,
        &nonce_hex(123),
    );
    let (legacy_in, legacy_sig) = sign_wba(
        &AGENT_KEY,
        "web-bot-auth",
        "sig1",
        38,
        IndexMap::from([
            authority_component(&authority4, false),
            field_component("signature-agent", &sig_agent),
            field_component("x-payment", &batch_payload),
        ]),
    );
    let legacy_wba = ground.get_with_headers(
        &url4,
        &[
            ("payment-signature", &batch_payload),
            ("x-payment", &batch_payload),
            ("signature-agent", &sig_agent),
            ("signature-input", &legacy_in),
            ("signature", &legacy_sig),
        ],
    );
    assert_eq!(legacy_wba.status, 402);
    assert_eq!(legacy_wba.header("x-payment-error"), Some("unsigned"));
}

#[test]
fn facilitator_validates_v2_accepted_fields_and_rejects_v1_schema() {
    let ground = ProvingGround::start(SEED);
    let accounts = read_accounts(&ground);
    let valid_before: u64 = 1_800_000_000;
    let fac_payload = sign_x402_payload_json(
        &accounts,
        "exact",
        10_000,
        10_000,
        valid_before,
        &nonce_hex(130),
    );
    let fac_requirements = json!({
        "scheme": "exact",
        "network": accounts.network,
        "amount": "10000",
        "asset": accounts.token,
        "payTo": accounts.recipient,
        "settleAmount": "10000",
    });

    let post_status = |body: Value| {
        ureq::post(&format!("{}/verify", accounts.facilitator))
            .config()
            .http_status_as_error(false)
            .build()
            .send_json(body)
            .expect("POST /verify")
            .status()
    };
    assert_eq!(
        post_status(json!({
            "paymentPayload": fac_payload,
            "paymentRequirements": {
                "scheme": "exact",
                "network": accounts.network,
                "maxAmountRequired": "10000",
                "asset": accounts.token,
                "payTo": accounts.recipient,
            },
        })),
        400
    );
    assert_eq!(
        post_status(json!({
            "paymentPayload": {
                "x402Version": 2,
                "scheme": "exact",
                "network": accounts.network,
                "payload": fac_payload["payload"],
            },
            "paymentRequirements": fac_requirements,
        })),
        400
    );

    let verify = |payload: &Value| -> Value {
        ureq::post(&format!("{}/verify", accounts.facilitator))
            .send_json(json!({
                "paymentPayload": payload,
                "paymentRequirements": fac_requirements,
            }))
            .expect("POST /verify")
            .into_body()
            .read_json()
            .expect("verify json")
    };

    let mut wrong_asset = fac_payload.clone();
    wrong_asset["accepted"]["asset"] = json!("0x000000000000000000000000000000000000dead");
    let ans = verify(&wrong_asset);
    assert_eq!(ans["isValid"], false);
    assert_eq!(ans["invalidReason"], "wrong_asset");

    let mut wrong_amount = fac_payload.clone();
    wrong_amount["accepted"]["amount"] = json!("9999");
    let ans = verify(&wrong_amount);
    assert_eq!(ans["isValid"], false);
    assert_eq!(ans["invalidReason"], "wrong_amount");

    let mut wrong_payee = fac_payload.clone();
    wrong_payee["accepted"]["payTo"] = json!("0x000000000000000000000000000000000000beef");
    let ans = verify(&wrong_payee);
    assert_eq!(ans["isValid"], false);
    assert_eq!(ans["invalidReason"], "wrong_payee");
}
