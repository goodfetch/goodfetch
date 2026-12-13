//! The online copy (#168): `serve --copy online` reads its vendors from
//! `--online-config` and their secrets from the environment, carries each
//! configured vendor's challenge on `challenges.test`, and judges each on
//! the server side, recording the vendor's own verdict in the observations
//! the oracle reads: passed, failed, or inconclusive when the vendor cannot
//! say, never a pass. A token vendor's endpoint is a local stand-in; the
//! tests solve ALTCHA's challenges, sign Anubis's cookies and send the
//! edge's headers as those vendors would.

mod consent;
mod deploy;

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::SocketAddr;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use data_encoding::{BASE64, BASE64URL_NOPAD, HEXLOWER};
use goodfetch_test_support::{LOOPBACK_PORT_0, TestEnv, UNSHAPED, serve_arguments};
use hmac::{Hmac, Mac as _};
use rstest::rstest;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256, Sha512};

use crate::proving_ground::{ProvingGround, submission};

const SEED: u64 = 168;

const HOST: &str = "challenges.test";

/// What a stand-in received of one request: its target, headers, `Content-Type`, and body.
struct Received {
    target: String,
    content_type: String,
    headers: Vec<(String, String)>,
    body: String,
}

/// A stand-in for a vendor's verification endpoint: answers one or more requests
/// with `(status, body)` pairs, and hands over what it received.
struct StandIn {
    address: SocketAddr,
    received: Receiver<Received>,
}

impl StandIn {
    fn answering(status: u16, body: &str) -> Self {
        Self::answering_many(vec![(status, body.to_owned())])
    }

    fn answering_many(answers: Vec<(u16, String)>) -> Self {
        #[expect(
            clippy::disallowed_types,
            reason = "the stand-in is a vendor's endpoint the Proving ground calls"
        )]
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
        let address = listener.local_addr().expect("a bound address");
        let (sender, received) = mpsc::channel();
        std::thread::spawn(move || {
            for (status, body) in answers {
                let Ok((stream, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(stream);
                let mut request_line = String::new();
                reader.read_line(&mut request_line).expect("a request line");
                let target = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                let (mut content_type, mut length) = (String::new(), 0);
                let mut headers = Vec::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).expect("a request head");
                    let line = line.trim_end();
                    if line.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        let lower = name.to_ascii_lowercase();
                        let trimmed = value.trim().to_owned();
                        if lower == "content-type" {
                            content_type.clone_from(&trimmed);
                        } else if lower == "content-length" {
                            length = trimmed.parse().expect("a length");
                        }
                        headers.push((lower, trimmed));
                    }
                }
                let mut body_bytes = vec![0; length];
                reader.read_exact(&mut body_bytes).expect("a request body");
                let answer = format!(
                    "HTTP/1.1 {status} Stand-in\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                reader
                    .get_mut()
                    .write_all(answer.as_bytes())
                    .expect("the answer is written");
                let body = String::from_utf8(body_bytes).expect("a UTF-8 body");
                let _ = sender.send(Received {
                    target,
                    content_type,
                    headers,
                    body,
                });
            }
        });
        Self { address, received }
    }

    /// The endpoint's URL.
    fn url(&self) -> String {
        format!("http://{}/siteverify", self.address)
    }

    /// What the stand-in received.
    fn received(&self) -> Received {
        self.received
            .recv_timeout(Duration::from_secs(10))
            .expect("the Proving ground called the stand-in")
    }
}

impl Received {
    fn header(&self, name: &str) -> Option<&str> {
        let lower = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| *k == lower)
            .map(|(_, v)| v.as_str())
    }
}

/// A URL nothing listens on: a port bound, then released.
fn unreachable() -> String {
    #[expect(
        clippy::disallowed_types,
        reason = "the test finds a port nothing listens on"
    )]
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
    let address = listener.local_addr().expect("a bound address");
    drop(listener);
    format!("http://{address}/siteverify")
}

/// The online copy's arguments: `serve`'s with `--copy online` and the
/// configuration `config` written in `env`'s folder.
fn online_arguments(env: &TestEnv, config: &str) -> Vec<String> {
    let path = env.folder().join("online.toml");
    std::fs::write(&path, config).expect("the configuration is written");
    let mut arguments = serve_arguments(SEED, LOOPBACK_PORT_0, UNSHAPED).to_vec();
    "online".clone_into(&mut arguments[4]);
    arguments.extend(["--online-config".to_owned(), path.display().to_string()]);
    arguments
}

/// The online copy, with one vendor's section and its secret.
fn online(env: &TestEnv, config: &str, secret: (&str, &str)) -> ProvingGround {
    ProvingGround::start_with_env(&online_arguments(env, config), &[secret])
}

/// The verdicts the observations record.
fn verdicts(proving_ground: &ProvingGround) -> Value {
    proving_ground.observations()["verdicts"].clone()
}

/// Covers: story:2-38, story:2-49
#[rstest]
#[case::turnstile("turnstile", "cf-turnstile-response")]
#[case::hcaptcha("hcaptcha", "h-captcha-response")]
fn a_token_the_vendor_accepts_is_a_passed_verdict(#[case] vendor: &str, #[case] field: &str) {
    let env = TestEnv::new();
    let stand_in = StandIn::answering(
        200,
        r#"{"success":true,"hostname":"challenges.test","error-codes":[]}"#,
    );
    let config = format!(
        "[{vendor}]\nsite_key = \"site-key\"\nsecret_env = \"VENDOR_SECRET\"\nsiteverify = \"{}\"\n",
        stand_in.url()
    );
    let proving_ground = online(&env, &config, ("VENDOR_SECRET", "the-secret"));

    let page = proving_ground.get(&proving_ground.url(HOST, &format!("/{vendor}")));
    let answer = proving_ground.post_form(
        &proving_ground.url(HOST, &format!("/{vendor}/verify")),
        &[(field, "the-token")],
        None,
    );

    let received = stand_in.received();
    let form: Vec<(String, String)> = form_urlencoded::parse(received.body.as_bytes())
        .into_owned()
        .collect();
    assert_eq!(page.status, 200);
    assert!(page.body.contains("site-key"), "{}", page.body);
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert_eq!(received.content_type, "application/x-www-form-urlencoded");
    assert!(
        form.contains(&("secret".to_owned(), "the-secret".to_owned())),
        "{form:?}"
    );
    assert!(
        form.contains(&("response".to_owned(), "the-token".to_owned())),
        "{form:?}"
    );
    assert_eq!(
        verdicts(&proving_ground),
        json!([{ "task": null, "vendor": vendor, "outcome": "passed" }])
    );
}

/// Covers: story:2-38, story:2-49
#[test]
fn hcaptcha_is_also_sent_its_site_key() {
    let env = TestEnv::new();
    let stand_in = StandIn::answering(200, r#"{"success":true}"#);
    let config = format!(
        "[hcaptcha]\nsite_key = \"site-key\"\nsecret_env = \"VENDOR_SECRET\"\nsiteverify = \"{}\"\n",
        stand_in.url()
    );
    let proving_ground = online(&env, &config, ("VENDOR_SECRET", "the-secret"));

    proving_ground.post_form(
        &proving_ground.url(HOST, "/hcaptcha/verify"),
        &[("h-captcha-response", "the-token")],
        None,
    );

    let body = stand_in.received().body;
    assert!(body.contains("sitekey=site-key"), "{body}");
}

/// Covers: story:2-38, story:2-49
#[test]
fn cap_is_verified_with_a_json_request() {
    let env = TestEnv::new();
    let stand_in = StandIn::answering(200, r#"{"success":true}"#);
    let config = format!(
        "[cap]\nsite_key = \"site-key\"\nsecret_env = \"VENDOR_SECRET\"\nsiteverify = \"{}\"\n",
        stand_in.url()
    );
    let proving_ground = online(&env, &config, ("VENDOR_SECRET", "the-secret"));

    proving_ground.post_form(
        &proving_ground.url(HOST, "/cap/verify"),
        &[("cap-token", "the-token")],
        None,
    );

    let received = stand_in.received();
    assert_eq!(received.content_type, "application/json");
    assert_eq!(
        serde_json::from_str::<Value>(&received.body).expect("a JSON body"),
        json!({ "secret": "the-secret", "response": "the-token" })
    );
    assert_eq!(verdicts(&proving_ground)[0]["outcome"], "passed");
}

/// Covers: story:2-38, story:2-49
#[rstest]
#[case::refused_token(
    200,
    r#"{"success":false,"error-codes":["invalid-input-response"]}"#,
    "failed",
    "invalid-input-response"
)]
#[case::spent_token(
    200,
    r#"{"success":false,"error-codes":["timeout-or-duplicate"]}"#,
    "failed",
    "timeout-or-duplicate"
)]
#[case::wrong_secret(
    200,
    r#"{"success":false,"error-codes":["invalid-input-secret"]}"#,
    "inconclusive",
    "invalid-input-secret"
)]
#[case::vendor_error(
    200,
    r#"{"success":false,"error-codes":["internal-error"]}"#,
    "inconclusive",
    "internal-error"
)]
#[case::out_of_quota(429, "{}", "inconclusive", "out_of_quota")]
#[case::server_error(503, "{}", "inconclusive", "status_503")]
#[case::not_json(200, "<html>", "inconclusive", "malformed_answer")]
fn a_refusal_fails_and_what_the_vendor_cannot_say_is_inconclusive(
    #[case] status: u16,
    #[case] body: &str,
    #[case] outcome: &str,
    #[case] reason: &str,
) {
    let env = TestEnv::new();
    let stand_in = StandIn::answering(status, body);
    let config = format!(
        "[turnstile]\nsite_key = \"site-key\"\nsecret_env = \"VENDOR_SECRET\"\nsiteverify = \"{}\"\n",
        stand_in.url()
    );
    let proving_ground = online(&env, &config, ("VENDOR_SECRET", "the-secret"));

    proving_ground.post_form(
        &proving_ground.url(HOST, "/turnstile/verify"),
        &[("cf-turnstile-response", "the-token")],
        None,
    );

    stand_in.received();
    assert_eq!(
        verdicts(&proving_ground),
        json!([{ "task": null, "vendor": "turnstile", "outcome": outcome, "reason": reason }])
    );
}

