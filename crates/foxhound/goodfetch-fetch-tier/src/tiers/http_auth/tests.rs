use crate::sync::{AtomicU64, Ordering};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::Arc;

use bytes::Bytes;
use data_encoding::{BASE64, HEXLOWER};
use goodfetch_engine::CallError;
use goodfetch_engine::known_certificates::{ExceptionKind, KeyHash};
use goodfetch_engine::mask::Scope;
use goodfetch_engine::settings::Values;
use goodfetch_engine::tls::ExceptionUsed;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::secrets::SecretInputRefusedReason;
use goodfetch_protocol::settings::SettingsLayer;
use rstest::rstest;
use serde_json::{Value, json};
use url::Url;

use super::{
    DigestAlgorithm, DigestChallenge, DigestQop, HttpAuth, SelectedChallenge, format_digest_header,
    md5, parse_challenges, select_challenge,
};
use crate::driver::{Fetched, Hop, Reuse, Sending, Sent, Transport, TransportFailure};
use crate::headers::Headers;
use crate::tiers::http_tier::SecretHopAccess;
use crate::tiers::tests::LiveRun;

struct TierStub(FetchTier);

impl Transport for TierStub {
    fn tier(&self) -> FetchTier {
        self.0.clone()
    }

    fn send<'a>(&'a self, _hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
        Box::pin(async { Err(TransportFailure::Other) })
    }
}

fn label_http_creds(entries: &Value) -> Values {
    let map = json!({ "session": { "http_credentials": entries } })
        .as_object()
        .cloned()
        .unwrap();
    Values::read(SettingsLayer::Run, &map, Product::Foxhound).unwrap()
}

fn run_http_creds(entries: &Value) -> Value {
    json!({ "session": { "http_credentials": entries } })
}

fn challenge_response(url: &Url, www_authenticate: &[&str]) -> Fetched {
    let mut headers = Headers::new();
    for value in www_authenticate {
        headers.push("WWW-Authenticate", *value);
    }
    Fetched {
        url: url.clone(),
        status: 401,
        headers,
        body: Bytes::new(),
        unaccepted: None,
        certificate_exception: None,
        origin: None,
        observed_at: None,
        forwarded: false,
        text: None,
        pass: None,
    }
}

fn ok_response(url: &Url) -> Fetched {
    Fetched {
        url: url.clone(),
        status: 200,
        headers: Headers::new(),
        body: Bytes::from_static(b"ok"),
        unaccepted: None,
        certificate_exception: None,
        origin: None,
        observed_at: None,
        forwarded: false,
        text: None,
        pass: None,
    }
}

#[rstest]
#[case::empty("", "d41d8cd98f00b204e9800998ecf8427e")]
#[case::a("a", "0cc175b9c0f1b6a831c399e269772661")]
#[case::abc("abc", "900150983cd24fb0d6963f7d28e17f72")]
#[case::message_digest("message digest", "f96b697d7cb7938d525a2f31aaf161d0")]
#[case::alphabet("abcdefghijklmnopqrstuvwxyz", "c3fcd3d76192e4007dfb496cca67e13b")]
#[case::alphanum(
    "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
    "d174ab98d277d9f5a5611c2c9f419d9f"
)]
#[case::digits_80(
    "12345678901234567890123456789012345678901234567890123456789012345678901234567890",
    "57edf4a22be3c955ac49da2e2107b67a"
)]
fn md5_matches_rfc_1321_test_vectors(#[case] input: &str, #[case] expected: &str) {
    assert_eq!(HEXLOWER.encode(&md5(input.as_bytes())), expected);
}

