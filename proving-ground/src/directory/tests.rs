//! Unit tests for directory proof verification, RFC 9530 `Content-Digest`
//! multi-header / last-key-wins handling, and strict RFC 9651 `Signature-Agent`
//! parsing (#4609, #4611).

use std::fmt::Write as _;

use data_encoding::{BASE64, BASE64URL_NOPAD};
use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::json;
use sfv::FieldType as _;
use sha2::{Digest as _, Sha256};
use time::UtcDateTime;
use web_bot_auth::keyring::{JSONWebKeySet, KeyRing, Thumbprintable};

use super::{
    Incoming, Response, covered_signature_agent_key, parse_request_verifier, parse_signature_agent,
    prove, verify_content_digest,
};

const KEY_A: [u8; 32] = [0x11; 32];
const KEY_B: [u8; 32] = [0x22; 32];

fn jwk_and_kid(secret: &[u8; 32]) -> (Thumbprintable, String) {
    let public = SigningKey::from_bytes(secret).verifying_key().to_bytes();
    let jwk = Thumbprintable::OKP {
        crv: "Ed25519".to_owned(),
        x: BASE64URL_NOPAD.encode(&public),
    };
    let kid = jwk.b64_thumbprint();
    (jwk, kid)
}

fn keyring_of(secrets: &[[u8; 32]]) -> (KeyRing, Vec<String>, Vec<u8>) {
    let mut keys = Vec::new();
    let mut kids = Vec::new();
    let mut keyring = KeyRing::default();
    for secret in secrets {
        let (jwk, kid) = jwk_and_kid(secret);
        let mut val = serde_json::to_value(&jwk).unwrap();
        val["kid"] = json!(kid);
        keys.push(val);
        kids.push(kid);
    }
    let body = json!({ "keys": keys }).to_string().into_bytes();
    let jwks: JSONWebKeySet = serde_json::from_slice(&body).unwrap();
    keyring.import_jwks(jwks);
    (keyring, kids, body)
}

fn sha256_digest_member(body: &[u8]) -> String {
    format!("sha-256=:{}:", BASE64.encode(&Sha256::digest(body)))
}

