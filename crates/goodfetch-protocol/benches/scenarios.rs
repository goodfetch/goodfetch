//! Deterministic benchmark scenarios for `goodfetch-protocol` (ADR 0071):
//! JSON-RPC envelope serialization/deserialization, Secret reference parsing,
//! and typed identifier/version validation.

use goodfetch_protocol::connection::{HelloParams, ProductVersion, Surface};
use goodfetch_protocol::jsonrpc::{Request, Response};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::secret_reference::SecretReference;

const REQUEST_SAMPLES: [&str; 4] = [
    r#"{"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol_version":{"major":0,"minor":1},"surface":"rust","product_version":"0.1.0","needs":"collie"}}"#,
    r#"{"jsonrpc":"2.0","id":2,"method":"run.start","params":{"run_id":"run_01jdq8x2y50000000000000000","settings":{"egress":{"private_ranges":["127.0.0.1/32"]}}}}"#,
    r#"{"jsonrpc":"2.0","id":3,"method":"page.goto","params":{"page_id":"page_01jdq8x2y50000000000000000","url":"https://example.com/bench"}}"#,
    r##"{"jsonrpc":"2.0","id":4,"method":"locator.click","params":{"locator":{"page_id":"page_01jdq8x2y50000000000000000","selector":"#submit-btn"}}}"##,
];

const RESPONSE_SAMPLES: [&str; 3] = [
    r#"{"jsonrpc":"2.0","id":1,"result":{"protocol_version":{"major":0,"minor":1},"product":"collie"}}"#,
    r#"{"jsonrpc":"2.0","id":2,"result":{"page_id":"page_01jdq8x2y50000000000000000","session_id":"sess_01jdq8x2y50000000000000000"}}"#,
    r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32006,"message":"navigation failed","data":{"code":"navigation_failed","retryable":true}}}"#,
];

const SECRET_REFS: [&str; 10] = [
    "env:SHOP_API_TOKEN",
    "keychain:goodfetch/shop-login",
    "secretfile:/etc/goodfetch/secrets.age#api_key",
    "op://vault-prod/shop-account/password",
    "bw:shop-login/password",
    "vault:secret/prod/shop#token",
    "aws-sm:prod/shop-api#secret_key",
    "gcp-sm:my-project/shop-secret/latest",
    "azure-kv:prod-vault/shop-token",
    "caller:checkout-session",
];

pub(crate) fn jsonrpc_round_trips(repeats: usize) -> usize {
    let mut bytes = 0usize;
    for idx in 0..repeats {
        let req_raw = REQUEST_SAMPLES[idx % REQUEST_SAMPLES.len()];
        let req: Request =
            serde_json::from_str(req_raw).expect("invariant: valid JSON-RPC request");
        bytes += serde_json::to_vec(&req)
            .expect("invariant: Request serializes")
            .len();

        let resp_raw = RESPONSE_SAMPLES[idx % RESPONSE_SAMPLES.len()];
        let resp: Response =
            serde_json::from_str(resp_raw).expect("invariant: valid JSON-RPC response");
        bytes += serde_json::to_vec(&resp)
            .expect("invariant: Response serializes")
            .len();
    }
    assert!(bytes > 0, "JSON-RPC round trips must emit bytes");
    bytes
}

pub(crate) fn parse_contracts(repeats: usize) -> usize {
    let mut checksum = 0usize;
    let version = ProductVersion::parse("0.1.0").expect("invariant: valid ProductVersion");
    for idx in 0..repeats {
        let raw = SECRET_REFS[idx % SECRET_REFS.len()];
        let parsed = SecretReference::parse(raw).expect("invariant: valid SecretReference");
        checksum += parsed.as_str().len();

        let run_id =
            RunId::parse("run_01jdq8x2y50000000000000000").expect("invariant: valid RunId");
        checksum += run_id.as_str().len();

        let hello = HelloParams::new(Surface::Rust, version.clone());
        checksum += usize::from(hello.protocol_version.minor);
    }
    assert!(checksum > 0, "contract parsers must validate inputs");
    checksum
}