#[test]
fn digest_matches_rfc_2617_and_rfc_7616_vectors() {
    // RFC 2617 §3.5 / RFC 7616 §3.9.1 MD5 vector.
    let md5_challenge = DigestChallenge {
        realm: "testrealm@host.com".to_owned(),
        nonce: "dcd98b7102dd2f0e8b11d0f600bfb0c093".to_owned(),
        algorithm: DigestAlgorithm::Md5,
        explicit_algorithm: false,
        qop: DigestQop::Auth,
        opaque: Some("5ccc069c403ebaf9f0171e9517f40e41".to_owned()),
    };
    let header = format_digest_header(
        "Mufasa",
        "Circle Of Life",
        "GET",
        "/dir/index.html",
        &md5_challenge,
        Some("0a4f113b"),
    );
    assert!(
        header.contains("response=\"6629fae49393a05397450978507c4ef1\""),
        "unexpected MD5 digest header: {header}"
    );
    assert!(
        !header.contains("algorithm="),
        "omitted algorithm must not emit algorithm=: {header}"
    );
    assert!(
        header.contains("qop=auth, nc=00000001, cnonce=\"0a4f113b\""),
        "qop=auth and nc must be unquoted: {header}"
    );
    assert!(
        header.contains("opaque=\"5ccc069c403ebaf9f0171e9517f40e41\""),
        "opaque must be echoed: {header}"
    );

    // RFC 7616 §3.9.1 SHA-256 vector.
    let sha256_challenge = DigestChallenge {
        realm: "http-auth@example.org".to_owned(),
        nonce: "7ypf/xlj9XXwfDPEoM4URrv/xwf94BcCAzFZH4GiTo0v".to_owned(),
        algorithm: DigestAlgorithm::Sha256,
        explicit_algorithm: true,
        qop: DigestQop::Auth,
        opaque: Some("FQhe/qaU925kfnzjCev0ciny7QMkPqMAFRtzCUYo5tdS".to_owned()),
    };
    let header = format_digest_header(
        "Mufasa",
        "Circle of Life",
        "GET",
        "/dir/index.html",
        &sha256_challenge,
        Some("f2/wE4q74E6zIJEtWaHKaf5wv/H5QzzpXusqGemxURZJ"),
    );
    assert!(
        header.contains(
            "response=\"753927fa0e85d155564e2e272a28d1802ca10daf4496794697cf8db5856cb6c1\""
        ),
        "unexpected SHA-256 digest header: {header}"
    );
    assert!(
        header.contains("algorithm=SHA-256"),
        "explicit algorithm must be emitted: {header}"
    );
}

#[test]
fn digest_formats_legacy_no_qop_sess_and_quoted_escapes() {
    let legacy = DigestChallenge {
        realm: "a\"b\\c".to_owned(),
        nonce: "nonce123".to_owned(),
        algorithm: DigestAlgorithm::Md5,
        explicit_algorithm: true,
        qop: DigestQop::None,
        opaque: None,
    };
    let header = format_digest_header("u\"ser", "pass", "GET", "/path?x=1", &legacy, None);
    assert!(header.contains("username=\"u\\\"ser\""), "{header}");
    assert!(header.contains("realm=\"a\\\"b\\\\c\""), "{header}");
    assert!(header.contains("uri=\"/path?x=1\""), "{header}");
    assert!(header.contains("algorithm=MD5"), "{header}");
    assert!(!header.contains("qop="), "{header}");
    assert!(!header.contains("nc="), "{header}");
    assert!(!header.contains("cnonce="), "{header}");

    let sess = DigestChallenge {
        realm: "realm".to_owned(),
        nonce: "nonce".to_owned(),
        algorithm: DigestAlgorithm::Sha256Sess,
        explicit_algorithm: true,
        qop: DigestQop::Auth,
        opaque: None,
    };
    let sess_header =
        format_digest_header("alice", "pw", "POST", "/submit", &sess, Some("deadbeef"));
    assert!(
        sess_header.contains("algorithm=SHA-256-sess"),
        "{sess_header}"
    );
    assert!(sess_header.contains("cnonce=\"deadbeef\""), "{sess_header}");
}

