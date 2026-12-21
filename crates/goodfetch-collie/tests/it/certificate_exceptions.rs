//! The egress relay's terminating mode on Chromium over stdio (spec #564;
//! ADRs 0042 and 0124): a host the Run trusts an authority for, or lists
//! for an invalid-certificate exception, is terminated by the Session's
//! relay, which presents the browser a leaf of the Run's in-memory
//! authority and connects upstream itself under the Run's pins. The
//! Proving ground's `certificates` family serves pitfall H03's
//! certificates; its observations, the Run's Provenance and the files the
//! Run left are the oracles.
#![expect(
    clippy::disallowed_methods,
    reason = "the tests read the files a Run left on their own thread, never an async worker"
)]

use std::path::Path;

use data_encoding::BASE64;
use goodfetch_test_support::{ProvingGround, TestEnv, browser_cache};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::egress_relay::{PAST_AUTO_RELOAD, Program, error, provenance, started, started_on};

/// The Proving ground's own seed for these tests.
const SEED: u64 = 635;

/// A second seed, whose certificates carry other keys under the same names.
const OTHER_SEED: u64 = 636;

/// Pitfall H03's hosts, each with the failure the relay names.
const H03: [(&str, &str); 5] = [
    ("expired.certificates.test", "expired"),
    ("not-yet-valid.certificates.test", "not_yet_valid"),
    ("unknown-issuer.certificates.test", "unknown_issuer"),
    ("name-mismatch.certificates.test", "name_mismatch"),
    ("self-signed.certificates.test", "self_signed"),
];

/// The `https://` URL of `path` on `host` at the Proving ground.
fn secure(proving_ground: &ProvingGround, host: &str, path: &str) -> String {
    format!("https://{host}:{}{path}", proving_ground.address().port())
}

/// The user configuration trusting the Proving ground's authority for the
/// `certificates` family, as an operator configures it.
fn trusting(env: &TestEnv, proving_ground: &ProvingGround) {
    let ca = proving_ground.description().ca.display().to_string();
    env.user_configuration(&format!(
        "tls.trusted_cas = {{ \"certificates.test\" = [{}] }}\n",
        json!(ca)
    ));
}

/// The requests the Proving ground's sites received, each as its host and
/// the cookies it carried.
fn requests(proving_ground: &ProvingGround) -> Vec<(String, Value)> {
    proving_ground
        .received_requests()
        .unwrap()
        .every()
        .filter(|request| request.target != "/favicon.ico")
        .map(|request| {
            (
                request
                    .host
                    .split(':')
                    .next()
                    .unwrap_or_default()
                    .to_owned(),
                json!(request.cookies),
            )
        })
        .collect()
}

/// The status of the response a navigation's answer reached.
fn reached(answer: &Value) -> Value {
    answer["result"]["response"]["status"].clone()
}

/// Pitfall H03 on a browser: each invalid certificate is refused with
/// `certificate_invalid` by a Chromium Session through the relay, the
/// failure named, and each passes under its per-domain exception, as the
/// Run's Provenance records each host the relay terminated with the key it
/// presented (positive control).
///
/// Covers: `story:4-40`, `story:4-35`, `error:certificate_invalid`, `setting:tls.accept_invalid_certs`, `setting:tls.trusted_cas`, `operation:page.goto`
#[test]
fn h03_each_invalid_certificate_is_refused_through_the_relay_and_passes_under_its_exception() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    trusting(&env, &proving_ground);

    let mut refusing = started_on(&env, &cache, &proving_ground, "refusing", &json!({}), &[]);
    let page = refusing.new_page("refusing");
    let refused: Vec<(Value, Value, Value)> = H03
        .iter()
        .map(|(host, _)| {
            let (code, details) = error(&refusing.goto(&page, &secure(&proving_ground, host, "/")));
            (code, details["host"].clone(), details["failure"].clone())
        })
        .collect();
    refusing.finish("refusing");
    let reached_while_refused = requests(&proving_ground).len();

    let exceptions = json!({
        "tls": { "accept_invalid_certs": { "certificates.test": null } }
    });
    let mut excepted = started_on(&env, &cache, &proving_ground, "excepted", &exceptions, &[]);
    let page = excepted.new_page("excepted");
    let passed: Vec<Value> = H03
        .iter()
        .map(|(host, _)| reached(&excepted.goto(&page, &secure(&proving_ground, host, "/"))))
        .collect();
    excepted.finish("excepted");

    assert_eq!(
        refused,
        H03.iter()
            .map(|(host, failure)| (json!("certificate_invalid"), json!(host), json!(failure)))
            .collect::<Vec<_>>()
    );
    assert_eq!(reached_while_refused, 0);
    assert_eq!(passed, vec![json!(200); H03.len()]);
    let relay = provenance(&env, "excepted", "egress_relay")[0]["address"].clone();
    let terminated: Vec<(Value, Value, Value, bool)> =
        provenance(&env, "excepted", "tls_terminated")
            .into_iter()
            .map(|entry| {
                (
                    entry["relay"].clone(),
                    entry["host"].clone(),
                    entry["exception"].clone(),
                    entry["spki_sha256"]
                        .as_str()
                        .is_some_and(|key| key.starts_with("sha256/")),
                )
            })
            .collect();
    assert_eq!(
        terminated,
        H03.iter()
            .map(|(host, _)| (
                relay.clone(),
                json!(host),
                json!("trust_on_first_use"),
                true
            ))
            .collect::<Vec<_>>()
    );
}