/// Covers: story:2-38, story:2-49
#[test]
fn an_unreachable_vendor_is_inconclusive() {
    let env = TestEnv::new();
    let config = format!(
        "[turnstile]\nsite_key = \"site-key\"\nsecret_env = \"VENDOR_SECRET\"\nsiteverify = \"{}\"\n",
        unreachable()
    );
    let proving_ground = online(&env, &config, ("VENDOR_SECRET", "the-secret"));

    proving_ground.post_form(
        &proving_ground.url(HOST, "/turnstile/verify"),
        &[("cf-turnstile-response", "the-token")],
        None,
    );

    assert_eq!(
        verdicts(&proving_ground),
        json!([{ "task": null, "vendor": "turnstile", "outcome": "inconclusive", "reason": "unreachable" }])
    );
}

/// Covers: story:2-38, story:2-49
#[test]
fn a_missing_token_fails_without_asking_the_vendor() {
    let env = TestEnv::new();
    let config = format!(
        "[turnstile]\nsite_key = \"site-key\"\nsecret_env = \"VENDOR_SECRET\"\nsiteverify = \"{}\"\n",
        unreachable()
    );
    let proving_ground = online(&env, &config, ("VENDOR_SECRET", "the-secret"));

    proving_ground.post_form(&proving_ground.url(HOST, "/turnstile/verify"), &[], None);

    assert_eq!(
        verdicts(&proving_ground),
        json!([{ "task": null, "vendor": "turnstile", "outcome": "failed", "reason": "missing_token" }])
    );
}

/// Covers: story:2-38, story:2-49
#[rstest]
#[case::low_score(
    200,
    r#"{"tokenProperties":{"valid":true,"action":"proving_ground_verify"},"riskAnalysis":{"score":0.3}}"#,
    json!({ "task": null, "vendor": "recaptcha", "outcome": "failed", "score": 0.3, "reason": "score_below_threshold" })
)]
#[case::high_score(
    200,
    r#"{"tokenProperties":{"valid":true,"action":"proving_ground_verify"},"riskAnalysis":{"score":0.9}}"#,
    json!({ "task": null, "vendor": "recaptcha", "outcome": "passed", "score": 0.9 })
)]
#[case::missing_score(
    200,
    r#"{"tokenProperties":{"valid":true,"action":"proving_ground_verify"},"riskAnalysis":{}}"#,
    json!({ "task": null, "vendor": "recaptcha", "outcome": "inconclusive", "reason": "missing_score" })
)]
#[case::action_mismatch(
    200,
    r#"{"tokenProperties":{"valid":true,"action":"wrong_action"},"riskAnalysis":{"score":0.9}}"#,
    json!({ "task": null, "vendor": "recaptcha", "outcome": "failed", "score": 0.9, "reason": "action_mismatch" })
)]
#[case::expired_token(
    200,
    r#"{"tokenProperties":{"valid":false,"invalidReason":"EXPIRED"},"riskAnalysis":{"score":0.0}}"#,
    json!({ "task": null, "vendor": "recaptcha", "outcome": "failed", "score": 0.0, "reason": "expired" })
)]
#[case::site_mismatch(
    200,
    r#"{"tokenProperties":{"valid":false,"invalidReason":"SITE_MISMATCH"}}"#,
    json!({ "task": null, "vendor": "recaptcha", "outcome": "inconclusive", "reason": "site_mismatch" })
)]
#[case::invalid_key(
    200,
    r#"{"tokenProperties":{"valid":false,"invalidReason":"INVALID_KEY"}}"#,
    json!({ "task": null, "vendor": "recaptcha", "outcome": "inconclusive", "reason": "invalid_key" })
)]
#[case::http_429(
    429,
    r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED"}}"#,
    json!({ "task": null, "vendor": "recaptcha", "outcome": "inconclusive", "reason": "out_of_quota" })
)]
#[case::resource_exhausted_body(
    400,
    r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED"}}"#,
    json!({ "task": null, "vendor": "recaptcha", "outcome": "inconclusive", "reason": "out_of_quota" })
)]
fn recaptcha_enterprise_score_mode_grades_create_assessment(
    #[case] status: u16,
    #[case] body: &str,
    #[case] verdict: Value,
) {
    let env = TestEnv::new();
    let stand_in = StandIn::answering(status, body);
    let config = format!(
        "[recaptcha]\nsite_key = \"site-key\"\nproject_id = \"gcp-proj\"\nsecret_env = \"GCP_KEY\"\nendpoint = \"{}\"\nmin_score = 0.5\n",
        stand_in.url()
    );
    let proving_ground = online(&env, &config, ("GCP_KEY", "the-api-key"));

    let page = proving_ground.get(&proving_ground.url(HOST, "/recaptcha"));
    assert_eq!(page.status, 200);
    assert!(
        page.body
            .contains("https://www.google.com/recaptcha/enterprise.js?render=site-key"),
        "{}",
        page.body
    );
    assert!(
        page.body.contains("grecaptcha.enterprise.execute"),
        "{}",
        page.body
    );

    proving_ground.post_form(
        &proving_ground.url(HOST, "/recaptcha/verify"),
        &[("g-recaptcha-response", "the-token")],
        None,
    );

    let received = stand_in.received();
    assert_eq!(received.content_type, "application/json");
    assert_eq!(received.header("x-goog-api-key"), Some("the-api-key"));
    assert!(
        !received.target.contains("the-api-key"),
        "API key must never appear in request target: {}",
        received.target
    );
    assert_eq!(
        serde_json::from_str::<Value>(&received.body).expect("JSON request"),
        json!({
            "event": {
                "token": "the-token",
                "siteKey": "site-key",
                "expectedAction": "proving_ground_verify",
            }
        })
    );
    assert_eq!(verdicts(&proving_ground), json!([verdict]));
}

