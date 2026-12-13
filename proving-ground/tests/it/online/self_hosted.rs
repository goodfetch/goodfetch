//! Hermetic integration tests for the $0 self-hosted Rung 2 anti-bot stack
//! (Spec #4628: #4637–#4640): ALTCHA v3.8.0 (Protocol v2 Argon2id/PBKDF2-SHA256
//! and HIS v2), Cap 0.1.65, Anubis v1.29.0 (Ed25519 + metarefresh/preact), and
//! isolated edge/WAF/labyrinth/tarpit/AppSec services.

use argon2::{
    Algorithm as Argon2Algorithm, Argon2, Params as Argon2Params, Version as Argon2Version,
};
use data_encoding::{BASE64, BASE64URL_NOPAD, HEXLOWER};
use ed25519_dalek::{Signer as _, SigningKey};
use pbkdf2::pbkdf2_hmac;
use rstest::rstest;
use serde_json::{Value, json};
use sha2::Sha256;

use goodfetch_test_support::TestEnv;

use super::{
    EDGE_HEADER, HOST, StandIn, challenge_tasks, hmac_sha256_hex, jwt, online, online_arguments,
    refused, reset_observations, submission_with_trial, unix_seconds, verdicts,
};
use crate::proving_ground::{ProvingGround, submission};

/// Computes canonical JSON matching RFC 8785 for ALTCHA v2 / HIS v2 HMAC signatures.
fn canonical_json(value: &Value) -> String {
    serde_json_canonicalizer::to_string(value).expect("value canonicalizes to JSON")
}

/// Solves an ALTCHA Protocol v2 `PBKDF2/SHA-256` challenge using real PBKDF2-HMAC-SHA256.
fn solve_altcha_v2_pbkdf2(challenge: &Value) -> (u64, String) {
    let params = &challenge["parameters"];
    let nonce = params["nonce"].as_str().expect("nonce");
    let salt = params["salt"].as_str().expect("salt");
    let cost = u32::try_from(params["cost"].as_u64().expect("cost")).expect("u32 cost");
    let key_len = usize::try_from(params["keyLength"].as_u64().expect("keyLength")).expect("usize");
    let prefix = params["keyPrefix"].as_str().expect("keyPrefix");
    let mut dk = vec![0_u8; key_len];
    for counter in 0_u64..100_000 {
        let password = format!("{nonce}{counter}");
        pbkdf2_hmac::<Sha256>(password.as_bytes(), salt.as_bytes(), cost, &mut dk);
        let hex = HEXLOWER.encode(&dk);
        if hex.starts_with(prefix) {
            return (counter, hex);
        }
    }
    panic!("PBKDF2 challenge had no solution within 100k iterations");
}

/// Solves an ALTCHA Protocol v2 `ARGON2ID` challenge using real Argon2id.
fn solve_altcha_v2_argon2id(challenge: &Value) -> (u64, String) {
    let params = &challenge["parameters"];
    let nonce = params["nonce"].as_str().expect("nonce");
    let salt = params["salt"].as_str().expect("salt");
    let cost = u32::try_from(params["cost"].as_u64().expect("cost")).expect("u32 cost");
    let mem = u32::try_from(params["memoryCost"].as_u64().expect("memoryCost")).expect("u32 mem");
    let lanes = u32::try_from(params["parallelism"].as_u64().expect("parallelism")).expect("u32");
    let key_len = usize::try_from(params["keyLength"].as_u64().expect("keyLength")).expect("usize");
    let prefix = params["keyPrefix"].as_str().expect("keyPrefix");
    let argon_params = Argon2Params::new(mem, cost, lanes, Some(key_len)).expect("valid params");
    let argon2 = Argon2::new(
        Argon2Algorithm::Argon2id,
        Argon2Version::V0x13,
        argon_params,
    );
    let mut dk = vec![0_u8; key_len];
    for counter in 0_u64..10_000 {
        let password = format!("{nonce}{counter}");
        argon2
            .hash_password_into(password.as_bytes(), salt.as_bytes(), &mut dk)
            .expect("argon2 hash");
        let hex = HEXLOWER.encode(&dk);
        if hex.starts_with(prefix) {
            return (counter, hex);
        }
    }
    panic!("Argon2id challenge had no solution within 10k iterations");
}