/// A page whose navigation the relay refused stays on its error page: the
/// browser does not load it again on its own, so no request the program
/// did not make reaches the relay, and the page's next navigation raises
/// its own host's failure, never the earlier host's (fix-queue 83, where
/// Chromium's reload of the error page, a second after it, left the earlier
/// host's refusal for the next call). Positive control: the first
/// navigation raises its host's failure.
///
/// Covers: `error:certificate_invalid`, `operation:page.goto`
#[test]
fn a_page_left_on_its_error_page_is_not_reloaded_and_the_next_navigation_raises_its_own_host() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    trusting(&env, &proving_ground);
    let mut program = started(&env, &proving_ground, "left", &json!({}), &[]);
    let page = program.new_page("left");

    let (first, first_details) = error(&program.goto(
        &page,
        &secure(&proving_ground, "expired.certificates.test", "/"),
    ));
    // Nothing to wait on: the page stays as it is, which only time shows.
    std::thread::sleep(PAST_AUTO_RELOAD);
    let (next, next_details) = error(&program.goto(
        &page,
        &secure(&proving_ground, "not-yet-valid.certificates.test", "/"),
    ));
    program.finish("left");

    assert_eq!(
        [
            (first, first_details["host"].clone()),
            (next, next_details["host"].clone())
        ],
        [
            (
                json!("certificate_invalid"),
                json!("expired.certificates.test")
            ),
            (
                json!("certificate_invalid"),
                json!("not-yet-valid.certificates.test")
            ),
        ]
    );
}

/// A04-18: a pinned host whose key changed stops with
/// `certificate_changed`, naming both keys, for every later navigation of
/// the Run, and the site receives nothing of the browser's. Positive
/// control: the same host passed with the key it was pinned to.
///
/// Covers: `story:4-36`, `error:certificate_changed`, `format:known-certificates`
#[test]
fn a_pinned_host_whose_key_changed_stops_the_session_and_receives_nothing() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let host = "expired.certificates.test";
    let exceptions = json!({ "tls": { "accept_invalid_certs": { (host): null } } });
    let pinning = ProvingGround::start(&env, SEED).unwrap();
    let mut first = started_on(&env, &cache, &pinning, "pinning", &exceptions, &[]);
    let page = first.new_page("pinning");
    let pinned = reached(&first.goto(&page, &secure(&pinning, host, "/")));
    first.finish("pinning");
    drop(pinning);

    let changed = ProvingGround::start(&env, OTHER_SEED).unwrap();
    let mut second = started_on(&env, &cache, &changed, "changed", &exceptions, &[]);
    let page = second.new_page("changed");
    let stopped = error(&second.goto(&page, &secure(&changed, host, "/")));
    let again = error(&second.goto(&page, &secure(&changed, host, "/again")));
    second.finish("changed");

    assert_eq!(pinned, json!(200));
    let (code, details) = stopped;
    assert_eq!(
        (
            code,
            &details["host"],
            details["pinned_spki_sha256"].is_string()
                && details["presented_spki_sha256"].is_string()
                && details["pinned_spki_sha256"] != details["presented_spki_sha256"]
        ),
        (json!("certificate_changed"), &json!(host), true),
        "{details}"
    );
    assert_eq!(again.0, json!("certificate_changed"));
    assert_eq!(requests(&changed), vec![]);
}