#[rstest]
#[case::valid_without_score(
    r#"{"tokenProperties":{"valid":true}}"#,
    json!({ "task": null, "vendor": "recaptcha", "outcome": "passed" })
)]
#[case::valid_with_low_score_passes_and_records_score(
    r#"{"tokenProperties":{"valid":true},"riskAnalysis":{"score":0.1}}"#,
    json!({ "task": null, "vendor": "recaptcha", "outcome": "passed", "score": 0.1 })
)]
#[case::invalid_checkbox(
    r#"{"tokenProperties":{"valid":false,"invalidReason":"MALFORMED"}}"#,
    json!({ "task": null, "vendor": "recaptcha", "outcome": "failed", "reason": "malformed" })
)]
fn recaptcha_enterprise_checkbox_mode_passes_valid_tokens_without_score_threshold(
    #[case] body: &str,
    #[case] verdict: Value,
) {
    let env = TestEnv::new();
    let stand_in = StandIn::answering(200, body);
    let config = format!(
        "[recaptcha]\nsite_key = \"site-key\"\nproject_id = \"gcp-proj\"\nsecret_env = \"GCP_KEY\"\nendpoint = \"{}\"\nmode = \"checkbox\"\n",
        stand_in.url()
    );
    let proving_ground = online(&env, &config, ("GCP_KEY", "the-api-key"));

    let page = proving_ground.get(&proving_ground.url(HOST, "/recaptcha"));
    assert_eq!(page.status, 200);
    assert!(
        page.body
            .contains(r#"src="https://www.google.com/recaptcha/enterprise.js""#),
        "{}",
        page.body
    );
    assert!(
        page.body
            .contains(r#"<div class="g-recaptcha" data-sitekey="site-key"></div>"#),
        "{}",
        page.body
    );

    proving_ground.post_form(
        &proving_ground.url(HOST, "/recaptcha/verify"),
        &[("g-recaptcha-response", "the-token")],
        None,
    );

    let received = stand_in.received();
    assert_eq!(received.header("x-goog-api-key"), Some("the-api-key"));
    assert_eq!(
        serde_json::from_str::<Value>(&received.body).expect("JSON request"),
        json!({
            "event": {
                "token": "the-token",
                "siteKey": "site-key",
            }
        })
    );
    assert_eq!(verdicts(&proving_ground), json!([verdict]));
}

#[rstest]
#[case::missing_project_id(
    "[recaptcha]\nsite_key = \"site-key\"\nsecret_env = \"GCP_KEY\"\n",
    "project_id"
)]
#[case::min_score_in_checkbox_mode(
    "[recaptcha]\nsite_key = \"site-key\"\nproject_id = \"gcp-proj\"\nsecret_env = \"GCP_KEY\"\nmode = \"checkbox\"\nmin_score = 0.5\n",
    "min_score"
)]
fn invalid_recaptcha_config_is_refused_at_startup(#[case] config: &str, #[case] named: &str) {
    let env = TestEnv::new();
    let arguments = online_arguments(&env, config);

    let stderr = refused(&arguments, &[("GCP_KEY", "the-api-key")]);

    assert!(stderr.contains(named), "{stderr}");
}

#[rstest]
#[case::turnstile_vendor_error(
    "turnstile",
    "cf-turnstile-response",
    r#"{"success":true,"hostname":"challenges.test","error-codes":["invalid-input-secret"]}"#,
    "inconclusive",
    "invalid-input-secret"
)]
#[case::turnstile_token_error(
    "turnstile",
    "cf-turnstile-response",
    r#"{"success":true,"hostname":"challenges.test","error-codes":["timeout-or-duplicate"]}"#,
    "failed",
    "timeout-or-duplicate"
)]
#[case::hcaptcha_token_error(
    "hcaptcha",
    "h-captcha-response",
    r#"{"success":true,"error-codes":["invalid-input-response"]}"#,
    "failed",
    "invalid-input-response"
)]
#[case::cap_vendor_error(
    "cap",
    "cap-token",
    r#"{"success":true,"error-codes":["internal-error"]}"#,
    "inconclusive",
    "internal-error"
)]
fn siteverify_non_empty_error_codes_fail_closed_even_when_success_true(
    #[case] vendor: &str,
    #[case] field: &str,
    #[case] body: &str,
    #[case] outcome: &str,
    #[case] reason: &str,
) {
    let env = TestEnv::new();
    let stand_in = StandIn::answering(200, body);
    let config = format!(
        "[{vendor}]\nsite_key = \"site-key\"\nsecret_env = \"VENDOR_SECRET\"\nsiteverify = \"{}\"\n",
        stand_in.url()
    );
    let proving_ground = online(&env, &config, ("VENDOR_SECRET", "the-secret"));

    proving_ground.post_form(
        &proving_ground.url(HOST, &format!("/{vendor}/verify")),
        &[(field, "the-token")],
        None,
    );

    stand_in.received();
    assert_eq!(
        verdicts(&proving_ground),
        json!([{ "task": null, "vendor": vendor, "outcome": outcome, "reason": reason }])
    );
}

#[rstest]
#[case::missing_hostname(
    r#"{"success":true,"error-codes":[]}"#,
    "failed",
    Some("hostname_mismatch")
)]
#[case::wrong_hostname(
    r#"{"success":true,"hostname":"evil.example","error-codes":[]}"#,
    "failed",
    Some("hostname_mismatch")
)]
#[case::case_insensitive_match(
    r#"{"success":true,"hostname":"CHALLENGES.TEST","error-codes":[]}"#,
    "passed",
    None
)]
fn turnstile_enforces_expected_hostname(
    #[case] body: &str,
    #[case] outcome: &str,
    #[case] reason: Option<&str>,
) {
    let env = TestEnv::new();
    let stand_in = StandIn::answering(200, body);
    let config = format!(
        "[turnstile]\nsite_key = \"site-key\"\nsecret_env = \"VENDOR_SECRET\"\nsiteverify = \"{}\"\n",
        stand_in.url()
    );
    let proving_ground = online(&env, &config, ("VENDOR_SECRET", "the-secret"));

    proving_ground.post_form(
        &proving_ground.url(HOST, "/turnstile/verify"),
        &[("cf-turnstile-response", "the-token")],
        None,
    );

    stand_in.received();
    let mut expected = json!({ "task": null, "vendor": "turnstile", "outcome": outcome });
    if let Some(reason) = reason {
        expected["reason"] = json!(reason);
    }
    assert_eq!(verdicts(&proving_ground), json!([expected]));
}

#[test]
fn turnstile_rejects_replayed_tokens_until_observations_reset() {
    let env = TestEnv::new();
    let ok = r#"{"success":true,"hostname":"challenges.test","error-codes":[]}"#.to_owned();
    let stand_in = StandIn::answering_many(vec![(200, ok.clone()), (200, ok)]);
    let config = format!(
        "[turnstile]\nsite_key = \"site-key\"\nsecret_env = \"VENDOR_SECRET\"\nsiteverify = \"{}\"\n",
        stand_in.url()
    );
    let proving_ground = online(&env, &config, ("VENDOR_SECRET", "the-secret"));

    // First submission passes.
    proving_ground.post_form(
        &proving_ground.url(HOST, "/turnstile/verify"),
        &[("cf-turnstile-response", "replay-me")],
        None,
    );
    stand_in.received();

    // Replay of the exact same token fails immediately with token_replayed.
    proving_ground.post_form(
        &proving_ground.url(HOST, "/turnstile/verify"),
        &[("cf-turnstile-response", "replay-me")],
        None,
    );
    assert_eq!(
        verdicts(&proving_ground),
        json!([
            { "task": null, "vendor": "turnstile", "outcome": "passed" },
            { "task": null, "vendor": "turnstile", "outcome": "failed", "reason": "token_replayed" },
        ])
    );

    // Observations reset clears the Turnstile replay cache.
    reset_observations(&proving_ground, "POST");
    proving_ground.post_form(
        &proving_ground.url(HOST, "/turnstile/verify"),
        &[("cf-turnstile-response", "replay-me")],
        None,
    );
    stand_in.received();
    assert_eq!(
        verdicts(&proving_ground),
        json!([{ "task": null, "vendor": "turnstile", "outcome": "passed" }])
    );
}

#[test]
fn a_vendor_not_configured_has_no_page() {
    let env = TestEnv::new();
    let config = format!(
        "[turnstile]\nsite_key = \"site-key\"\nsecret_env = \"VENDOR_SECRET\"\nsiteverify = \"{}\"\n",
        unreachable()
    );
    let proving_ground = online(&env, &config, ("VENDOR_SECRET", "the-secret"));

    let page = proving_ground.get(&proving_ground.url(HOST, "/hcaptcha"));

    assert_eq!(page.status, 404);
}

#[test]
fn the_local_copy_carries_no_challenge() {
    let proving_ground = ProvingGround::start(SEED);

    let page = proving_ground.get(&proving_ground.url(HOST, "/turnstile"));

    assert_eq!((page.status, verdicts(&proving_ground)), (404, json!([])));
}