/// Builds a manually parameterized directory signature over `(@authority;req "content-digest")`
/// so tests can construct expired, future-dated, or timeless directory proofs.
fn sign_directory_raw(
    secret: &[u8; 32],
    label: &str,
    authority: &str,
    content_digest: &str,
    created: Option<i64>,
    expires: Option<i64>,
) -> (String, String) {
    let (_, kid) = jwk_and_kid(secret);
    let mut params = format!(r#"("@authority";req "content-digest");keyid="{kid}";alg="ed25519""#);
    if let Some(created) = created {
        let _ = write!(params, ";created={created}");
    }
    if let Some(expires) = expires {
        let _ = write!(params, ";expires={expires}");
    }
    params.push_str(r#";tag="http-message-signatures-directory""#);
    let base = format!(
        "\"@authority\";req: {authority}\n\"content-digest\": {content_digest}\n\"@signature-params\": {params}"
    );
    let sig_bytes = SigningKey::from_bytes(secret)
        .sign(base.as_bytes())
        .to_bytes()
        .to_vec();
    let sig_sfv = sfv::Item {
        bare_item: sfv::BareItem::ByteSequence(sig_bytes),
        params: sfv::Parameters::new(),
    }
    .serialize();
    (format!("{label}={params}"), format!("{label}={sig_sfv}"))
}

#[test]
fn directory_proof_rejects_expired_future_and_timeless_signatures() {
    let (keyring, kids, body) = keyring_of(&[KEY_A]);
    let authority = "127.0.0.1:8080";
    let digest = sha256_digest_member(&body);
    let now = UtcDateTime::now().unix_timestamp();

    // Valid window verifies.
    let (sig_in, sig) = sign_directory_raw(
        &KEY_A,
        "sig1",
        authority,
        &digest,
        Some(now - 5),
        Some(now + 60),
    );
    let valid_resp = Response {
        status: 200,
        headers: vec![
            ("content-digest".to_owned(), digest.clone()),
            ("signature-input".to_owned(), sig_in),
            ("signature".to_owned(), sig),
        ],
        body: body.clone(),
    };
    assert_eq!(
        prove(&valid_resp, authority, &keyring),
        vec![kids[0].clone()]
    );

    // Expired (`expires=1`), far-future (`created=9999999999`), missing `created`, missing
    // `expires`, and completely timeless directory proofs must all be rejected.
    let invalid_windows = [
        ("expired", Some(1), Some(1)),
        ("future", Some(9_999_999_999), Some(9_999_999_999 + 60)),
        ("timeless", None, None),
        ("missing_expires", Some(now - 5), None),
        ("missing_created", None, Some(now + 60)),
    ];
    for (label, created, expires) in invalid_windows {
        let (sig_in, sig) =
            sign_directory_raw(&KEY_A, "sig1", authority, &digest, created, expires);
        let resp = Response {
            status: 200,
            headers: vec![
                ("content-digest".to_owned(), digest.clone()),
                ("signature-input".to_owned(), sig_in),
                ("signature".to_owned(), sig),
            ],
            body: body.clone(),
        };
        assert!(
            prove(&resp, authority, &keyring).is_empty(),
            "{label} directory proof must not verify"
        );
    }
}

#[test]
fn content_digest_enforces_rfc9651_last_key_wins_and_combines_multiple_headers() {
    let body = br#"{"keys":[]}"#.to_vec();
    let real = sha256_digest_member(&body);
    let wrong = sha256_digest_member(b"tampered");
    let sha512 = format!("sha-512=:{}:", BASE64.encode(&[0x55_u8; 64]));

    // Duplicate `sha-256` in one header: last key is wrong -> must reject.
    let dup_wrong_single = Response {
        status: 200,
        headers: vec![("content-digest".to_owned(), format!("{real}, {wrong}"))],
        body: body.clone(),
    };
    assert!(verify_content_digest(&dup_wrong_single).is_err());

    // Duplicate `sha-256` across two headers: second header is wrong -> must reject.
    let dup_wrong_multi = Response {
        status: 200,
        headers: vec![
            ("content-digest".to_owned(), real.clone()),
            ("content-digest".to_owned(), wrong.clone()),
        ],
        body: body.clone(),
    };
    assert!(verify_content_digest(&dup_wrong_multi).is_err());

    // Duplicate `sha-256`: last key is right -> accepted.
    let dup_right = Response {
        status: 200,
        headers: vec![("content-digest".to_owned(), format!("{wrong}, {real}"))],
        body: body.clone(),
    };
    assert!(verify_content_digest(&dup_right).is_ok());

    // Multi-header `sha-512` followed by `sha-256` -> accepted.
    let multi_alg = Response {
        status: 200,
        headers: vec![
            ("content-digest".to_owned(), sha512),
            ("content-digest".to_owned(), real),
        ],
        body,
    };
    assert!(verify_content_digest(&multi_alg).is_ok());
}

#[test]
fn prove_discovers_signatures_across_multiple_signature_input_and_signature_headers() {
    let (keyring, kids, body) = keyring_of(&[KEY_A, KEY_B]);
    let authority = "127.0.0.1:8080";
    let digest = sha256_digest_member(&body);
    let now = UtcDateTime::now().unix_timestamp();

    let (sig1_in, sig1) = sign_directory_raw(
        &KEY_A,
        "sig1",
        authority,
        &digest,
        Some(now - 5),
        Some(now + 60),
    );
    let (sig2_in, sig2) = sign_directory_raw(
        &KEY_B,
        "sig2",
        authority,
        &digest,
        Some(now - 5),
        Some(now + 60),
    );
    let resp = Response {
        status: 200,
        headers: vec![
            ("content-digest".to_owned(), digest),
            ("signature-input".to_owned(), sig1_in),
            ("signature-input".to_owned(), sig2_in),
            ("signature".to_owned(), sig1),
            ("signature".to_owned(), sig2),
        ],
        body,
    };

    let proven = prove(&resp, authority, &keyring);
    assert_eq!(proven, kids);
}

#[test]
fn parse_signature_agent_enforces_strict_rfc9651_semantics() {
    // Unknown or malformed parameters in sf-dictionary mode must be rejected.
    assert!(
        parse_signature_agent(&[r#"sig1="http://127.0.0.1:8080";unknown=1"#], Some("sig1"))
            .is_err()
    );
    assert!(
        parse_signature_agent(&[r#"sig1="http://127.0.0.1:8080";unknown"#], Some("sig1")).is_err()
    );
    assert!(parse_signature_agent(&[r#"sig1="http://127.0.0.1:8080";!!!"#], Some("sig1")).is_err());
    // Later invalid member overwrites earlier valid member (must not revive).
    assert!(
        parse_signature_agent(
            &[
                r#"sig1="http://127.0.0.1:8080""#,
                r#"sig1="http://127.0.0.1:9090";unknown=1"#,
            ],
            Some("sig1"),
        )
        .is_err()
    );

    // Valid bare-key boolean members in sf-dictionary mode must be allowed.
    assert_eq!(
        parse_signature_agent(&[r#"other, sig1="http://127.0.0.1:8080""#], Some("sig1")),
        Ok("http://127.0.0.1:8080".to_owned())
    );

    // sf-string mode must validate ALL headers (never ignore headers[1..]) and reject params.
    assert!(
        parse_signature_agent(&[r#""http://127.0.0.1:8080""#, r#""unterminated"#], None).is_err()
    );
    assert!(parse_signature_agent(&[r#""http://127.0.0.1:8080";unknown=1"#], None).is_err());
    assert!(parse_signature_agent(&[r#""http://127.0.0.1:8080";!!!"#], None).is_err());

    // Valid sf-string passes.
    assert_eq!(
        parse_signature_agent(&[r#""http://127.0.0.1:8080""#], None),
        Ok("http://127.0.0.1:8080".to_owned())
    );
}

#[test]
fn covered_signature_agent_key_ignores_components_with_disallowed_parameters() {
    let now = UtcDateTime::now().unix_timestamp();
    let (_, kid) = jwk_and_kid(&KEY_A);
    let dummy_sig = format!("sig1=:{}:", BASE64.encode(&[0_u8; 64]));

    // `("signature-agent";req;key="sig1" "signature-agent")`: `;req` is disallowed, so
    // `covered_signature_agent_key` must NOT extract `"sig1"` from it.
    let headers = vec![
        (
            "signature-agent".to_owned(),
            r#"sig1="http://127.0.0.1:8080""#.to_owned(),
        ),
        (
            "signature-input".to_owned(),
            format!(
                r#"sig1=("@authority" "signature-agent";req;key="sig1" "signature-agent");created={now};expires={};keyid="{kid}";tag="web-bot-auth""#,
                now + 60
            ),
        ),
        ("signature".to_owned(), dummy_sig.clone()),
    ];
    let msg = Incoming {
        authority: "1.identity.test:8443",
        method: "GET",
        target: "/catalog/1",
        headers: &headers,
    };
    let verifier = parse_request_verifier(&msg, true).expect("parses via second bare component");
    assert_eq!(covered_signature_agent_key(&verifier.parsed.base), None);

    // `("signature-agent";tr;key="other" "signature-agent";key="sig1")`: skips `;tr`, picks `sig1`.
    let headers2 = vec![
        (
            "signature-agent".to_owned(),
            r#"other="http://127.0.0.1:9999", sig1="http://127.0.0.1:8080""#.to_owned(),
        ),
        (
            "signature-input".to_owned(),
            format!(
                r#"sig1=("@authority" "signature-agent";tr;key="other" "signature-agent";key="sig1");created={now};expires={};keyid="{kid}";tag="web-bot-auth""#,
                now + 60
            ),
        ),
        ("signature".to_owned(), dummy_sig),
    ];
    let msg2 = Incoming {
        authority: "1.identity.test:8443",
        method: "GET",
        target: "/catalog/1",
        headers: &headers2,
    };
    let verifier2 = parse_request_verifier(&msg2, true).expect("parses via second keyed component");
    assert_eq!(
        covered_signature_agent_key(&verifier2.parsed.base),
        Some("sig1")
    );
}