/// No Session cookie goes to an exception host: a cookie on the whole
/// `certificates.test` domain goes to a host of the family the Run lists
/// no exception for (positive control), and a navigation to the host it
/// does list fails with `secret_input_refused` before any request reaches
/// it.
///
/// Covers: `story:4-38`, `error:secret_input_refused`
#[test]
fn no_session_cookie_is_sent_to_a_host_reached_through_an_exception() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let host = "expired.certificates.test";
    let exceptions = json!({ "tls": { "accept_invalid_certs": { (host): null } } });
    let mut program = started(&env, &proving_ground, "cookies", &exceptions, &[]);
    let page = program.new_page("cookies");
    let plain =
        |host: &str, path: &str| format!("http://{host}:{}{path}", proving_ground.address().port());

    let cookie_set = reached(&program.goto(
        &page,
        &plain("name-mismatch.certificates.test", "/set-cookie"),
    ));
    let sent = reached(&program.goto(&page, &plain("self-signed.certificates.test", "/")));
    let (code, details) = error(&program.goto(&page, &secure(&proving_ground, host, "/")));
    program.finish("cookies");

    assert_eq!((cookie_set, sent), (json!(200), json!(200)));
    let received = requests(&proving_ground);
    assert!(
        received.iter().any(
            |(received, cookies)| received == "self-signed.certificates.test"
                && cookies.to_string().contains("session")
        ),
        "{received:?}"
    );
    assert_eq!(
        (code, &details["reason"], &details["domain"]),
        (
            json!("secret_input_refused"),
            &json!("invalid_certificate_exception"),
            &json!(host)
        ),
        "{details}"
    );
    assert!(
        received.iter().all(|(received, _)| received != host),
        "{received:?}"
    );
}

/// The function `page.evaluate` runs to open a WebSocket to `url` and
/// answer how it ended: `open`, or `error` once the handshake failed.
fn web_socket(url: &str) -> String {
    format!(
        "() => new Promise((done) => {{ const socket = new WebSocket({}); socket.onopen = () => {{ socket.close(); done('open'); }}; socket.onerror = () => done('error'); }})",
        json!(url)
    )
}