#[test]
fn challenge_parser_handles_multi_challenge_token68_bare_schemes_and_escapes() {
    let parsed = parse_challenges(
        r#"Bearer, Negotiate YII/abc==, Basic realm="a, b=\"c\"", Digest realm="r, 1", nonce="n\"1", algorithm=SHA-256, qop="auth-int, auth", opaque="op\\1""#,
    );
    assert_eq!(parsed.len(), 4, "{parsed:?}");
    assert_eq!(parsed[0].scheme, "Bearer");
    assert!(parsed[0].params.is_empty());
    assert_eq!(parsed[1].scheme, "Negotiate");
    assert!(parsed[1].params.is_empty());
    assert_eq!(parsed[2].scheme, "Basic");
    assert_eq!(
        parsed[2].params.get("realm").map(String::as_str),
        Some("a, b=\"c\"")
    );
    assert_eq!(parsed[3].scheme, "Digest");
    assert_eq!(
        parsed[3].params.get("realm").map(String::as_str),
        Some("r, 1")
    );
    assert_eq!(
        parsed[3].params.get("nonce").map(String::as_str),
        Some("n\"1")
    );
    assert_eq!(
        parsed[3].params.get("algorithm").map(String::as_str),
        Some("SHA-256")
    );
    assert_eq!(
        parsed[3].params.get("opaque").map(String::as_str),
        Some("op\\1")
    );

    // Malformed / unterminated quoted strings never panic or loop.
    let _ = parse_challenges("Digest realm=\"unterminated");
    let _ = parse_challenges(",,,===,,, Basic");
    assert_eq!(parse_challenges(",,,===,,, Basic").len(), 1);
}

