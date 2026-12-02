#![expect(
    clippy::disallowed_methods,
    reason = "unit tests write sidecar fixtures and run async tests"
)]

use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::plugin::index::{
    ProvenanceAttestation, ProvenanceStatement, SignerIdentity,
};
use goodfetch_protocol::plugin::net::PLUGIN_FETCH_FAILED;
use rstest::rstest;
use serde_json::{Value, json};

use super::{call_back_line, resolve_windows_broker_attestation, served};
use crate::call_error::CallError;
use crate::framing::{self, Incoming};
use crate::tasks::{BlockingPolicy, TaskOwner};

/// The call `line` holds, a request the Plugin sends.
fn call_in(line: &Value) -> framing::Call {
    match framing::decode(line.to_string().into_bytes()) {
        Ok(Incoming::Request { call, .. }) => call,
        other => panic!("{line} is no request: {other:?}"),
    }
}

/// What the line answering the call back `call-back-1` holds.
fn answer_in(line: &[u8]) -> Value {
    let answer: Value = serde_json::from_slice(line).unwrap();
    assert_eq!(answer["id"], json!("call-back-1"), "{answer}");
    answer
}

#[rstest]
#[case::a_method_it_does_not_serve(json!({ "method": "net.resolve", "params": {} }), "method_not_found")]
#[case::no_params(json!({ "method": "net.fetch" }), "invalid_params")]
#[case::params_that_are_not_its(json!({ "method": "net.fetch", "params": { "call_id": 1 } }), "invalid_params")]
fn a_call_back_the_engine_cannot_serve_is_refused_by_its_protocol_failure(
    #[case] mut request: Value,
    #[case] code: &str,
) {
    request["jsonrpc"] = json!("2.0");
    request["id"] = json!("call-back-1");

    let error = served(&call_in(&request)).unwrap_err();

    assert_eq!(error.code(), code);
}

#[test]
fn a_net_fetch_is_served_with_the_call_it_names() {
    let request = json!({
        "jsonrpc": "2.0",
        "id": "call-back-1",
        "method": "net.fetch",
        "params": { "call_id": 7, "method": "GET", "url": "https://example.com/" },
    });

    let params = served(&call_in(&request)).unwrap();

    assert_eq!(params.call_id, RequestId::Number(7));
}

#[test]
fn a_call_back_cancelled_before_its_answer_is_answered_call_cancelled() {
    let line = call_back_line(RequestId::Text("call-back-1".into()), None);

    assert_eq!(
        answer_in(&line)["error"]["data"]["code"],
        json!("call_cancelled")
    );
}

#[test]
fn a_call_back_that_failed_is_answered_with_its_error() {
    let failed = CallError::new(&PLUGIN_FETCH_FAILED, "no response", &());

    let line = call_back_line(RequestId::Text("call-back-1".into()), Some(Err(failed)));

    assert_eq!(
        answer_in(&line)["error"]["data"]["code"],
        json!("plugin_fetch_failed")
    );
}

fn sample_attestation(digest: &str) -> ProvenanceAttestation {
    ProvenanceAttestation {
        statement: ProvenanceStatement {
            subject_digest: digest.to_owned(),
            signer: SignerIdentity {
                issuer: "https://token.actions.githubusercontent.com".to_owned(),
                workflow: "release.yml".to_owned(),
                repository: "github.com/goodfetch/goodfetch".to_owned(),
            },
        },
        key_id: "key-1".to_owned(),
        signature: "c2ln".to_owned(),
    }
}

#[tokio::test]
async fn windows_broker_attestation_prefers_explicit_config_then_sidecar_and_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let launcher = dir.path().join("goodfetch-collie.exe");
    let sidecar = dir.path().join("goodfetch-collie.exe.attestation.json");
    let owner = TaskOwner::root(BlockingPolicy::Inline);

    // Fails closed when neither explicit config nor sidecar exists.
    assert_eq!(
        resolve_windows_broker_attestation(None, &launcher, &owner).await,
        None
    );

    // Reads `<launcher>.attestation.json` when no explicit config is supplied.
    let from_sidecar = sample_attestation("sha256:sidecar");
    std::fs::write(&sidecar, serde_json::to_vec(&from_sidecar).unwrap()).unwrap();
    assert_eq!(
        resolve_windows_broker_attestation(None, &launcher, &owner).await,
        Some(from_sidecar.clone())
    );

    // Explicit typed attestation overrides the sidecar file.
    let explicit = sample_attestation("sha256:explicit");
    assert_eq!(
        resolve_windows_broker_attestation(Some(&explicit), &launcher, &owner).await,
        Some(explicit)
    );

    // Malformed sidecar fails closed to `None`.
    std::fs::write(&sidecar, b"{not valid json").unwrap();
    assert_eq!(
        resolve_windows_broker_attestation(None, &launcher, &owner).await,
        None
    );
}