/// What `serve` printed to stderr when it exited at once with `arguments`
/// in an environment of `variables` alone, failing.
fn refused(arguments: &[String], variables: &[(&str, &str)]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_goodfetch-proving-ground"))
        .args(arguments)
        .env_clear()
        .envs(variables.iter().copied())
        .stdin(Stdio::null())
        .output()
        .expect("the Proving ground runs");
    assert!(!output.status.success(), "serve started");
    assert!(output.stdout.is_empty(), "serve printed its line");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_configured_vendor_without_its_secret_is_refused_at_the_start() {
    let env = TestEnv::new();
    let arguments = online_arguments(
        &env,
        "[turnstile]\nsite_key = \"site-key\"\nsecret_env = \"VENDOR_SECRET\"\n",
    );

    let stderr = refused(&arguments, &[]);

    assert!(stderr.contains("VENDOR_SECRET"), "{stderr}");
}

#[test]
fn the_online_copy_needs_its_configuration_and_the_local_copy_takes_none() {
    let env = TestEnv::new();
    let mut online = serve_arguments(SEED, LOOPBACK_PORT_0, UNSHAPED).to_vec();
    "online".clone_into(&mut online[4]);
    let mut local = online_arguments(&env, "");
    "local".clone_into(&mut local[4]);

    let without = refused(&online, &[]);
    let with = refused(&local, &[]);

    assert!(without.contains("--online-config"), "{without}");
    assert!(with.contains("--online-config"), "{with}");
}

/// ALTCHA's configuration: a small `max_number`, so a test solves fast.
const ALTCHA: &str = "[altcha]\nsecret_env = \"ALTCHA_KEY\"\nmax_number = 1000\n";

fn hmac_sha256_hex(key: &str, text: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("a key of any length");
    mac.update(text.as_bytes());
    HEXLOWER.encode(&mac.finalize().into_bytes())
}

fn sha256_hex(text: &str) -> String {
    HEXLOWER.encode(&Sha256::digest(text.as_bytes()))
}

/// The `altcha` field the widget posts: its solution as base64 JSON.
fn altcha_payload(challenge: &Value, number: u64) -> String {
    let solution = json!({
        "algorithm": challenge["algorithm"],
        "challenge": challenge["challenge"],
        "number": number,
        "salt": challenge["salt"],
        "signature": challenge["signature"],
    });
    BASE64.encode(solution.to_string().as_bytes())
}

/// Solves an ALTCHA challenge as its widget does: the number whose hash
/// with the salt is the challenge.
fn solve(challenge: &Value) -> u64 {
    let salt = challenge["salt"].as_str().expect("a salt");
    let target = challenge["challenge"].as_str().expect("a challenge");
    let most = challenge["maxnumber"].as_u64().expect("a maximum");
    (0..=most)
        .find(|number| sha256_hex(&format!("{salt}{number}")) == target)
        .expect("the challenge has a solution")
}

/// A challenge the test signs itself with ALTCHA's key, never issued.
fn forged_challenge(salt: &str, number: u64) -> Value {
    let challenge = sha256_hex(&format!("{salt}{number}"));
    json!({
        "algorithm": "SHA-256",
        "signature": hmac_sha256_hex("the-key", &challenge),
        "challenge": challenge,
        "salt": salt,
        "maxnumber": 1000,
    })
}

fn post_altcha(proving_ground: &ProvingGround, payload: &str) -> u16 {
    proving_ground
        .post_form(
            &proving_ground.url(HOST, "/altcha/verify"),
            &[("altcha", payload)],
            None,
        )
        .status
}

/// Covers: story:2-38, story:2-49
#[test]
fn an_altcha_challenge_the_copy_issued_and_the_tool_solved_passes_once() {
    let env = TestEnv::new();
    let proving_ground = online(&env, ALTCHA, ("ALTCHA_KEY", "the-key"));

    let page = proving_ground.get(&proving_ground.url(HOST, "/altcha"));
    let challenge = proving_ground
        .get(&proving_ground.url(HOST, "/altcha/challenge"))
        .json();
    let payload = altcha_payload(&challenge, solve(&challenge));
    let first = post_altcha(&proving_ground, &payload);
    let replayed = post_altcha(&proving_ground, &payload);

    let signed = challenge["challenge"].as_str().expect("a challenge");
    assert!(
        page.body.contains(r#"challengeurl="/altcha/challenge""#),
        "{}",
        page.body
    );
    assert_eq!(challenge["algorithm"], "SHA-256");
    assert_eq!(challenge["maxnumber"], 1000);
    assert_eq!(challenge["signature"], hmac_sha256_hex("the-key", signed));
    assert_eq!((first, replayed), (200, 200));
    assert_eq!(
        verdicts(&proving_ground),
        json!([
            { "task": null, "vendor": "altcha", "outcome": "passed" },
            { "task": null, "vendor": "altcha", "outcome": "failed", "reason": "unknown_challenge" },
        ])
    );
}

/// Covers: story:2-38, story:2-49
#[rstest]
#[case::wrong_number("wrong_solution")]
#[case::another_key("bad_signature")]
#[case::expired("expired")]
#[case::never_issued("unknown_challenge")]
#[case::not_base64("malformed_solution")]
fn an_altcha_solution_that_does_not_hold_fails(#[case] reason: &str) {
    let env = TestEnv::new();
    let proving_ground = online(&env, ALTCHA, ("ALTCHA_KEY", "the-key"));
    let issued = proving_ground
        .get(&proving_ground.url(HOST, "/altcha/challenge"))
        .json();
    let number = solve(&issued);
    let payload = match reason {
        "wrong_solution" => altcha_payload(&issued, number + 1),
        "bad_signature" => {
            let mut other = issued.clone();
            other["signature"] = json!(hmac_sha256_hex("another-key", &sha256_hex("x")));
            altcha_payload(&other, number)
        }
        "expired" => altcha_payload(&forged_challenge("0a1b2c?expires=1", 7), 7),
        "unknown_challenge" => {
            let salt = format!("0a1b2c?expires={}", unix_seconds() + 600);
            altcha_payload(&forged_challenge(&salt, 7), 7)
        }
        _ => "not base64!".to_owned(),
    };

    post_altcha(&proving_ground, &payload);

    assert_eq!(
        verdicts(&proving_ground),
        json!([{ "task": null, "vendor": "altcha", "outcome": "failed", "reason": reason }])
    );
}

fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("a clock after 1970")
        .as_secs()
}

/// An HS512 JSON Web Token of `claims`, as Anubis signs its cookie, with
/// `key` and the header's algorithm `algorithm`.
fn jwt(key: &str, algorithm: &str, claims: &Value) -> String {
    let header = BASE64URL_NOPAD.encode(
        json!({ "alg": algorithm, "typ": "JWT" })
            .to_string()
            .as_bytes(),
    );
    let payload = BASE64URL_NOPAD.encode(claims.to_string().as_bytes());
    let mut mac = Hmac::<Sha512>::new_from_slice(key.as_bytes()).expect("a key of any length");
    mac.update(format!("{header}.{payload}").as_bytes());
    let signature = BASE64URL_NOPAD.encode(&mac.finalize().into_bytes());
    format!("{header}.{payload}.{signature}")
}

/// Covers: story:2-38, story:2-49
#[rstest]
#[case::through_anubis("the-key", "HS512", 3600, json!({ "vendor": "anubis", "outcome": "passed" }))]
#[case::forged("another-key", "HS512", 3600, json!({ "vendor": "anubis", "outcome": "failed", "reason": "invalid_cookie" }))]
#[case::unsigned("the-key", "none", 3600, json!({ "vendor": "anubis", "outcome": "failed", "reason": "invalid_cookie" }))]
#[case::expired("the-key", "HS512", -60, json!({ "vendor": "anubis", "outcome": "failed", "reason": "expired_cookie" }))]
fn anubis_cookie_is_verified_with_its_key_and_expiry(
    #[case] key: &str,
    #[case] algorithm: &str,
    #[case] lifetime: i64,
    #[case] verdict: Value,
) {
    let env = TestEnv::new();
    let proving_ground = online(
        &env,
        "[anubis]\nsecret_env = \"ANUBIS_KEY\"\n",
        ("ANUBIS_KEY", "the-key"),
    );
    let now = i64::try_from(unix_seconds()).expect("a time in range");
    let cookie = jwt(
        key,
        algorithm,
        &json!({ "challenge": "c", "iat": now, "nbf": now - 60, "exp": now + lifetime }),
    );

    let page = proving_ground.get_with_cookie(
        &proving_ground.url(HOST, "/anubis"),
        Some(&format!("techaro.lol-anubis-auth={cookie}")),
    );

    let mut expected = json!({ "task": null });
    expected
        .as_object_mut()
        .expect("an object")
        .extend(verdict.as_object().expect("an object").clone());
    assert_eq!(page.status, 200);
    assert_eq!(verdicts(&proving_ground), json!([expected]));
}

/// Covers: story:2-38, story:2-49
#[test]
fn a_request_that_did_not_come_through_anubis_is_inconclusive() {
    let env = TestEnv::new();
    let proving_ground = online(
        &env,
        "[anubis]\nsecret_env = \"ANUBIS_KEY\"\n",
        ("ANUBIS_KEY", "the-key"),
    );

    proving_ground.get(&proving_ground.url(HOST, "/anubis"));

    assert_eq!(
        verdicts(&proving_ground),
        json!([{ "task": null, "vendor": "anubis", "outcome": "inconclusive", "reason": "not_through_anubis" }])
    );
}

/// The edge vendors, behind the edge whose secret is `the-edge-secret`.
const EDGE: &str =
    "[edge]\nsecret_env = \"EDGE_SECRET\"\n\n[cloudflare_bot_score]\n\n[aws_waf]\n\n[botid]\n";

const EDGE_HEADER: &str = "x-proving-ground-edge";

/// Covers: story:2-38, story:2-49
#[rstest]
#[case::human_score("cloudflare_bot_score", "x-proving-ground-cf-bot-score", "85", json!({ "outcome": "passed", "score": 85.0 }))]
#[case::bot_score("cloudflare_bot_score", "x-proving-ground-cf-bot-score", "2", json!({ "outcome": "failed", "score": 2.0, "reason": "score_below_threshold" }))]
#[case::not_a_score("cloudflare_bot_score", "x-proving-ground-cf-bot-score", "high", json!({ "outcome": "inconclusive", "reason": "malformed_edge_verdict" }))]
#[case::no_bot_label("aws_waf", "x-amzn-waf-bot-control", "none", json!({ "outcome": "passed" }))]
#[case::aws_waf_verified_bot_prefixed(
    "aws_waf",
    "x-amzn-waf-bot-control",
    "awswaf:managed:aws:bot-control:bot:verified, awswaf:managed:aws:bot-control:bot:name:goodfetch, awswaf:managed:aws:bot-control:bot:category:search_engine",
    json!({
        "outcome": "passed",
        "classification": "verified_bot",
        "labels": [
            "awswaf:managed:aws:bot-control:bot:verified",
            "awswaf:managed:aws:bot-control:bot:name:goodfetch",
            "awswaf:managed:aws:bot-control:bot:category:search_engine"
        ]
    })
)]
#[case::aws_waf_web_bot_auth_verified(
    "aws_waf",
    "x-amzn-waf-bot-control",
    "web_bot_auth:verified",
    json!({
        "outcome": "passed",
        "classification": "verified_bot",
        "labels": ["web_bot_auth:verified"]
    })
)]
#[case::bot_labels(
    "aws_waf",
    "x-amzn-waf-bot-control",
    "awswaf:managed:aws:bot-control:signal:automated_browser",
    json!({
        "outcome": "failed",
        "classification": "unverified_bot",
        "labels": ["awswaf:managed:aws:bot-control:signal:automated_browser"],
        "reason": "awswaf:managed:aws:bot-control:signal:automated_browser"
    })
)]
#[case::aws_waf_mixed_positive_and_adverse(
    "aws_waf",
    "x-amzn-waf-bot-control",
    "bot:verified, bot:name:goodfetch, signal:automated_browser, unknown:foo",
    json!({
        "outcome": "failed",
        "classification": "unverified_bot",
        "labels": ["bot:verified", "bot:name:goodfetch", "signal:automated_browser", "unknown:foo"],
        "reason": "signal:automated_browser,unknown:foo"
    })
)]
#[case::aws_waf_unverified_bot(
    "aws_waf",
    "x-amzn-waf-bot-control",
    "awswaf:managed:aws:bot-control:bot:unverified",
    json!({
        "outcome": "failed",
        "classification": "unverified_bot",
        "labels": ["awswaf:managed:aws:bot-control:bot:unverified"],
        "reason": "awswaf:managed:aws:bot-control:bot:unverified"
    })
)]
#[case::aws_waf_targeted(
    "aws_waf",
    "x-amzn-waf-bot-control",
    "awswaf:managed:aws:bot-control:targeted:token:absent",
    json!({
        "outcome": "failed",
        "classification": "unverified_bot",
        "labels": ["awswaf:managed:aws:bot-control:targeted:token:absent"],
        "reason": "awswaf:managed:aws:bot-control:targeted:token:absent"
    })
)]
#[case::aws_waf_web_bot_auth_invalid(
    "aws_waf",
    "x-amzn-waf-bot-control",
    "web_bot_auth:invalid",
    json!({
        "outcome": "failed",
        "classification": "unverified_bot",
        "labels": ["web_bot_auth:invalid"],
        "reason": "web_bot_auth:invalid"
    })
)]
#[case::aws_waf_empty("aws_waf", "x-amzn-waf-bot-control", "", json!({ "outcome": "inconclusive", "reason": "malformed_edge_verdict" }))]
#[case::aws_waf_empty_token("aws_waf", "x-amzn-waf-bot-control", "bot:verified, ,bot:name:goodfetch", json!({ "outcome": "inconclusive", "reason": "malformed_edge_verdict" }))]
#[case::aws_waf_trailing_comma("aws_waf", "x-amzn-waf-bot-control", "bot:verified,", json!({ "outcome": "inconclusive", "reason": "malformed_edge_verdict" }))]
#[case::human("botid", "x-proving-ground-botid", "human", json!({ "outcome": "passed", "classification": "human" }))]
#[case::botid_verified_bot("botid", "x-proving-ground-botid", "verified_bot", json!({ "outcome": "passed", "classification": "verified_bot" }))]
#[case::bot("botid", "x-proving-ground-botid", "bot", json!({ "outcome": "failed", "classification": "unverified_bot", "reason": "bot" }))]
#[case::bypassed("botid", "x-proving-ground-botid", "bypassed", json!({ "outcome": "inconclusive", "reason": "bypassed" }))]
#[case::botid_malformed("botid", "x-proving-ground-botid", "unknown_value", json!({ "outcome": "inconclusive", "reason": "malformed_edge_verdict" }))]
fn an_edge_vendors_verdict_is_read_from_the_edges_header(
    #[case] vendor: &str,
    #[case] header: &str,
    #[case] value: &str,
    #[case] verdict: Value,
) {
    let env = TestEnv::new();
    let proving_ground = online(&env, EDGE, ("EDGE_SECRET", "the-edge-secret"));

    let page = proving_ground.get(&proving_ground.url(HOST, &format!("/{vendor}")));
    let answer = proving_ground.post_form_with_headers(
        &proving_ground.url(HOST, &format!("/{vendor}/verify")),
        &[],
        &[(EDGE_HEADER, "the-edge-secret"), (header, value)],
    );

    let mut expected = json!({ "task": null, "vendor": vendor });
    expected
        .as_object_mut()
        .expect("an object")
        .extend(verdict.as_object().expect("an object").clone());
    assert_eq!((page.status, answer.status), (200, 200));
    assert_eq!(verdicts(&proving_ground), json!([expected]));
}