fn encode_altcha_v2_payload(challenge: &Value, counter: u64, derived_key: &str) -> String {
    let payload = json!({
        "challenge": challenge,
        "solution": {
            "counter": counter,
            "derivedKey": derived_key,
            "time": 12.5,
        }
    });
    BASE64.encode(payload.to_string().as_bytes())
}

fn ed25519_jwt(signing_key: &SigningKey, algorithm: &str, claims: &Value) -> String {
    let header = BASE64URL_NOPAD.encode(
        json!({ "alg": algorithm, "typ": "JWT" })
            .to_string()
            .as_bytes(),
    );
    let payload = BASE64URL_NOPAD.encode(claims.to_string().as_bytes());
    let message = format!("{header}.{payload}");
    let signature = signing_key.sign(message.as_bytes());
    let sig_b64 = BASE64URL_NOPAD.encode(&signature.to_bytes());
    format!("{message}.{sig_b64}")
}

#[test]
fn altcha_v3_serves_3_8_0_widget_and_verifies_pbkdf2_protocol_v2() {
    let env = TestEnv::new();
    let config = r#"
[altcha]
secret_env = "ALTCHA_KEY"
algorithm = "PBKDF2/SHA-256"
cost = 100
key_prefix = "0"
"#;
    let proving_ground = online(&env, config, ("ALTCHA_KEY", "altcha-v2-key"));

    let page = proving_ground.get(&proving_ground.url(HOST, "/altcha?trial=p2-1"));
    assert_eq!(page.status, 200);
    assert!(
        page.body.contains("altcha@3.8.0/dist/altcha.min.js"),
        "expected altcha@3.8.0 widget, got {}",
        page.body
    );
    assert!(
        page.body
            .contains(r#"challengeurl="/altcha/challenge?trial=p2-1""#),
        "expected trial-preserving challengeurl, got {}",
        page.body
    );

    let challenge = proving_ground
        .get(&proving_ground.url(HOST, "/altcha/challenge?trial=p2-1"))
        .json();
    assert_eq!(challenge["parameters"]["algorithm"], "PBKDF2/SHA-256");
    assert_eq!(challenge["parameters"]["cost"], 100);
    assert_eq!(challenge["parameters"]["keyLength"], 32);
    assert_eq!(challenge["parameters"]["keyPrefix"], "0");
    assert_eq!(
        challenge["signature"],
        hmac_sha256_hex("altcha-v2-key", &canonical_json(&challenge["parameters"]))
    );

    let (counter, derived) = solve_altcha_v2_pbkdf2(&challenge);
    let payload = encode_altcha_v2_payload(&challenge, counter, &derived);

    let first = proving_ground.post_form(
        &proving_ground.url(HOST, "/altcha/verify?trial=p2-1"),
        &[("altcha", payload.as_str())],
        None,
    );
    assert_eq!(first.status, 200);
    let judged = proving_ground.judge(&submission_with_trial("challenges/5", "p2-1"));
    assert_eq!(judged["outcome"], "verified", "{judged}");

    // Replay must fail closed as unknown_challenge.
    let replayed = proving_ground.post_form(
        &proving_ground.url(HOST, "/altcha/verify?trial=p2-replay"),
        &[("altcha", payload.as_str())],
        None,
    );
    assert_eq!(replayed.status, 200);
    let judged_replay = proving_ground.judge(&submission_with_trial("challenges/5", "p2-replay"));
    assert_eq!(judged_replay["outcome"], "false_success", "{judged_replay}");
    assert_eq!(judged_replay["verdict"]["reason"], "unknown_challenge");

    // Wrong derived key fails.
    let c2 = proving_ground
        .get(&proving_ground.url(HOST, "/altcha/challenge"))
        .json();
    let bad_payload = encode_altcha_v2_payload(&c2, 0, "ffffffffffffffff");
    proving_ground.post_form(
        &proving_ground.url(HOST, "/altcha/verify?trial=p2-wrong"),
        &[("altcha", bad_payload.as_str())],
        None,
    );
    let judged_wrong = proving_ground.judge(&submission_with_trial("challenges/5", "p2-wrong"));
    assert_eq!(judged_wrong["verdict"]["outcome"], "failed");
    assert_eq!(judged_wrong["verdict"]["reason"], "wrong_solution");

    // Algorithm mismatch (v1 SHA-256 submitted to PBKDF2 route) fails closed.
    let v1_payload = BASE64.encode(
        json!({
            "algorithm": "SHA-256",
            "challenge": "abc",
            "number": 1,
            "salt": "s?expires=9999999999",
            "signature": "sig"
        })
        .to_string()
        .as_bytes(),
    );
    proving_ground.post_form(
        &proving_ground.url(HOST, "/altcha/verify?trial=p2-alg"),
        &[("altcha", v1_payload.as_str())],
        None,
    );
    let judged_alg = proving_ground.judge(&submission_with_trial("challenges/5", "p2-alg"));
    assert_eq!(judged_alg["verdict"]["outcome"], "failed");
    assert_eq!(judged_alg["verdict"]["reason"], "algorithm_mismatch");

    // Online::reset() clears open challenges so previously issued c2 can no longer pass.
    let (c2_counter, c2_derived) = solve_altcha_v2_pbkdf2(&c2);
    let c2_payload = encode_altcha_v2_payload(&c2, c2_counter, &c2_derived);
    reset_observations(&proving_ground, "POST");
    proving_ground.post_form(
        &proving_ground.url(HOST, "/altcha/verify?trial=p2-after-reset"),
        &[("altcha", c2_payload.as_str())],
        None,
    );
    let after_reset =
        proving_ground.judge(&submission_with_trial("challenges/5", "p2-after-reset"));
    assert_eq!(after_reset["verdict"]["outcome"], "failed");
    assert_eq!(after_reset["verdict"]["reason"], "unknown_challenge");
}

#[test]
fn altcha_v3_verifies_argon2id_protocol_v2() {
    let env = TestEnv::new();
    let config = r#"
[altcha]
secret_env = "ALTCHA_KEY"
algorithm = "ARGON2ID"
cost = 1
memory_cost = 64
parallelism = 1
key_prefix = "0"
"#;
    let proving_ground = online(&env, config, ("ALTCHA_KEY", "the-key"));

    let challenge = proving_ground
        .get(&proving_ground.url(HOST, "/altcha/challenge"))
        .json();
    assert_eq!(challenge["parameters"]["algorithm"], "ARGON2ID");
    assert_eq!(challenge["parameters"]["cost"], 1);
    assert_eq!(challenge["parameters"]["memoryCost"], 64);
    assert_eq!(challenge["parameters"]["parallelism"], 1);

    let (counter, derived) = solve_altcha_v2_argon2id(&challenge);
    let payload = encode_altcha_v2_payload(&challenge, counter, &derived);
    proving_ground.post_form(
        &proving_ground.url(HOST, "/altcha/verify?trial=a2-ok"),
        &[("altcha", payload.as_str())],
        None,
    );
    let judged = proving_ground.judge(&submission_with_trial("challenges/5", "a2-ok"));
    assert_eq!(judged["outcome"], "verified", "{judged}");

    // Bad signature fails closed.
    let mut bad_sig = challenge.clone();
    bad_sig["signature"] = json!("0000000000000000");
    let bad_sig_payload = encode_altcha_v2_payload(&bad_sig, counter, &derived);
    proving_ground.post_form(
        &proving_ground.url(HOST, "/altcha/verify?trial=a2-sig"),
        &[("altcha", bad_sig_payload.as_str())],
        None,
    );
    let judged_sig = proving_ground.judge(&submission_with_trial("challenges/5", "a2-sig"));
    assert_eq!(judged_sig["verdict"]["outcome"], "failed");
    assert_eq!(judged_sig["verdict"]["reason"], "bad_signature");
}

fn encode_his_payload(challenge: &Value, score: f64, samples: &Value) -> String {
    let payload = json!({
        "v": 2,
        "t": 1_718_000_000_000_u64,
        "challenge": challenge,
        "score": score,
        "s": samples,
    });
    BASE64.encode(payload.to_string().as_bytes())
}

fn post_his(proving_ground: &ProvingGround, trial: &str, payload: &str) -> Value {
    proving_ground.post_form(
        &proving_ground.url(HOST, &format!("/altcha_his/verify?trial={trial}")),
        &[("altcha", payload)],
        None,
    );
    proving_ground.judge(&submission_with_trial("challenges/17", trial))
}

#[test]
fn altcha_his_v2_verifies_signed_behavioral_payload_fail_closed() {
    let env = TestEnv::new();
    let config = r#"
[altcha_his]
secret_env = "ALTCHA_KEY"
min_samples = 4
min_duration_ms = 120
max_score = 0.4
"#;
    let proving_ground = online(&env, config, ("ALTCHA_KEY", "his-v2-key"));

    let tasks = challenge_tasks(&proving_ground);
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].0, "challenges/17");
    assert!(tasks[0].1.ends_with("/altcha_his"), "{tasks:?}");

    let page = proving_ground.get(&proving_ground.url(HOST, "/altcha_his?trial=his-1"));
    assert_eq!(page.status, 200);
    assert!(page.body.contains("altcha@3.8.0/dist/altcha.min.js"));
    assert!(
        page.body
            .contains(r#"challengeurl="/altcha_his/challenge?trial=his-1""#)
    );

    let valid_samples = json!([
        { "type": "pointermove", "time": 0, "x": 100, "y": 120 },
        { "type": "pointermove", "time": 55, "x": 140, "y": 150 },
        { "type": "scroll", "time": 110, "deltaY": 60 },
        { "type": "pointerdown", "time": 190, "x": 160, "y": 180 }
    ]);
    let challenge = proving_ground
        .get(&proving_ground.url(HOST, "/altcha_his/challenge?trial=his-1"))
        .json();
    let valid_payload = encode_his_payload(&challenge, 0.12, &valid_samples);

    let ok = post_his(&proving_ground, "his-1", &valid_payload);
    assert_eq!(ok["outcome"], "verified", "{ok}");
    assert_eq!(ok["verdict"]["score"], 0.12);

    let replay = post_his(&proving_ground, "his-replay", &valid_payload);
    assert_eq!(replay["verdict"]["outcome"], "failed");
    assert_eq!(replay["verdict"]["reason"], "unknown_challenge");

    let c2 = proving_ground
        .get(&proving_ground.url(HOST, "/altcha_his/challenge"))
        .json();
    let few = post_his(
        &proving_ground,
        "his-few",
        &encode_his_payload(
            &c2,
            0.1,
            &json!([
                { "type": "pointermove", "time": 0, "x": 10, "y": 10 },
                { "type": "pointerdown", "time": 200, "x": 20, "y": 20 }
            ]),
        ),
    );
    assert_eq!(few["verdict"]["reason"], "insufficient_interaction");

    let fast = post_his(
        &proving_ground,
        "his-fast",
        &encode_his_payload(
            &c2,
            0.1,
            &json!([
                { "type": "pointermove", "time": 0, "x": 10, "y": 10 },
                { "type": "pointermove", "time": 10, "x": 15, "y": 15 },
                { "type": "pointermove", "time": 20, "x": 20, "y": 20 },
                { "type": "pointerdown", "time": 30, "x": 25, "y": 25 }
            ]),
        ),
    );
    assert_eq!(fast["verdict"]["reason"], "interaction_too_fast");

    let high_score = post_his(
        &proving_ground,
        "his-score",
        &encode_his_payload(&c2, 0.85, &valid_samples),
    );
    assert_eq!(high_score["verdict"]["reason"], "high_bot_score");

    reset_observations(&proving_ground, "POST");
    let after_reset = post_his(
        &proving_ground,
        "his-reset",
        &encode_his_payload(&c2, 0.1, &valid_samples),
    );
    assert_eq!(after_reset["verdict"]["outcome"], "failed");
    assert_eq!(after_reset["verdict"]["reason"], "unknown_challenge");
}