/// No Session cookie goes to an exception host on a request the
/// interception never pauses either (deep review finding 564-1): a page's
/// WebSocket handshake to the host reaches it while the Session holds no
/// cookie for it (positive control), and once the Session holds one, the
/// relay, which reads every request on the terminated connection, closes
/// the handshake before it reaches the host.
///
/// Covers: `story:4-38`
#[test]
fn a_web_socket_handshake_carries_no_session_cookie_to_a_host_reached_through_an_exception() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let host = "expired.certificates.test";
    let exceptions = json!({ "tls": { "accept_invalid_certs": { (host): null } } });
    let mut program = started(&env, &proving_ground, "web-socket", &exceptions, &[]);
    let page = program.new_page("web-socket");
    let setter = program.new_page("web-socket");
    let socket = format!("wss://{host}:{}/ws", proving_ground.address().port());
    let open = |program: &mut Program| {
        program.call(
            "page.evaluate",
            &json!({ "page_id": page, "function": web_socket(&socket) }),
        )
    };

    let opened = reached(&program.goto(&page, &secure(&proving_ground, host, "/")));
    let before = open(&mut program);
    let setter_host = "name-mismatch.certificates.test";
    let cookie_set = reached(&program.goto(
        &setter,
        &format!(
            "http://{setter_host}:{}/set-cookie",
            proving_ground.address().port()
        ),
    ));
    let after = open(&mut program);
    program.finish("web-socket");

    assert_eq!(
        (opened, cookie_set),
        (json!(200), json!(200)),
        "{before} {after}"
    );
    // The handshakes that reached the host, placed against the request that
    // set the cookie: `page.evaluate` runs its function once more when the
    // document is replaced under it, so the open before may reach the host
    // twice, both times before the cookie exists.
    let received = proving_ground.received_requests().unwrap();
    let every_request = received
        .every()
        .map(|request| {
            format!(
                "#{} {} {}{} cookies={:?}",
                request.sequence, request.kind, request.host, request.target, request.cookies
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let cookie_set_at = received
        .every()
        .find(|request| request.host == setter_host && request.target == "/set-cookie")
        .map(|request| request.sequence)
        .expect("the setter's request reached the Proving ground");
    let handshakes: Vec<_> = received
        .every()
        .filter(|request| request.kind == "websocket" && request.host.starts_with(host))
        .collect();
    let context = format!("before: {before}, after: {after}\n{every_request}");
    assert!(
        handshakes.iter().all(|request| request.cookies.is_empty()),
        "no handshake carries a cookie: {context}"
    );
    assert!(
        handshakes
            .iter()
            .any(|request| request.sequence < cookie_set_at),
        "a handshake reaches the host before the cookie is set: {context}"
    );
    assert!(
        handshakes
            .iter()
            .all(|request| request.sequence < cookie_set_at),
        "no handshake reaches the host once the cookie is set: {context}"
    );
}

/// The exception host's own host-only cookie is a Session cookie too: the
/// engine cannot tell one set through the exception from one the Session
/// held before (an imported Session, a sign-in made while the certificate
/// was valid, a `__Host-` cookie), so a cookie set by the host over plain
/// `http:` keeps its `https:` navigation from leaving, as the engine's own
/// client sends no cookie under an exception (ADR 0042). No request
/// reaches the host over TLS.
///
/// Covers: `story:4-38`, `error:secret_input_refused`
#[test]
fn the_exception_hosts_own_host_only_cookie_is_withheld_too() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let host = "expired.certificates.test";
    let exceptions = json!({ "tls": { "accept_invalid_certs": { (host): null } } });
    let mut program = started(&env, &proving_ground, "host-only", &exceptions, &[]);
    let page = program.new_page("host-only");
    let plain = format!("http://{host}:{}/", proving_ground.address().port());

    let opened = reached(&program.goto(&page, &plain));
    let set = program.call(
        "page.evaluate",
        &json!({ "page_id": page, "function": "() => { document.cookie = 'login=h0st; Path=/'; return document.cookie; }" }),
    );
    let (code, details) = error(&program.goto(&page, &secure(&proving_ground, host, "/")));
    program.finish("host-only");

    assert_eq!(
        (opened, &set["result"]["value"]),
        (json!(200), &json!("login=h0st")),
        "{set}"
    );
    assert_eq!(
        (code, &details["reason"], &details["placeholder"]),
        (
            json!("secret_input_refused"),
            &json!("invalid_certificate_exception"),
            &json!("login")
        ),
        "{details}"
    );
    let over_tls: Vec<String> = proving_ground
        .received_requests()
        .unwrap()
        .every()
        .filter(|request| request.host.starts_with(host) && request.tls.is_some())
        .map(|request| request.target.clone())
        .collect();
    assert_eq!(over_tls, Vec::<String>::new());
}

/// A Session cookie goes to a host the Run trusts an authority for and
/// lists no exception for (#2653): the engine verifies the host's chain
/// under the user's own authority, so the host is the site the user named,
/// and only an invalid-certificate exception withholds cookies (ADR 0042),
/// as the relay and a `browser_fetch` hop already send them. The host's
/// own cookie, set on its first page, rides the next navigation to it.
///
/// Covers: `story:4-39`, `setting:tls.trusted_cas`, `operation:page.goto`
#[test]
fn a_session_cookie_goes_to_a_host_trusted_only_through_its_authority() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let host = "fetch-edge.test";
    let ca = proving_ground.description().ca.display().to_string();
    env.user_configuration(&format!(
        "tls.trusted_cas = {{ \"{host}\" = [{}] }}\n",
        json!(ca)
    ));
    let mut program = started(&env, &proving_ground, "trusted-cookie", &json!({}), &[]);
    let page = program.new_page("trusted-cookie");
    let target = secure(&proving_ground, host, "/target");

    let opened = reached(&program.goto(&page, &target));
    let set = program.call(
        "page.evaluate",
        &json!({ "page_id": page, "function": "() => { document.cookie = 'login=trusted-value; Path=/'; return document.cookie; }" }),
    );
    let again = program.goto(&page, &target);
    program.finish("trusted-cookie");

    assert_eq!(
        (opened, &set["result"]["value"], reached(&again)),
        (json!(200), &json!("login=trusted-value"), json!(200)),
        "{again}"
    );
    let carried: Vec<Vec<(String, String)>> = proving_ground
        .received_requests()
        .unwrap()
        .every()
        .filter(|request| {
            request.host.starts_with(host) && request.tls.is_some() && request.target == "/target"
        })
        .map(|request| request.cookies.clone())
        .collect();
    assert_eq!(
        carried,
        vec![
            vec![],
            vec![("login".to_owned(), "trusted-value".to_owned())]
        ]
    );
}