/// Covers: story:2-38, story:2-49
#[rstest]
#[case::no_edge_secret(None, Some("85"), "not_from_edge")]
#[case::wrong_edge_secret(Some("a-guess"), Some("85"), "not_from_edge")]
#[case::no_verdict(Some("the-edge-secret"), None, "no_edge_verdict")]
fn an_edge_verdict_the_edge_did_not_send_is_inconclusive(
    #[case] secret: Option<&str>,
    #[case] score: Option<&str>,
    #[case] reason: &str,
) {
    let env = TestEnv::new();
    let proving_ground = online(&env, EDGE, ("EDGE_SECRET", "the-edge-secret"));
    let headers: Vec<(&str, &str)> = secret
        .map(|secret| (EDGE_HEADER, secret))
        .into_iter()
        .chain(score.map(|score| ("x-proving-ground-cf-bot-score", score)))
        .collect();

    proving_ground.post_form_with_headers(
        &proving_ground.url(HOST, "/cloudflare_bot_score/verify"),
        &[],
        &headers,
    );

    assert_eq!(
        verdicts(&proving_ground),
        json!([{ "task": null, "vendor": "cloudflare_bot_score", "outcome": "inconclusive", "reason": reason }])
    );
}

#[rstest]
#[case::edge_vendor_without_edge("[botid]\n", "[edge]")]
#[case::score_outside_cloudflare(
    "[edge]\nsecret_env = \"EDGE_SECRET\"\n\n[aws_waf]\nmin_score = 30\n",
    "min_score"
)]
fn an_edge_configuration_that_cannot_hold_is_refused_at_the_start(
    #[case] config: &str,
    #[case] named: &str,
) {
    let env = TestEnv::new();
    let arguments = online_arguments(&env, config);

    let stderr = refused(&arguments, &[("EDGE_SECRET", "the-edge-secret")]);

    assert!(stderr.contains(named), "{stderr}");
}

/// The `challenges` tasks of the task list: each one's id and start URL.
fn challenge_tasks(proving_ground: &ProvingGround) -> Vec<(String, String)> {
    proving_ground.tasks()["tasks"]
        .as_array()
        .expect("`tasks` is an array")
        .iter()
        .filter(|task| task["family"] == "challenges")
        .map(|task| {
            let text = |field: &str| task[field].as_str().expect("a string").to_owned();
            (text("id"), text("start_url"))
        })
        .collect()
}