#[test]
fn select_challenge_prefers_sha256_digest_over_md5_over_basic_and_rejects_auth_int_only() {
    // SHA-256 wins over MD5 and Basic across multiple headers.
    let mut headers = Headers::new();
    headers.push("WWW-Authenticate", "Basic realm=\"b\"");
    headers.push(
        "WWW-Authenticate",
        "Digest realm=\"m\", nonce=\"n1\", algorithm=MD5, qop=\"auth\"",
    );
    headers.push(
        "WWW-Authenticate",
        "Digest realm=\"s\", nonce=\"n2\", algorithm=SHA-256, qop=\"auth\"",
    );
    match select_challenge(&headers) {
        Some(SelectedChallenge::Digest(d)) => {
            assert_eq!(d.algorithm, DigestAlgorithm::Sha256);
            assert_eq!(d.nonce, "n2");
        }
        other => panic!("expected SHA-256 Digest, got {other:?}"),
    }

    // auth-int-only Digest is rejected and falls back to Basic.
    let mut headers = Headers::new();
    headers.push(
        "WWW-Authenticate",
        "Digest realm=\"r\", nonce=\"n1\", qop=\"auth-int\", Basic realm=\"b\"",
    );
    assert_eq!(select_challenge(&headers), Some(SelectedChallenge::Basic));

    // Unsupported algorithm + auth-int-only with no Basic returns None.
    let mut headers = Headers::new();
    headers.push(
        "WWW-Authenticate",
        "Digest realm=\"r\", nonce=\"n1\", algorithm=SHA-512-256, qop=\"auth\"",
    );
    headers.push(
        "WWW-Authenticate",
        "Digest realm=\"r\", nonce=\"n2\", qop=\"auth-int\"",
    );
    headers.push("WWW-Authenticate", "Digest realm=\"r\""); // missing nonce
    assert_eq!(select_challenge(&headers), None);

    // Equal-algorithm tie prefers `qop="auth"` over legacy no-`qop`.
    let mut headers = Headers::new();
    headers.push(
        "WWW-Authenticate",
        "Digest realm=\"s\", nonce=\"legacy-sha\", algorithm=SHA-256",
    );
    headers.push(
        "WWW-Authenticate",
        "Digest realm=\"s\", nonce=\"modern-sha\", algorithm=SHA-256, qop=\"auth\"",
    );
    match select_challenge(&headers) {
        Some(SelectedChallenge::Digest(d)) => {
            assert_eq!(d.algorithm, DigestAlgorithm::Sha256);
            assert_eq!(d.qop, DigestQop::Auth);
            assert_eq!(d.nonce, "modern-sha");
        }
        other => panic!("expected SHA-256 qop=auth Digest, got {other:?}"),
    }

    let mut headers = Headers::new();
    headers.push(
        "WWW-Authenticate",
        "Digest realm=\"m\", nonce=\"legacy-md5\"",
    );
    headers.push(
        "WWW-Authenticate",
        "Digest realm=\"m\", nonce=\"modern-md5\", algorithm=MD5, qop=\"auth\"",
    );
    match select_challenge(&headers) {
        Some(SelectedChallenge::Digest(d)) => {
            assert_eq!(d.algorithm, DigestAlgorithm::Md5);
            assert_eq!(d.qop, DigestQop::Auth);
            assert_eq!(d.nonce, "modern-md5");
        }
        other => panic!("expected MD5 qop=auth Digest, got {other:?}"),
    }

    // Stronger algorithm (SHA-256) still wins over weaker algorithm (MD5 qop=auth).
    let mut headers = Headers::new();
    headers.push(
        "WWW-Authenticate",
        "Digest realm=\"m\", nonce=\"md5-auth\", algorithm=MD5, qop=\"auth\"",
    );
    headers.push(
        "WWW-Authenticate",
        "Digest realm=\"s\", nonce=\"sha-legacy\", algorithm=SHA-256",
    );
    match select_challenge(&headers) {
        Some(SelectedChallenge::Digest(d)) => {
            assert_eq!(d.algorithm, DigestAlgorithm::Sha256);
            assert_eq!(d.qop, DigestQop::None);
            assert_eq!(d.nonce, "sha-legacy");
        }
        other => panic!("expected SHA-256 Digest over MD5 qop=auth, got {other:?}"),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives in-process LiveRun fixture"
)]
#[tokio::test]
async fn bind_fast_paths_browser_fetch_unset_and_label_override_and_respects_locks() {
    let run_settings = run_http_creds(&json!([{
        "username": "run-user",
        "password": "env:RUN_PW",
        "domains": ["example.test"],
    }]));
    let live = LiveRun::start_with(Some(run_settings)).await;
    let http_tier = live.http_tier(Arc::new(TierStub(FetchTier::Http))).await;
    let bf_tier = live
        .http_tier(Arc::new(TierStub(FetchTier::BrowserFetch)))
        .await;

    // browser_fetch fast-paths to None even when credentials exist.
    assert!(
        HttpAuth::bind(&live.browser, &Values::default(), &bf_tier)
            .unwrap()
            .is_none()
    );

    // Run credentials bind on Http tier.
    let from_run = HttpAuth::bind(&live.browser, &Values::default(), &http_tier)
        .unwrap()
        .expect("run credentials bind on http tier");
    assert_eq!(from_run.entries.len(), 1);
    assert_eq!(from_run.entries[0].username, "run-user");

    // Label overrides Run.
    let label = label_http_creds(&json!([{
        "username": "label-user",
        "password": "env:LABEL_PW",
        "domains": ["example.test"],
    }]));
    let from_label = HttpAuth::bind(&live.browser, &label, &http_tier)
        .unwrap()
        .expect("label credentials bind");
    assert_eq!(from_label.entries[0].username, "label-user");

    // Label empty list clears Run credentials.
    let empty_label = label_http_creds(&json!([]));
    assert!(
        HttpAuth::bind(&live.browser, &empty_label, &http_tier)
            .unwrap()
            .is_none()
    );
    drop((from_run, from_label, http_tier, bf_tier));
    live.finish().await;

    // Operator lock refuses Label override with setting_locked.
    let locked = LiveRun::start_with_env_and_policy(
        Some(json!({})),
        BTreeMap::new(),
        Some("version = \"0.1\"\n[lock.session]\nhttp_credentials = []\n"),
    )
    .await;
    let locked_tier = locked.http_tier(Arc::new(TierStub(FetchTier::Http))).await;
    let err = HttpAuth::bind(&locked.browser, &label, &locked_tier)
        .err()
        .expect("locked session.http_credentials must fail");
    assert_eq!(err.code(), "setting_locked");
    drop(locked_tier);
    locked.finish().await;
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives in-process LiveRun fixture"
)]
#[tokio::test]
async fn retry_enforces_access_guards_before_resolve_or_network_retry() {
    // Missing env var proves guards fail BEFORE secret resolution (otherwise
    // resolution would fail with `secret_unavailable`, not `secret_input_refused`).
    let run_settings = run_http_creds(&json!([{
        "username": "alice",
        "password": "env:MISSING_PW_NEVER_RESOLVED",
        "domains": ["example.test"],
    }]));
    let live = LiveRun::start_with(Some(run_settings)).await;
    let http_tier = live.http_tier(Arc::new(TierStub(FetchTier::Http))).await;
    let auth = HttpAuth::bind(&live.browser, &Values::default(), &http_tier)
        .unwrap()
        .unwrap();
    let retries = AtomicU64::new(0);

    // 1. Plain HTTP -> secret_input_refused (plain_http).
    let plain_url = Url::parse("http://example.test/secret").unwrap();
    let err = auth
        .retry_with_access::<CallError, _, _>(
            &live.browser,
            SecretHopAccess::default(),
            &Hop::get(plain_url.clone()),
            challenge_response(&plain_url, &["Basic realm=\"r\""]),
            |_| async {
                retries.fetch_add(1, Ordering::SeqCst);
                Ok(ok_response(&plain_url))
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "secret_input_refused");
    assert_eq!(
        err.details().unwrap()["reason"],
        serde_json::to_value(SecretInputRefusedReason::PlainHttp).unwrap()
    );

    // 2. other_code_may_read -> secret_input_refused (other_code_may_read).
    let secure_url = Url::parse("https://example.test/secret").unwrap();
    let err = auth
        .retry_with_access::<CallError, _, _>(
            &live.browser,
            SecretHopAccess {
                other_code_may_read: true,
                tls_exception: false,
            },
            &Hop::get(secure_url.clone()),
            challenge_response(&secure_url, &["Basic realm=\"r\""]),
            |_| async {
                retries.fetch_add(1, Ordering::SeqCst);
                Ok(ok_response(&secure_url))
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "secret_input_refused");
    assert_eq!(
        err.details().unwrap()["reason"],
        serde_json::to_value(SecretInputRefusedReason::OtherCodeMayRead).unwrap()
    );

    // 3. access.tls_exception -> secret_input_refused (invalid_certificate_exception).
    let err = auth
        .retry_with_access::<CallError, _, _>(
            &live.browser,
            SecretHopAccess {
                other_code_may_read: false,
                tls_exception: true,
            },
            &Hop::get(secure_url.clone()),
            challenge_response(&secure_url, &["Basic realm=\"r\""]),
            |_| async {
                retries.fetch_add(1, Ordering::SeqCst);
                Ok(ok_response(&secure_url))
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "secret_input_refused");
    assert_eq!(
        err.details().unwrap()["reason"],
        serde_json::to_value(SecretInputRefusedReason::InvalidCertificateException).unwrap()
    );

    // 4. fetched.certificate_exception -> secret_input_refused (invalid_certificate_exception).
    let mut cert_fetched = challenge_response(&secure_url, &["Basic realm=\"r\""]);
    cert_fetched.certificate_exception = Some(ExceptionUsed {
        kind: ExceptionKind::Any,
        certificate: KeyHash::of_public_key(&[0xab; 32]),
        first_pin: false,
    });
    let err = auth
        .retry_with_access::<CallError, _, _>(
            &live.browser,
            SecretHopAccess::default(),
            &Hop::get(secure_url.clone()),
            cert_fetched,
            |_| async {
                retries.fetch_add(1, Ordering::SeqCst);
                Ok(ok_response(&secure_url))
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "secret_input_refused");
    assert_eq!(
        err.details().unwrap()["reason"],
        serde_json::to_value(SecretInputRefusedReason::InvalidCertificateException).unwrap()
    );

    // 5. Unlisted domain (even on plain HTTP) passes 401 through without refusal or retry.
    let unlisted_url = Url::parse("http://unlisted.test/401").unwrap();
    let passthrough = auth
        .retry_with_access::<CallError, _, _>(
            &live.browser,
            SecretHopAccess::default(),
            &Hop::get(unlisted_url.clone()),
            challenge_response(&unlisted_url, &["Basic realm=\"r\""]),
            |_| async {
                retries.fetch_add(1, Ordering::SeqCst);
                Ok(ok_response(&unlisted_url))
            },
        )
        .await
        .unwrap();
    assert_eq!(passthrough.status, 401);
    assert_eq!(retries.load(Ordering::SeqCst), 0);

    drop((auth, http_tier));
    live.finish().await;
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives in-process LiveRun fixture"
)]
#[tokio::test]
async fn retry_authenticates_basic_masks_header_rejects_colon_and_never_loops_or_mutates_hop() {
    let secret_pw = "s3cr3t-basic-canary-689";
    let env = BTreeMap::from([
        (OsString::from("BASIC_PW"), OsString::from(secret_pw)),
        (OsString::from("CR_PW"), OsString::from("bad\r\npw")),
    ]);
    let run_settings = run_http_creds(&json!([
        {
            "username": "alice",
            "password": "env:BASIC_PW",
            "domains": ["example.test"],
        },
        {
            "username": "bob:colon",
            "password": "env:BASIC_PW",
            "domains": ["colon.test"],
        },
        {
            "username": "crlf-user",
            "password": "env:CR_PW",
            "domains": ["crlf.test"],
        }
    ]));
    let live = LiveRun::start_with_env_and_policy(Some(run_settings), env, None).await;
    let http_tier = live.http_tier(Arc::new(TierStub(FetchTier::Http))).await;
    let auth = HttpAuth::bind(&live.browser, &Values::default(), &http_tier)
        .unwrap()
        .unwrap();

    // 1. Basic retry succeeds once, sends exact Base64 header, masks Base64 value,
    //    and leaves caller's Hop untouched.
    let url = Url::parse("https://sub.example.test/api").unwrap();
    let hop = Hop::get(url.clone());
    let expected_b64 = BASE64.encode(format!("alice:{secret_pw}").as_bytes());
    let retries = AtomicU64::new(0);
    let mut captured_auth = None;
    let answered = auth
        .retry_if_challenged::<CallError, _, _>(
            &live.browser,
            &http_tier,
            &hop,
            challenge_response(&url, &["Basic realm=\"test\""]),
            |wire_hop| {
                retries.fetch_add(1, Ordering::SeqCst);
                captured_auth = wire_hop.headers.get("authorization").map(str::to_owned);
                let url = url.clone();
                async move { Ok(ok_response(&url)) }
            },
        )
        .await
        .unwrap();
    assert_eq!(answered.status, 200);
    assert_eq!(retries.load(Ordering::SeqCst), 1);
    assert_eq!(
        captured_auth.as_deref(),
        Some(format!("Basic {expected_b64}").as_str())
    );
    assert!(
        !hop.headers.contains("authorization"),
        "caller Hop must never be mutated"
    );
    let probe = format!("Authorization: Basic {expected_b64}");
    let masked_bytes = live
        .browser
        .keys
        .secrets()
        .mask()
        .masks()
        .apply_bytes(probe.as_bytes(), Scope::Returned);
    let masked = String::from_utf8_lossy(&masked_bytes);
    assert!(
        !masked.contains(&expected_b64),
        "Basic base64 must be registered in Run Mask: {masked}"
    );

    // 2. Existing Authorization header skips retry completely.
    let mut pre_auth_hop = Hop::get(url.clone());
    pre_auth_hop
        .headers
        .push("Authorization", "Bearer existing");
    let skipped = auth
        .retry_if_challenged::<CallError, _, _>(
            &live.browser,
            &http_tier,
            &pre_auth_hop,
            challenge_response(&url, &["Basic realm=\"test\""]),
            |_| async { panic!("must not retry when Authorization already present") },
        )
        .await
        .unwrap();
    assert_eq!(skipped.status, 401);

    // 3. Second 401 from retry returns 401 without looping.
    let second_401 = auth
        .retry_if_challenged::<CallError, _, _>(
            &live.browser,
            &http_tier,
            &hop,
            challenge_response(&url, &["Basic realm=\"test\""]),
            |_| {
                retries.fetch_add(1, Ordering::SeqCst);
                let url = url.clone();
                async move { Ok(challenge_response(&url, &["Basic realm=\"test\""])) }
            },
        )
        .await
        .unwrap();
    assert_eq!(second_401.status, 401);
    assert_eq!(retries.load(Ordering::SeqCst), 2);

    // 4. Colon in Basic username fails with setting_invalid.
    let colon_url = Url::parse("https://colon.test/api").unwrap();
    let err = auth
        .retry_if_challenged::<CallError, _, _>(
            &live.browser,
            &http_tier,
            &Hop::get(colon_url.clone()),
            challenge_response(&colon_url, &["Basic realm=\"test\""]),
            |_| async { panic!("must not send retry on colon username") },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "setting_invalid");

    // 5. CR/LF in resolved password fails with header_value_invalid (never echoing password).
    let crlf_url = Url::parse("https://crlf.test/api").unwrap();
    let err = auth
        .retry_if_challenged::<CallError, _, _>(
            &live.browser,
            &http_tier,
            &Hop::get(crlf_url.clone()),
            challenge_response(&crlf_url, &["Basic realm=\"test\""]),
            |_| async { panic!("must not send retry on CRLF password") },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "header_value_invalid");
    assert!(!err.message().contains("bad"));

    drop((auth, http_tier));
    live.finish().await;
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives in-process LiveRun fixture"
)]
#[tokio::test]
async fn covers_matches_exact_subdomain_case_insensitively_and_rejects_unlisted_or_hostless() {
    let run_settings = run_http_creds(&json!([
        {
            "username": "alice",
            "password": "env:PW_A",
            "domains": ["Example.Test"],
        },
        {
            "username": "bob",
            "password": "env:PW_B",
            "domains": ["other.test"],
        }
    ]));
    let live = LiveRun::start_with(Some(run_settings)).await;
    let http_tier = live.http_tier(Arc::new(TierStub(FetchTier::Http))).await;
    let auth = HttpAuth::bind(&live.browser, &Values::default(), &http_tier)
        .unwrap()
        .expect("credentials bind");

    assert!(auth.covers(&Url::parse("https://example.test/doc").unwrap()));
    assert!(auth.covers(&Url::parse("https://example.test:8443/doc").unwrap()));
    assert!(auth.covers(&Url::parse("https://SUB.EXAMPLE.TEST/doc").unwrap()));
    assert!(auth.covers(&Url::parse("http://example.test/plain").unwrap()));
    assert!(auth.covers(&Url::parse("https://v1.api.other.test/items").unwrap()));

    assert!(!auth.covers(&Url::parse("https://example.test./doc").unwrap()));
    assert!(!auth.covers(&Url::parse("https://notexample.test/doc").unwrap()));
    assert!(!auth.covers(&Url::parse("https://notother.test/root").unwrap()));
    assert!(!auth.covers(&Url::parse("https://unlisted.test/doc").unwrap()));
    assert!(!auth.covers(&Url::parse("data:text/plain,hello").unwrap()));

    let wildcard = label_http_creds(&json!([{
        "username": "wild",
        "password": "env:PW_W",
        "domains": ["*"],
    }]));
    let wild_auth = HttpAuth::bind(&live.browser, &wildcard, &http_tier)
        .unwrap()
        .expect("wildcard credentials bind");
    assert!(wild_auth.covers(&Url::parse("https://anything.test/doc").unwrap()));
    assert!(
        !wild_auth.covers(&Url::parse("data:text/plain,hello").unwrap()),
        "hostless URLs must not match wildcard domains"
    );

    drop((auth, wild_auth, http_tier));
    live.finish().await;
}