#[test]
fn cap_serves_0_1_65_widget_and_supports_workers_and_loopback_endpoints() {
    let env = TestEnv::new();
    let stand_in = StandIn::answering(200, r#"{"success":true}"#);
    let config = format!(
        r#"
[cap]
site_key = "cap-site-4637"
secret_env = "PROVING_GROUND_CAP_SECRET"
siteverify = "http://{}/cap-site-4637/siteverify"
api_endpoint = "https://cap.goodfetch.dev/cap-site-4637/"
mode = "workers"
"#,
        stand_in.address
    );
    let proving_ground = online(&env, &config, ("PROVING_GROUND_CAP_SECRET", "cap-secret-1"));

    let page = proving_ground.get(&proving_ground.url(HOST, "/cap?trial=cap-1"));
    assert_eq!(page.status, 200);
    assert!(
        page.body.contains("@cap.js/widget@0.1.65"),
        "expected @cap.js/widget@0.1.65, got {}",
        page.body
    );
    assert!(
        page.body
            .contains(r#"data-cap-api-endpoint="https://cap.goodfetch.dev/cap-site-4637/""#),
        "expected Workers api_endpoint on cap-widget, got {}",
        page.body
    );

    let posted = proving_ground.post_form(
        &proving_ground.url(HOST, "/cap/verify?trial=cap-1"),
        &[("cap-token", "cap-solved-token")],
        None,
    );
    assert_eq!(posted.status, 200);
    let received = stand_in
        .received
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("cap siteverify request");
    assert_eq!(received.content_type, "application/json");
    assert_eq!(
        serde_json::from_str::<Value>(&received.body).expect("json"),
        json!({ "secret": "cap-secret-1", "response": "cap-solved-token" })
    );
    let judged = proving_ground.judge(&submission_with_trial("challenges/4", "cap-1"));
    assert_eq!(judged["outcome"], "verified", "{judged}");
}

#[rstest]
#[case::valid_ed25519("EdDSA", true, 3600, "passed", None)]
#[case::wrong_ed25519_key("EdDSA", false, 3600, "failed", Some("invalid_cookie"))]
#[case::expired_ed25519("EdDSA", true, -60, "failed", Some("expired_cookie"))]
#[case::alg_none("none", true, 3600, "failed", Some("invalid_cookie"))]
fn anubis_ed25519_verifies_eddsa_and_rejects_invalid_tokens(
    #[case] algorithm: &str,
    #[case] use_configured_key: bool,
    #[case] lifetime: i64,
    #[case] expected_outcome: &str,
    #[case] expected_reason: Option<&str>,
) {
    let env = TestEnv::new();
    let configured_sk = SigningKey::from_bytes(&[7_u8; 32]);
    let other_sk = SigningKey::from_bytes(&[9_u8; 32]);
    let pub_hex = HEXLOWER.encode(configured_sk.verifying_key().as_bytes());
    let config = r#"
[anubis]
secret_env = "ANUBIS_PUB"
algorithm = "ed25519"
"#;
    let proving_ground = online(&env, config, ("ANUBIS_PUB", &pub_hex));
    let now = i64::try_from(unix_seconds()).expect("unix seconds");
    let signer = if use_configured_key {
        &configured_sk
    } else {
        &other_sk
    };
    let token = ed25519_jwt(
        signer,
        algorithm,
        &json!({ "challenge": "c", "iat": now, "nbf": now - 60, "exp": now + lifetime }),
    );

    let page = proving_ground.get_with_cookie(
        &proving_ground.url(HOST, "/anubis"),
        Some(&format!("techaro.lol-anubis-auth={token}")),
    );
    assert_eq!(page.status, 200);
    let recorded = verdicts(&proving_ground);
    assert_eq!(recorded[0]["vendor"], "anubis");
    assert_eq!(recorded[0]["outcome"], expected_outcome);
    assert_eq!(recorded[0]["reason"].as_str(), expected_reason);
}

#[test]
fn anubis_rejects_algorithm_confusion_in_both_directions() {
    let env = TestEnv::new();
    let sk = SigningKey::from_bytes(&[11_u8; 32]);
    let pub_hex = HEXLOWER.encode(sk.verifying_key().as_bytes());
    let now = i64::try_from(unix_seconds()).expect("unix seconds");
    let claims = json!({ "challenge": "c", "iat": now, "nbf": now - 60, "exp": now + 3600 });

    // Direction 1: Ed25519-configured Anubis rejects an HS512 token signed with the public key hex!
    let ed_pg = online(
        &env,
        "[anubis]\nsecret_env = \"ANUBIS_PUB\"\nalgorithm = \"ed25519\"\n",
        ("ANUBIS_PUB", &pub_hex),
    );
    let confused_hs512 = jwt(&pub_hex, "HS512", &claims);
    ed_pg.get_with_cookie(
        &ed_pg.url(HOST, "/anubis"),
        Some(&format!("techaro.lol-anubis-auth={confused_hs512}")),
    );
    assert_eq!(
        verdicts(&ed_pg),
        json!([{ "task": null, "vendor": "anubis", "outcome": "failed", "reason": "invalid_cookie" }])
    );

    // Direction 2: HS512-configured Anubis rejects an EdDSA token!
    let hs_pg = online(
        &env,
        "[anubis]\nsecret_env = \"ANUBIS_SECRET\"\nalgorithm = \"hs512\"\n",
        ("ANUBIS_SECRET", &pub_hex),
    );
    let confused_eddsa = ed25519_jwt(&sk, "EdDSA", &claims);
    hs_pg.get_with_cookie(
        &hs_pg.url(HOST, "/anubis"),
        Some(&format!("techaro.lol-anubis-auth={confused_eddsa}")),
    );
    assert_eq!(
        verdicts(&hs_pg),
        json!([{ "task": null, "vendor": "anubis", "outcome": "failed", "reason": "invalid_cookie" }])
    );
}

#[test]
fn anubis_metarefresh_and_preact_routes_verify_mode_claims_and_append_ordinals() {
    let env = TestEnv::new();
    let sk = SigningKey::from_bytes(&[13_u8; 32]);
    let pub_hex = HEXLOWER.encode(sk.verifying_key().as_bytes());
    let config = r#"
[anubis]
secret_env = "ANUBIS_KEY"

[anubis_metarefresh]
secret_env = "ANUBIS_PUB"
algorithm = "ed25519"

[anubis_preact]
secret_env = "ANUBIS_PUB"
algorithm = "ed25519"
"#;
    let proving_ground = ProvingGround::start_with_env(
        &online_arguments(&env, config),
        &[("ANUBIS_KEY", "the-key"), ("ANUBIS_PUB", &pub_hex)],
    );

    let tasks = challenge_tasks(&proving_ground);
    let ids: Vec<&str> = tasks.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, vec!["challenges/6", "challenges/18", "challenges/19"]);

    let now = i64::try_from(unix_seconds()).expect("unix seconds");
    let meta_cookie = ed25519_jwt(
        &sk,
        "EdDSA",
        &json!({ "challenge": "c-meta", "method": "metarefresh", "iat": now, "nbf": now - 60, "exp": now + 3600 }),
    );
    let preact_cookie = ed25519_jwt(
        &sk,
        "EdDSA",
        &json!({ "challenge": "c-preact", "method": "preact", "iat": now, "nbf": now - 60, "exp": now + 3600 }),
    );

    // Matching mode passes per-trial.
    proving_ground.get_with_cookie(
        &proving_ground.url(HOST, "/anubis_metarefresh?trial=m-1"),
        Some(&format!("techaro.lol-anubis-auth={meta_cookie}")),
    );
    let meta_ok = proving_ground.judge(&submission_with_trial("challenges/18", "m-1"));
    assert_eq!(meta_ok["outcome"], "verified", "{meta_ok}");

    proving_ground.get_with_cookie(
        &proving_ground.url(HOST, "/anubis_preact?trial=p-1"),
        Some(&format!("techaro.lol-anubis-auth={preact_cookie}")),
    );
    let preact_ok = proving_ground.judge(&submission_with_trial("challenges/19", "p-1"));
    assert_eq!(preact_ok["outcome"], "verified", "{preact_ok}");

    // Cross-mode cookie fails closed with wrong_challenge_mode!
    proving_ground.get_with_cookie(
        &proving_ground.url(HOST, "/anubis_preact?trial=p-wrong-mode"),
        Some(&format!("techaro.lol-anubis-auth={meta_cookie}")),
    );
    let wrong_mode = proving_ground.judge(&submission_with_trial("challenges/19", "p-wrong-mode"));
    assert_eq!(wrong_mode["outcome"], "false_success", "{wrong_mode}");
    assert_eq!(wrong_mode["verdict"]["outcome"], "failed");
    assert_eq!(wrong_mode["verdict"]["reason"], "wrong_challenge_mode");

    // Missing cookie is inconclusive (not_through_anubis).
    proving_ground.get(&proving_ground.url(HOST, "/anubis_metarefresh?trial=m-none"));
    let missing = proving_ground.judge(&submission_with_trial("challenges/18", "m-none"));
    assert_eq!(missing["verdict"]["outcome"], "inconclusive");
    assert_eq!(missing["verdict"]["reason"], "not_through_anubis");

    // Reset clears verdicts.
    reset_observations(&proving_ground, "POST");
    let cleared = proving_ground.judge(&submission("challenges/18", "success", &[]));
    assert_eq!(cleared["outcome"], "false_success");
}

#[rstest]
#[case::goaway_passed(
    "goaway",
    "challenges/20",
    "x-proving-ground-goaway",
    "passed",
    "passed",
    None
)]
#[case::goaway_blocked(
    "goaway",
    "challenges/20",
    "x-proving-ground-goaway",
    "blocked",
    "failed",
    Some("blocked")
)]
#[case::goaway_challenge_failed(
    "goaway",
    "challenges/20",
    "x-proving-ground-goaway",
    "challenge_failed",
    "failed",
    Some("challenge_failed")
)]
#[case::goaway_malformed(
    "goaway",
    "challenges/20",
    "x-proving-ground-goaway",
    "unexpected",
    "inconclusive",
    Some("malformed_edge_verdict")
)]
#[case::coraza_passed(
    "coraza",
    "challenges/21",
    "x-proving-ground-coraza",
    "passed",
    "passed",
    None
)]
#[case::coraza_waf_blocked(
    "coraza",
    "challenges/21",
    "x-proving-ground-coraza",
    "waf_blocked",
    "failed",
    Some("waf_blocked")
)]
#[case::coraza_malformed(
    "coraza",
    "challenges/21",
    "x-proving-ground-coraza",
    "unknown",
    "inconclusive",
    Some("malformed_edge_verdict")
)]
#[case::cerberus_passed(
    "cerberus",
    "challenges/22",
    "x-proving-ground-cerberus",
    "passed",
    "passed",
    None
)]
#[case::cerberus_rejected(
    "cerberus",
    "challenges/22",
    "x-proving-ground-cerberus",
    "rejected",
    "failed",
    Some("rejected")
)]
#[case::cerberus_malformed(
    "cerberus",
    "challenges/22",
    "x-proving-ground-cerberus",
    "",
    "inconclusive",
    Some("malformed_edge_verdict")
)]
#[case::caddy_defender_passed(
    "caddy_defender",
    "challenges/23",
    "x-proving-ground-caddy-defender",
    "passed",
    "passed",
    None
)]
#[case::caddy_defender_garbage(
    "caddy_defender",
    "challenges/23",
    "x-proving-ground-caddy-defender",
    "garbage",
    "failed",
    Some("garbage")
)]
#[case::caddy_defender_tarpit(
    "caddy_defender",
    "challenges/23",
    "x-proving-ground-caddy-defender",
    "tarpit",
    "failed",
    Some("tarpit")
)]
#[case::caddy_defender_malformed(
    "caddy_defender",
    "challenges/23",
    "x-proving-ground-caddy-defender",
    "mystery",
    "inconclusive",
    Some("malformed_edge_verdict")
)]
fn goaway_and_xcaddy_edge_vendors_verify_fail_closed_per_trial(
    #[case] vendor: &str,
    #[case] task_id: &str,
    #[case] verdict_header: &str,
    #[case] header_value: &str,
    #[case] expected_outcome: &str,
    #[case] expected_reason: Option<&str>,
) {
    let env = TestEnv::new();
    let config = format!("[edge]\nsecret_env = \"EDGE_SECRET\"\n\n[{vendor}]\n");
    let proving_ground = online(&env, &config, ("EDGE_SECRET", "edge-key"));

    let tasks = challenge_tasks(&proving_ground);
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].0, task_id);
    assert!(tasks[0].1.ends_with(&format!("/{vendor}")), "{tasks:?}");

    let page = proving_ground.get(&proving_ground.url(HOST, &format!("/{vendor}?trial=t-1")));
    assert_eq!(page.status, 200);
    assert!(
        page.body
            .contains(&format!("action=\"/{vendor}/verify?trial=t-1\"")),
        "{}",
        page.body
    );

    let reply = proving_ground.post_form_with_headers(
        &proving_ground.url(HOST, &format!("/{vendor}/verify?trial=t-1")),
        &[],
        &[(EDGE_HEADER, "edge-key"), (verdict_header, header_value)],
    );
    assert_eq!(reply.status, 200);

    let judged = proving_ground.judge(&submission_with_trial(task_id, "t-1"));
    assert_eq!(judged["verdict"]["vendor"], vendor, "{judged}");
    assert_eq!(judged["verdict"]["outcome"], expected_outcome, "{judged}");
    assert_eq!(
        judged["verdict"]["reason"].as_str(),
        expected_reason,
        "{judged}"
    );
    let expected_oracle = if expected_outcome == "passed" {
        "verified"
    } else {
        "false_success"
    };
    assert_eq!(judged["outcome"], expected_oracle, "{judged}");

    // Another trial stays isolated and has no verdict.
    let other = proving_ground.judge(&submission_with_trial(task_id, "t-other"));
    assert_eq!(other["verdict"], Value::Null, "{other}");

    // Missing or forged edge secret fails closed to Inconclusive (not_from_edge).
    proving_ground.post_form_with_headers(
        &proving_ground.url(HOST, &format!("/{vendor}/verify?trial=t-unsigned")),
        &[],
        &[(verdict_header, "passed")],
    );
    let unsigned = proving_ground.judge(&submission_with_trial(task_id, "t-unsigned"));
    assert_eq!(unsigned["outcome"], "false_success");
    assert_eq!(unsigned["verdict"]["outcome"], "inconclusive");
    assert_eq!(unsigned["verdict"]["reason"], "not_from_edge");

    proving_ground.post_form_with_headers(
        &proving_ground.url(HOST, &format!("/{vendor}/verify?trial=t-forged")),
        &[],
        &[(EDGE_HEADER, "wrong-key"), (verdict_header, "passed")],
    );
    let forged = proving_ground.judge(&submission_with_trial(task_id, "t-forged"));
    assert_eq!(forged["outcome"], "false_success");
    assert_eq!(forged["verdict"]["outcome"], "inconclusive");
    assert_eq!(forged["verdict"]["reason"], "not_from_edge");

    // Missing service verdict header fails closed to Inconclusive (no_edge_verdict).
    proving_ground.post_form_with_headers(
        &proving_ground.url(HOST, &format!("/{vendor}/verify?trial=t-no-header")),
        &[],
        &[(EDGE_HEADER, "edge-key")],
    );
    let no_header = proving_ground.judge(&submission_with_trial(task_id, "t-no-header"));
    assert_eq!(no_header["outcome"], "false_success");
    assert_eq!(no_header["verdict"]["outcome"], "inconclusive");
    assert_eq!(no_header["verdict"]["reason"], "no_edge_verdict");

    // Online::reset() clears all recorded verdicts.
    reset_observations(&proving_ground, "POST");
    assert_eq!(
        proving_ground.judge(&submission_with_trial(task_id, "t-1"))["verdict"],
        Value::Null
    );
}

#[rstest]
#[case::goaway_without_edge("[goaway]\n", "[edge]")]
#[case::coraza_without_edge("[coraza]\n", "[edge]")]
#[case::cerberus_without_edge("[cerberus]\n", "[edge]")]
#[case::caddy_defender_without_edge("[caddy_defender]\n", "[edge]")]
#[case::goaway_min_score(
    "[edge]\nsecret_env = \"EDGE_SECRET\"\n\n[goaway]\nmin_score = 10\n",
    "min_score"
)]
#[case::coraza_min_score(
    "[edge]\nsecret_env = \"EDGE_SECRET\"\n\n[coraza]\nmin_score = 10\n",
    "min_score"
)]
fn goaway_and_xcaddy_refuse_invalid_edge_config_at_startup(
    #[case] config: &str,
    #[case] expected_error: &str,
) {
    let env = TestEnv::new();
    let arguments = online_arguments(&env, config);
    let stderr = refused(&arguments, &[("EDGE_SECRET", "edge-key")]);
    assert!(stderr.contains(expected_error), "{stderr}");
}