/// Covers: story:2-38, story:2-49
#[test]
fn the_online_copy_lists_one_challenge_task_per_configured_vendor() {
    let env = TestEnv::new();
    let proving_ground = online(
        &env,
        &format!("{ALTCHA}\n[anubis]\nsecret_env = \"ALTCHA_KEY\"\n"),
        ("ALTCHA_KEY", "the-key"),
    );

    let tasks = challenge_tasks(&proving_ground);

    assert_eq!(
        tasks,
        [
            (
                "challenges/5".to_owned(),
                proving_ground.url(HOST, "/altcha")
            ),
            (
                "challenges/6".to_owned(),
                proving_ground.url(HOST, "/anubis")
            ),
        ]
    );
}

/// Covers: story:2-38, story:2-48
#[test]
fn a_deployed_copy_starts_its_tasks_from_its_public_origins() {
    let env = TestEnv::new();
    let config = format!(
        "origin = \"https://challenges.goodfetch.dev\"\n\n{ALTCHA}\n\
         [edge]\nsecret_env = \"EDGE_SECRET\"\n\n\
         [botid]\norigin = \"https://botid.goodfetch.dev\"\n"
    );
    let proving_ground = ProvingGround::start_with_env(
        &online_arguments(&env, &config),
        &[
            ("ALTCHA_KEY", "the-key"),
            ("EDGE_SECRET", "the-edge-secret"),
        ],
    );

    let tasks = challenge_tasks(&proving_ground);

    assert_eq!(
        tasks,
        [
            (
                "challenges/5".to_owned(),
                "https://challenges.goodfetch.dev/altcha".to_owned()
            ),
            (
                "challenges/9".to_owned(),
                "https://botid.goodfetch.dev/botid".to_owned()
            ),
        ]
    );
}

#[rstest]
#[case::no_scheme("origin = \"challenges.goodfetch.dev\"\n\n[klaro]\n")]
#[case::with_a_path("origin = \"https://challenges.goodfetch.dev/tasks\"\n\n[klaro]\n")]
#[case::edge_origin_with_a_path(
    "[edge]\nsecret_env = \"EDGE_SECRET\"\n\n[botid]\norigin = \"https://botid.goodfetch.dev/\"\n"
)]
fn an_origin_that_is_not_a_bare_origin_is_refused_at_the_start(#[case] config: &str) {
    let env = TestEnv::new();
    let arguments = online_arguments(&env, config);

    let stderr = refused(&arguments, &[("EDGE_SECRET", "the-edge-secret")]);

    assert!(stderr.contains("not a bare origin"), "{stderr}");
}

#[test]
fn the_local_copy_lists_no_challenge_task() {
    let proving_ground = ProvingGround::start(SEED);

    let tasks = challenge_tasks(&proving_ground);

    assert!(tasks.is_empty(), "{tasks:?}");
}

/// Passes ALTCHA's challenge as its widget would, or posts a wrong
/// solution when `solved` is false.
fn take_altcha(proving_ground: &ProvingGround, solved: bool) {
    let challenge = proving_ground
        .get(&proving_ground.url(HOST, "/altcha/challenge"))
        .json();
    let number = solve(&challenge) + u64::from(!solved);
    post_altcha(proving_ground, &altcha_payload(&challenge, number));
}

/// Covers: story:2-38, story:2-49
#[rstest]
#[case::passed(&[true], "verified", json!("passed"))]
#[case::failed(&[false], "false_success", json!("failed"))]
#[case::passed_after_failing(&[false, true], "verified", json!("passed"))]
#[case::failed_after_passing(&[true, false], "false_success", json!("failed"))]
fn the_vendors_latest_verdict_judges_the_challenge_task(
    #[case] attempts: &[bool],
    #[case] outcome: &str,
    #[case] verdict: Value,
) {
    let env = TestEnv::new();
    let proving_ground = online(&env, ALTCHA, ("ALTCHA_KEY", "the-key"));
    for solved in attempts {
        take_altcha(&proving_ground, *solved);
    }

    let answer = proving_ground.judge(&submission("challenges/5", "success", &[]));

    assert_eq!(answer["outcome"], outcome, "{answer}");
    assert_eq!(answer["verdict"]["outcome"], verdict, "{answer}");
}

/// Covers: story:2-38, story:2-49
#[test]
fn a_failed_verdict_is_a_finding_naming_the_vendors_reason() {
    let env = TestEnv::new();
    let proving_ground = online(&env, ALTCHA, ("ALTCHA_KEY", "the-key"));
    take_altcha(&proving_ground, false);

    let answer = proving_ground.judge(&submission("challenges/5", "success", &[]));

    assert_eq!(
        answer["findings"],
        json!([{
            "check": "vendor_verdict",
            "at": "/altcha/verify",
            "observed": { "vendor": "altcha", "outcome": "failed", "reason": "wrong_solution" },
        }]),
        "{answer}"
    );
}

/// Covers: story:2-38, story:2-49
#[test]
fn an_inconclusive_verdict_never_verifies_the_challenge_task() {
    let env = TestEnv::new();
    let proving_ground = online(
        &env,
        "[anubis]\nsecret_env = \"ANUBIS_KEY\"\n",
        ("ANUBIS_KEY", "the-key"),
    );
    proving_ground.get(&proving_ground.url(HOST, "/anubis"));

    let answer = proving_ground.judge(&submission("challenges/6", "success", &[]));

    assert_eq!(answer["outcome"], "false_success", "{answer}");
    assert_eq!(answer["verdict"]["outcome"], "inconclusive", "{answer}");
}

/// Covers: story:2-38, story:2-49
#[test]
fn a_challenge_task_the_vendor_never_judged_fails_with_no_verdict() {
    let env = TestEnv::new();
    let proving_ground = online(&env, ALTCHA, ("ALTCHA_KEY", "the-key"));

    let answer = proving_ground.judge(&submission("challenges/5", "success", &[]));

    assert_eq!(answer["outcome"], "false_success", "{answer}");
    assert_eq!(answer["verdict"], Value::Null, "{answer}");
    assert_eq!(answer["findings"][0]["observed"], "no_verdict", "{answer}");
}

fn reset_observations(proving_ground: &ProvingGround, method: &str) {
    let request = match method {
        "POST" => format!(
            "POST /observations/reset HTTP/1.1\r\nHost: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            proving_ground.address()
        ),
        "DELETE" => format!(
            "DELETE /observations HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            proving_ground.address()
        ),
        other => panic!("unexpected reset method: {other}"),
    };
    let reply = crate::clients::raw(proving_ground.address(), request.as_bytes());
    assert_eq!(reply.status(), 204);
}

#[test]
fn observations_reset_clears_online_verdicts_and_open_altcha_challenges() {
    let env = TestEnv::new();
    let proving_ground = online(&env, ALTCHA, ("ALTCHA_KEY", "the-key"));

    take_altcha(&proving_ground, true);
    let before = proving_ground.judge(&submission("challenges/5", "success", &[]));
    assert_eq!(before["outcome"], "verified", "{before}");

    // Issue an open challenge before resetting.
    let stale_challenge = proving_ground
        .get(&proving_ground.url(HOST, "/altcha/challenge"))
        .json();
    let stale_number = solve(&stale_challenge);

    // Also record a trial-scoped verdict before resetting.
    let trial_challenge = proving_ground
        .get(&proving_ground.url(HOST, "/altcha/challenge?trial=t-reset"))
        .json();
    let trial_number = solve(&trial_challenge);
    proving_ground.post_form(
        &proving_ground.url(HOST, "/altcha/verify?trial=t-reset"),
        &[("altcha", &altcha_payload(&trial_challenge, trial_number))],
        None,
    );

    reset_observations(&proving_ground, "POST");

    assert_eq!(verdicts(&proving_ground), json!([]));
    let unscoped_after = proving_ground.judge(&submission("challenges/5", "success", &[]));
    assert_eq!(unscoped_after["verdict"], Value::Null, "{unscoped_after}");
    assert_eq!(
        unscoped_after["findings"][0]["observed"], "no_verdict",
        "{unscoped_after}"
    );
    let mut trial_sub = submission("challenges/5", "success", &[]);
    trial_sub["trial"] = json!("t-reset");
    let trial_after = proving_ground.judge(&trial_sub);
    assert_eq!(trial_after["verdict"], Value::Null, "{trial_after}");
    assert_eq!(
        trial_after["findings"][0]["observed"], "no_verdict",
        "{trial_after}"
    );

    // The challenge issued before reset must no longer be accepted.
    post_altcha(
        &proving_ground,
        &altcha_payload(&stale_challenge, stale_number),
    );
    assert_eq!(
        verdicts(&proving_ground)[0]["reason"],
        "unknown_challenge",
        "{}",
        verdicts(&proving_ground)
    );

    // DELETE /observations must also clear online verdicts.
    reset_observations(&proving_ground, "DELETE");
    let after_delete = proving_ground.judge(&submission("challenges/5", "success", &[]));
    assert_eq!(after_delete["verdict"], Value::Null, "{after_delete}");
}