/// A host the relay only tunnels, its certificate refused by Chromium
/// itself, is `certificate_invalid` too, and the site sees one TLS
/// fingerprint, the browser's (ADR 0042): the relay's own look at the
/// certificate, which would tell a self-signed certificate from an unknown
/// issuer, sends the browser's ClientHello again only when its BoringSSL
/// carries all of it. Chrome for Testing offers ML-DSA signature
/// algorithms it does not, so the relay opens no handshake of its own and
/// Chromium's name stands: both are `unknown_issuer`. Nothing reaches the
/// site.
///
/// Covers: `error:certificate_invalid`, `operation:page.goto`
#[test]
fn a_certificate_chromium_refuses_on_a_tunnelled_host_is_invalid_and_the_site_sees_one_fingerprint()
{
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut program = started(&env, &proving_ground, "tunnelled", &json!({}), &[]);
    let page = program.new_page("tunnelled");

    let refused: Vec<(Value, Value, Value)> = [
        "self-signed.certificates.test",
        "unknown-issuer.certificates.test",
    ]
    .iter()
    .map(|host| {
        let (code, details) = error(&program.goto(&page, &secure(&proving_ground, host, "/")));
        (code, details["host"].clone(), details["failure"].clone())
    })
    .collect();
    program.finish("tunnelled");

    assert_eq!(
        refused,
        vec![
            (
                json!("certificate_invalid"),
                json!("self-signed.certificates.test"),
                json!("unknown_issuer")
            ),
            (
                json!("certificate_invalid"),
                json!("unknown-issuer.certificates.test"),
                json!("unknown_issuer")
            ),
        ]
    );
    assert_eq!(requests(&proving_ground), vec![]);
    assert_eq!(
        provenance(&env, "tunnelled", "tls_terminated"),
        Vec::<Value>::new()
    );
    let handshakes: Vec<(Value, Value)> = proving_ground.observations().unwrap()["tls_handshakes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|handshake| {
            handshake["sni"]
                .as_str()
                .is_some_and(|host| host.ends_with(".certificates.test"))
        })
        .map(|handshake| (handshake["sni"].clone(), handshake["ja4_base"].clone()))
        .collect();
    assert!(
        handshakes.len() >= 2 && handshakes.iter().all(|(_, ja4)| ja4 == &handshakes[0].1),
        "one fingerprint, the browser's: {handshakes:?}"
    );
}

/// The DER prefix of a P-256 `SubjectPublicKeyInfo`, which the relay's
/// authority's key has.
const P256_SPKI: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a,
    0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
];

/// The DER prefix of a P-256 private key in PKCS #8, as the authority's
/// key would be kept.
const P256_PKCS8: [u8; 26] = [
    0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08,
    0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x04, 0x6d,
];

/// Each file under `folder`, with its bytes.
fn files(folder: &Path) -> Vec<(String, Vec<u8>)> {
    let mut found = Vec::new();
    let mut folders = vec![folder.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => folders.push(path),
                Ok(kind) if kind.is_file() => {
                    if let Ok(bytes) = std::fs::read(&path) {
                        found.push((path.display().to_string(), bytes));
                    }
                }
                _ => {}
            }
        }
    }
    found
}

/// The files of `found` that hold the public key whose SHA-256 is
/// `spki_sha256` in base64, as a certificate or a key holds it, or any
/// P-256 private key at all.
fn holding(found: &[(String, Vec<u8>)], spki_sha256: &str) -> Vec<String> {
    found
        .iter()
        .filter(|(_, bytes)| {
            let key = bytes
                .windows(91)
                .filter(|window| window.starts_with(&P256_SPKI))
                .any(|window| BASE64.encode(&Sha256::digest(window)) == spki_sha256);
            let private = bytes
                .windows(P256_PKCS8.len())
                .any(|window| window == P256_PKCS8);
            key || private
        })
        .map(|(path, _)| path.clone())
        .collect()
}