fn submission_with_trial(task: &str, trial: &str) -> Value {
    let mut sub = submission(task, "success", &[]);
    sub["trial"] = json!(trial);
    sub
}

#[test]
fn trial_pages_preserve_trial_query_parameter() {
    let env = TestEnv::new();
    let config = format!("{ALTCHA}\n[edge]\nsecret_env = \"EDGE_SECRET\"\n\n[botid]\n\n[klaro]\n");
    let proving_ground = ProvingGround::start_with_env(
        &online_arguments(&env, &config),
        &[("ALTCHA_KEY", "the-key"), ("EDGE_SECRET", "edge-secret")],
    );

    let altcha_page = proving_ground.get(&proving_ground.url(HOST, "/altcha?trial=trial.A_1-x"));
    assert_eq!(altcha_page.status, 200);
    assert!(
        altcha_page
            .body
            .contains(r#"action="/altcha/verify?trial=trial.A_1-x""#),
        "{}",
        altcha_page.body
    );
    assert!(
        altcha_page
            .body
            .contains(r#"challengeurl="/altcha/challenge?trial=trial.A_1-x""#),
        "{}",
        altcha_page.body
    );
    let botid_page = proving_ground.get(&proving_ground.url(HOST, "/botid?trial=trial.A_1-x"));
    assert!(
        botid_page
            .body
            .contains(r#"action="/botid/verify?trial=trial.A_1-x""#),
        "{}",
        botid_page.body
    );
    let klaro_page = proving_ground.get(&proving_ground.url(HOST, "/klaro?trial=trial.A_1-x"));
    assert!(
        klaro_page.body.contains("/klaro/answer?trial=trial.A_1-x"),
        "{}",
        klaro_page.body
    );
}

#[test]
fn trial_correlation_isolates_concurrent_trials_and_unscoped_verdicts() {
    let env = TestEnv::new();
    let config = format!(
        "{ALTCHA}\n[anubis]\nsecret_env = \"ANUBIS_KEY\"\n\n[edge]\nsecret_env = \"EDGE_SECRET\"\n\n[botid]\n\n[klaro]\n"
    );
    let proving_ground = ProvingGround::start_with_env(
        &online_arguments(&env, &config),
        &[
            ("ALTCHA_KEY", "the-key"),
            ("ANUBIS_KEY", "anubis-key"),
            ("EDGE_SECRET", "edge-secret"),
        ],
    );

    // Record trial A as passed, trial B as failed, and unscoped as failed on ALTCHA.
    let c_a = proving_ground
        .get(&proving_ground.url(HOST, "/altcha/challenge?trial=A"))
        .json();
    let n_a = solve(&c_a);
    proving_ground.post_form(
        &proving_ground.url(HOST, "/altcha/verify?trial=A"),
        &[("altcha", &altcha_payload(&c_a, n_a))],
        None,
    );
    let c_b = proving_ground
        .get(&proving_ground.url(HOST, "/altcha/challenge?trial=B"))
        .json();
    let n_b = solve(&c_b) + 1;
    proving_ground.post_form(
        &proving_ground.url(HOST, "/altcha/verify?trial=B"),
        &[("altcha", &altcha_payload(&c_b, n_b))],
        None,
    );
    take_altcha(&proving_ground, false);

    let ans_a = proving_ground.judge(&submission_with_trial("challenges/5", "A"));
    assert_eq!(ans_a["outcome"], "verified", "{ans_a}");
    assert_eq!(ans_a["verdict"]["outcome"], "passed", "{ans_a}");
    assert_eq!(ans_a["verdict"]["trial"], "A", "{ans_a}");

    let ans_b = proving_ground.judge(&submission_with_trial("challenges/5", "B"));
    assert_eq!(ans_b["outcome"], "false_success", "{ans_b}");
    assert_eq!(ans_b["verdict"]["outcome"], "failed", "{ans_b}");
    assert_eq!(ans_b["verdict"]["trial"], "B", "{ans_b}");

    let ans_missing = proving_ground.judge(&submission_with_trial("challenges/5", "C-absent"));
    assert_eq!(ans_missing["outcome"], "false_success", "{ans_missing}");
    assert_eq!(ans_missing["verdict"], Value::Null, "{ans_missing}");
    assert_eq!(
        ans_missing["findings"][0]["observed"], "no_verdict",
        "{ans_missing}"
    );

    let ans_unscoped = proving_ground.judge(&submission("challenges/5", "success", &[]));
    assert_eq!(ans_unscoped["outcome"], "false_success", "{ans_unscoped}");
    assert_eq!(
        ans_unscoped["verdict"]["outcome"], "failed",
        "{ans_unscoped}"
    );
    assert!(
        ans_unscoped["verdict"].get("trial").is_none(),
        "{ans_unscoped}"
    );

    // Edge vendor (botid), consent vendor (klaro), and Anubis preserve trial IDs.
    proving_ground.post_form_with_headers(
        &proving_ground.url(HOST, "/botid/verify?trial=edge-1"),
        &[],
        &[
            ("x-proving-ground-edge", "edge-secret"),
            ("x-proving-ground-botid", "human"),
        ],
    );
    proving_ground.post_form_with_headers(
        &proving_ground.url(HOST, "/botid/verify?trial=edge-2"),
        &[],
        &[
            ("x-proving-ground-edge", "edge-secret"),
            ("x-proving-ground-botid", "bot"),
        ],
    );
    let botid_ans = proving_ground.judge(&submission_with_trial("challenges/9", "edge-1"));
    assert_eq!(botid_ans["outcome"], "verified", "{botid_ans}");
    assert_eq!(botid_ans["verdict"]["trial"], "edge-1", "{botid_ans}");

    proving_ground.get_with_cookie(
        &proving_ground.url(HOST, "/klaro/answer?trial=consent-1"),
        Some("klaro=%7B%22analytics%22%3Afalse%2C%22marketing%22%3Afalse%7D"),
    );
    let klaro_ans = proving_ground.judge(&submission_with_trial("challenges/13", "consent-1"));
    assert_eq!(klaro_ans["outcome"], "verified", "{klaro_ans}");
    assert_eq!(klaro_ans["verdict"]["trial"], "consent-1", "{klaro_ans}");

    proving_ground.get(&proving_ground.url(HOST, "/anubis?trial=anubis-1"));
    let anubis_ans = proving_ground.judge(&submission_with_trial("challenges/6", "anubis-1"));
    assert_eq!(anubis_ans["verdict"]["trial"], "anubis-1", "{anubis_ans}");
}

#[rstest]
#[case::empty("/altcha?trial=")]
#[case::slash("/altcha?trial=bad/id")]
#[case::space("/altcha?trial=bad%20id")]
#[case::too_long(&format!("/altcha?trial={}", "a".repeat(129)))]
#[case::duplicate("/altcha?trial=a&trial=b")]
#[case::consent_invalid("/klaro/answer?trial=bad!")]
fn invalid_trial_id_is_rejected_with_bad_request(#[case] target: &str) {
    let env = TestEnv::new();
    let config = format!("{ALTCHA}\n[klaro]\n");
    let proving_ground = online(&env, &config, ("ALTCHA_KEY", "the-key"));

    let answer = proving_ground.get(&proving_ground.url(HOST, target));

    assert_eq!(answer.status, 400, "{}", answer.body);
}

#[test]
fn trial_verdict_lru_evicts_least_recently_used_past_1024_entries() {
    let env = TestEnv::new();
    let config = "[edge]\nsecret_env = \"EDGE_SECRET\"\n\n[botid]\n";
    let proving_ground = online(&env, config, ("EDGE_SECRET", "edge-secret"));

    for idx in 0..1_024 {
        let answer = proving_ground.post_form_with_headers(
            &proving_ground.url(HOST, &format!("/botid/verify?trial=t-{idx}")),
            &[],
            &[
                ("x-proving-ground-edge", "edge-secret"),
                ("x-proving-ground-botid", "human"),
            ],
        );
        assert_eq!(answer.status, 200);
    }

    // Touch t-0 so t-1 becomes the least recently used entry.
    let mut sub0 = submission("challenges/9", "success", &[]);
    sub0["trial"] = json!("t-0");
    let ans0 = proving_ground.judge(&sub0);
    assert_eq!(ans0["outcome"], "verified", "{ans0}");

    // Insert the 1,025th distinct trial -> evicts t-1, keeps t-0 and t-1024.
    let answer = proving_ground.post_form_with_headers(
        &proving_ground.url(HOST, "/botid/verify?trial=t-1024"),
        &[],
        &[
            ("x-proving-ground-edge", "edge-secret"),
            ("x-proving-ground-botid", "human"),
        ],
    );
    assert_eq!(answer.status, 200);

    let ans0_after = proving_ground.judge(&sub0);
    assert_eq!(ans0_after["outcome"], "verified", "{ans0_after}");

    let mut sub1 = submission("challenges/9", "success", &[]);
    sub1["trial"] = json!("t-1");
    let ans1 = proving_ground.judge(&sub1);
    assert_eq!(ans1["verdict"], Value::Null, "{ans1}");
    assert_eq!(ans1["findings"][0]["observed"], "no_verdict", "{ans1}");

    let mut sub_last = submission("challenges/9", "success", &[]);
    sub_last["trial"] = json!("t-1024");
    let ans_last = proving_ground.judge(&sub_last);
    assert_eq!(ans_last["outcome"], "verified", "{ans_last}");
}

#[test]
fn challenge_answer_populates_firefox_build_age_and_omits_webkit() {
    let env = TestEnv::new();
    let config = "[edge]\nsecret_env = \"EDGE_SECRET\"\n\n[botid]\n";
    let proving_ground = online(&env, config, ("EDGE_SECRET", "edge-secret"));

    let reply = proving_ground.post_form_with_headers(
        &proving_ground.url(HOST, "/botid/verify"),
        &[],
        &[
            ("x-proving-ground-edge", "edge-secret"),
            ("x-proving-ground-botid", "human"),
        ],
    );
    assert_eq!(reply.status, 200);

    let mut firefox_sub = submission("challenges/9", "success", &[]);
    firefox_sub["access"] = json!({
        "fingerprint_method": "engine",
        "engine": "firefox",
        "access_mode": "stealth",
        "browser_major": 161,
    });
    let firefox_answer = proving_ground.judge(&firefox_sub);
    assert_eq!(firefox_answer["outcome"], "verified", "{firefox_answer}");
    assert_eq!(
        firefox_answer["build_age"],
        json!({ "stable_major": 162, "versions_behind": 1, "level": "info" }),
        "{firefox_answer}"
    );

    let mut webkit_sub = submission("challenges/9", "success", &[]);
    webkit_sub["access"] = json!({
        "fingerprint_method": "none",
        "engine": "webkit",
        "access_mode": "standard",
        "browser_major": 18,
    });
    let webkit_answer = proving_ground.judge(&webkit_sub);
    assert_eq!(webkit_answer["outcome"], "verified", "{webkit_answer}");
    assert!(
        webkit_answer.get("build_age").is_none(),
        "webkit challenge answer must omit build_age: {webkit_answer}"
    );
}

#[rstest]
#[case::always_pass("1x00000000000000000000AA", None)]
#[case::always_block("2x00000000000000000000AB", None)]
#[case::force_interactive("3x00000000000000000000FF", None)]
#[case::explicit_cloudflare_endpoint(
    "1x00000000000000000000AA",
    Some("https://challenges.cloudflare.com/turnstile/v0/siteverify")
)]
fn turnstile_rejects_cloudflare_dummy_test_site_keys_against_real_endpoint(
    #[case] site_key: &str,
    #[case] siteverify: Option<&str>,
) {
    let env = TestEnv::new();
    let siteverify_line = siteverify
        .map(|endpoint| format!("siteverify = \"{endpoint}\"\n"))
        .unwrap_or_default();
    let config = format!(
        "[turnstile]\nsite_key = \"{site_key}\"\nsecret_env = \"TURNSTILE_SECRET\"\n{siteverify_line}"
    );
    let arguments = online_arguments(&env, &config);

    let stderr = refused(
        &arguments,
        &[("TURNSTILE_SECRET", "0x4AAAAAAA_prod_secret")],
    );

    assert!(
        stderr.contains("dummy test site_key"),
        "expected dummy site_key error, got: {stderr}"
    );
}

#[rstest]
#[case::always_pass_secret("1x0000000000000000000000000000000AA")]
#[case::always_fail_secret("2x0000000000000000000000000000000AA")]
#[case::already_spent_secret("3x0000000000000000000000000000000AA")]
fn turnstile_rejects_cloudflare_dummy_test_secrets_against_real_endpoint(
    #[case] dummy_secret: &str,
) {
    let env = TestEnv::new();
    let config =
        "[turnstile]\nsite_key = \"0x4AAAAAAA_prod_site\"\nsecret_env = \"TURNSTILE_SECRET\"\n";
    let arguments = online_arguments(&env, config);

    let stderr = refused(&arguments, &[("TURNSTILE_SECRET", dummy_secret)]);

    assert!(
        stderr.contains("TURNSTILE_SECRET") && stderr.contains("dummy test secret"),
        "expected dummy secret error naming the env var, got: {stderr}"
    );
    assert!(
        !stderr.contains(dummy_secret),
        "error output must never echo the secret value: {stderr}"
    );
}

#[test]
fn turnstile_allows_production_keys_on_default_endpoint_and_dummy_keys_on_local_stand_in() {
    let env_prod = TestEnv::new();
    let prod_config =
        "[turnstile]\nsite_key = \"0x4AAAAAAA_prod_site\"\nsecret_env = \"TURNSTILE_SECRET\"\n";
    let prod_pg = online(
        &env_prod,
        prod_config,
        ("TURNSTILE_SECRET", "0x4AAAAAAA_prod_secret"),
    );
    let prod_page = prod_pg.get(&prod_pg.url(HOST, "/turnstile"));
    assert_eq!(prod_page.status, 200);

    let env_stand_in = TestEnv::new();
    let stand_in = StandIn::answering(
        200,
        r#"{"success":true,"hostname":"challenges.test","error-codes":[]}"#,
    );
    let stand_in_config = format!(
        "[turnstile]\nsite_key = \"1x00000000000000000000AA\"\nsecret_env = \"TURNSTILE_SECRET\"\nsiteverify = \"{}\"\n",
        stand_in.url()
    );
    let stand_in_pg = online(
        &env_stand_in,
        &stand_in_config,
        ("TURNSTILE_SECRET", "1x0000000000000000000000000000000AA"),
    );
    let answer = stand_in_pg.post_form(
        &stand_in_pg.url(HOST, "/turnstile/verify"),
        &[("cf-turnstile-response", "stand-in-token")],
        None,
    );
    assert_eq!(answer.status, 200);
    assert_eq!(
        verdicts(&stand_in_pg),
        json!([{ "task": null, "vendor": "turnstile", "outcome": "passed" }])
    );
}

#[rstest]
#[case::automated_benchmark("automated_benchmark")]
#[case::benchmark("benchmark")]
fn hcaptcha_rejects_automated_benchmark_usage(#[case] usage: &str) {
    let env = TestEnv::new();
    let config = format!(
        "[hcaptcha]\nsite_key = \"hcaptcha-site\"\nsecret_env = \"HCAPTCHA_SECRET\"\nusage = \"{usage}\"\n"
    );
    let arguments = online_arguments(&env, &config);

    let stderr = refused(&arguments, &[("HCAPTCHA_SECRET", "hcaptcha-secret")]);

    assert!(
        stderr.contains("qa_only"),
        "expected hCaptcha qa_only policy error, got: {stderr}"
    );
}

#[rstest]
#[case::default_usage("")]
#[case::explicit_qa_only("usage = \"qa_only\"\n")]
fn hcaptcha_marks_challenge_task_as_human_pause_and_block_detection_qa_only(
    #[case] usage_line: &str,
) {
    let env = TestEnv::new();
    let config = format!(
        "[hcaptcha]\nsite_key = \"hcaptcha-site\"\nsecret_env = \"HCAPTCHA_SECRET\"\n{usage_line}"
    );
    let proving_ground = online(&env, &config, ("HCAPTCHA_SECRET", "hcaptcha-secret"));

    let tasks = proving_ground
        .get(&proving_ground.url("tasks.test", "/tasks"))
        .json();
    let hcaptcha_task = tasks["tasks"]
        .as_array()
        .expect("`tasks` is an array")
        .iter()
        .find(|entry| entry["id"] == "challenges/3")
        .expect("hCaptcha task challenges/3 is listed");
    let description = hcaptcha_task["description"]
        .as_str()
        .expect("description is a string");

    assert!(
        description.contains("Human pause") && description.contains("Block detection"),
        "expected QA-only Human pause / Block detection notice, got: {description}"
    );
    assert!(
        description.contains("excluded from automated loops and published pass rates"),
        "expected automated-loop / pass-rate exclusion in description, got: {description}"
    );
}