/// A domain `tls.trusted_cas` lists in another spelling of its name, in
/// upper case, fully qualified and in full-width letters the URL parser
/// maps to it, is that domain (ADR 0042): the relay's authority is
/// constrained to it, as the Run's Provenance records, and its host is
/// terminated under it.
///
/// Covers: `story:4-39`, `setting:tls.trusted_cas`, `operation:page.goto`
#[test]
fn a_domain_listed_in_another_spelling_of_its_name_is_terminated_under_its_authority() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let ca = proving_ground.description().ca.display().to_string();
    env.user_configuration(&format!(
        "tls.trusted_cas = {{ \"ＦＥＴＣＨ-ＥＤＧＥ.Test.\" = [{}] }}\n",
        json!(ca)
    ));
    let mut program = started(&env, &proving_ground, "spelled", &json!({}), &[]);
    let page = program.new_page("spelled");
    let answer = program.goto(
        &page,
        &secure(&proving_ground, "fetch-edge.test", "/target"),
    );
    program.finish("spelled");

    assert_eq!(
        (
            reached(&answer),
            provenance(&env, "spelled", "relay_authority")
                .iter()
                .map(|entry| entry["domains"].clone())
                .collect::<Vec<_>>(),
        ),
        (json!(200), vec![json!(["fetch-edge.test"])]),
        "{answer}"
    );
}

/// Story 4-40: the relay's authority lives in memory only. After a Run
/// that terminated a host, no file the Goodfetch home holds (the Run's
/// folder with its Browser data folder and trace, the stores and the
/// configuration) carries the authority's key, its certificate or any
/// P-256 private key. Positive control: the search finds the key in a file
/// that holds it.
///
/// Covers: `story:4-40`
#[test]
fn no_authority_key_or_certificate_is_written_to_disk() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let host = "self-signed.certificates.test";
    let exceptions = json!({ "tls": { "accept_invalid_certs": { (host): null } } });
    let mut program = started(&env, &proving_ground, "in-memory", &exceptions, &[]);
    let page = program.new_page("in-memory");
    let passed = reached(&program.goto(&page, &secure(&proving_ground, host, "/")));
    program.finish("in-memory");

    let authority = provenance(&env, "in-memory", "relay_authority");
    let spki_sha256 = authority[0]["spki_sha256"].as_str().unwrap().to_owned();
    let found = files(env.home());
    let control = {
        let mut spki = P256_SPKI.to_vec();
        spki.extend_from_slice(&[0x04; 65]);
        (
            "control".to_owned(),
            [b"before".as_slice(), &spki, b"after"].concat(),
        )
    };
    let control_hash = BASE64.encode(&Sha256::digest(&control.1[6..97]));

    assert_eq!(passed, json!(200));
    assert_eq!(
        (authority.len(), &authority[0]["domains"]),
        (1, &json!([host]))
    );
    assert_ne!(found.len(), 0);
    assert_eq!(holding(&found, &spki_sha256), Vec::<String>::new());
    assert_eq!(
        holding(&[control], &control_hash),
        vec!["control".to_owned()]
    );
}

/// Issue #1620 (ADR 0042): in terminating mode, the egress relay presents a
/// `tls.client_certificates` certificate upstream for its listed domain on
/// Chromium (`client-certificate.certificates.test`) and never sends it to an
/// unlisted domain (`other-client-certificate.certificates.test`, negative
/// control).
///
/// Covers: `story:4-34`, `setting:tls.client_certificates`, `operation:page.goto`
#[test]
fn the_relay_presents_a_client_certificate_only_for_its_listed_domain() {
    let mutual = "client-certificate.certificates.test";
    let other_mutual = "other-client-certificate.certificates.test";

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    trusting(&env, &proving_ground);
    let own = proving_ground.client_certificate().unwrap();
    let settings = json!({
        "tls": {
            "client_certificates": {
                (mutual): {
                    "certificate": own.certificate.display().to_string(),
                    "key": "env:CLIENT_KEY",
                },
            },
        },
    });
    let mut program = started(
        &env,
        &proving_ground,
        "mtls-scope",
        &settings,
        &[("CLIENT_KEY", &own.key)],
    );
    let page = program.new_page("mtls-scope");
    let listed = program.goto(&page, &secure(&proving_ground, mutual, "/"));
    let unlisted = program.goto(&page, &secure(&proving_ground, other_mutual, "/"));
    program.finish("mtls-scope");

    assert_eq!(reached(&listed), json!(200), "{listed}");
    assert!(
        unlisted.get("error").is_some(),
        "unlisted mutual-TLS host must fail without a client certificate: {unlisted}"
    );
    let observations = proving_ground.observations().unwrap();
    let presented: Vec<&str> = observations["client_certificates"]
        .as_array()
        .expect("client_certificates observation must be an array")
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .expect("client certificate host must be a string")
        })
        .collect();
    assert!(
        !presented.is_empty() && presented.iter().all(|host| *host == mutual),
        "client certificate must go only to the listed host, never to {other_mutual}: {presented:?}"
    );
}

/// Issue #1620 (ADR 0042): in terminating mode, the egress relay never
/// presents a client certificate to a host reached through
/// `tls.accept_invalid_certs` (`secret_input_refused`) or to a host with a
/// stored pin presenting another key (`certificate_changed`).
///
/// Covers: `story:4-34`, `setting:tls.client_certificates`, `error:secret_input_refused`, `error:certificate_changed`, `operation:page.goto`
#[test]
fn the_relay_withholds_a_client_certificate_under_an_exception_or_stored_pin() {
    let mutual = "client-certificate.certificates.test";

    // 1. Exception negative control: without `tls.trusted_cas`, the host
    //    only passes via `tls.accept_invalid_certs`, so the relay withholds
    //    the client certificate and stops with `secret_input_refused`.
    let exc_env = TestEnv::new();
    let exc_pg = ProvingGround::start(&exc_env, SEED).unwrap();
    let exc_own = exc_pg.client_certificate().unwrap();
    let exc_settings = json!({
        "tls": {
            "accept_invalid_certs": { "certificates.test": null },
            "client_certificates": {
                (mutual): {
                    "certificate": exc_own.certificate.display().to_string(),
                    "key": "env:CLIENT_KEY",
                },
            },
        },
    });
    let mut exc_program = started(
        &exc_env,
        &exc_pg,
        "mtls-exception",
        &exc_settings,
        &[("CLIENT_KEY", &exc_own.key)],
    );
    let page = exc_program.new_page("mtls-exception");
    let refused = exc_program.goto(&page, &secure(&exc_pg, mutual, "/"));
    exc_program.finish("mtls-exception");
    let (exc_code, exc_details) = error(&refused);
    assert_eq!(
        (exc_code, exc_details["domain"].clone()),
        (json!("secret_input_refused"), json!(mutual)),
        "{refused}"
    );
    assert_eq!(
        exc_pg.observations().unwrap()["client_certificates"],
        json!([]),
        "no client certificate may be sent to a host reached through an exception"
    );
    drop(exc_pg);

    // 2. Pin negative control: even when `tls.trusted_cas` trusts the host's
    //    CA, a stored pin for another key stops with `certificate_changed`
    //    before any client certificate is sent.
    let pin_env = TestEnv::new();
    let pin_pg = ProvingGround::start(&pin_env, SEED).unwrap();
    trusting(&pin_env, &pin_pg);
    let pin_own = pin_pg.client_certificate().unwrap();
    let owner = std::sync::Arc::new(goodfetch_engine::tasks::TaskOwner::root(
        goodfetch_engine::tasks::BlockingPolicy::Inline,
    ));
    let store = goodfetch_engine::known_certificates::KnownCertificates::of(
        &goodfetch_engine::home::Home::new(pin_env.home().to_path_buf()),
        None,
        owner,
    );
    let other_key = goodfetch_engine::known_certificates::KeyHash::from_stored(&[7; 32]).unwrap();
    goodfetch_test_support::runtime()
        .block_on(store.pin(
            goodfetch_engine::CALLER,
            mutual,
            &other_key,
            None,
            jiff::Timestamp::UNIX_EPOCH,
        ))
        .unwrap();
    let pin_settings = json!({
        "tls": {
            "accept_invalid_certs": { "certificates.test": null },
            "client_certificates": {
                (mutual): {
                    "certificate": pin_own.certificate.display().to_string(),
                    "key": "env:CLIENT_KEY",
                },
            },
        },
    });
    let mut pin_program = started(
        &pin_env,
        &pin_pg,
        "mtls-pinned",
        &pin_settings,
        &[("CLIENT_KEY", &pin_own.key)],
    );
    let page = pin_program.new_page("mtls-pinned");
    let stopped = pin_program.goto(&page, &secure(&pin_pg, mutual, "/"));
    pin_program.finish("mtls-pinned");
    let (pin_code, pin_details) = error(&stopped);
    assert_eq!(
        (pin_code, pin_details["host"].clone()),
        (json!("certificate_changed"), json!(mutual)),
        "{stopped}"
    );
    assert_eq!(
        pin_pg.observations().unwrap()["client_certificates"],
        json!([]),
        "no client certificate may be sent to a pinned host presenting another key"
    );
}
