//! The identity a `standard` Session's own HTTP transport presents (ADR
//! 0021; issue 2315), on Foxhound's executable against the Proving ground
//! and Chrome for Testing: a crawl request forced onto `http` leaves with
//! the `User-Agent` and the document request headers its Session's browser
//! sends on a navigation, in the browser's order; its redirect hops and
//! the robots.txt read before it carry the same; and a request's own
//! headers stay over the Session's.
//!
//! The first test is also the guard of the headers the engine derives from
//! the pinned build without launching it: a new pin whose browser sends
//! another document request fails it.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use data_encoding::BASE64;
use goodfetch_engine::browser_cache::{BrowserChoice, BrowserSource, Platform, browser_source};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::request_signing::{new_key, public_key};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_page::document_request::DocumentRequest;
use goodfetch_test_support::{
    ObservedRequest, ProvingGround, TestEnv, skipped_without_gui_session,
};
use rstest::rstest;
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};

use crate::attached_with;
use crate::fetch_tiers::engine;
use crate::frontier::{Inside, crawl_declaring, crawl_with};

/// Settings for HTTP identity comparisons: skips the forced-tier browser wall
/// probe (`consent.handling: off`, issue 1638) so each forced `http` URL
/// receives exactly one request from the Session's own HTTP transport.
fn settings(proving_ground: &ProvingGround, more: &Value) -> Value {
    let mut resolved = crate::fetch_tiers::settings(proving_ground, more);
    if let Some(object) = resolved.as_object_mut() {
        object
            .entry("consent")
            .or_insert_with(|| json!({ "handling": "off" }));
    }
    resolved
}

/// The Proving ground's seed.
const SEED: u64 = 2315;

/// A request's headers as a site received them, their names in lowercase,
/// in order, without `host`, which each client places itself.
type Headers = Vec<(String, String)>;

/// The headers of each request `host` received for `target`, in order.
fn received(proving_ground: &ProvingGround, host: &str, target: &str) -> Vec<Headers> {
    proving_ground
        .received_requests()
        .unwrap()
        .every()
        .filter(|request| request.host.split(':').next() == Some(host) && request.target == target)
        .map(|request| {
            request
                .headers
                .iter()
                .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
                .filter(|(name, _)| name != "host")
                .collect()
        })
        .collect()
}

/// The value of `name` among `headers`.
fn header<'a>(headers: &'a Headers, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(header, _)| header == name)
        .map(|(_, value)| value.as_str())
}

/// A handler that answers no Record.
fn reads_nothing() -> impl FnMut(&mut Inside<'_>, &Value) -> Value {
    |_, _| json!({ "result": {} })
}

/// On a plain HTTP site and on one in a secure context, where a browser
/// sends its client hints and fetch metadata: the document a Label forced
/// onto `http` fetches arrives with the headers, values and order of the
/// one a Label forced onto `browser` navigates to, the `User-Agent` among
/// them.
///
/// Covers: story:5-121
#[rstest]
#[case::a_plain_http_site("access.test")]
#[case::a_site_in_a_secure_context("access.localhost")]
fn a_standard_sessions_http_tier_sends_its_browsers_document_request(#[case] host: &str) {
    if skipped_without_gui_session(
        "the `http` tier sends the full build's identity, where the headless shell shows `HeadlessChrome`",
    ) {
        return;
    }
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let finished = crawl_declaring(
        &mut engine,
        "http-identity",
        &[
            json!({ "url": proving_ground.url(host, "/identity?tier=http"), "label": "http" }),
            json!({ "url": proving_ground.url(host, "/identity?tier=browser"), "label": "browser" }),
        ],
        &json!({
            "http": { "settings": { "fetch": { "tier": "http" } } },
            "browser": { "settings": { "fetch": { "tier": "browser" } } },
        }),
        &settings(&proving_ground, &json!({})),
        &mut reads_nothing(),
    );
    assert!(engine.finished());
    assert_eq!(finished["result"]["requests"]["succeeded"], 2, "{finished}");

    let over_http = received(&proving_ground, host, "/identity?tier=http");
    let navigated = received(&proving_ground, host, "/identity?tier=browser");
    assert_eq!(navigated.len(), 1, "{navigated:?}");
    assert!(
        header(&navigated[0], "user-agent").is_some_and(|agent| agent.contains(" Chrome/")),
        "{navigated:?}"
    );
    assert_eq!(over_http, navigated);
}

/// Over TLS on a host that answers HTTP/2 (`fetch-edge.test`), trusted
/// through `tls.trusted_cas` with robots.txt disabled so the document is
/// the Session's first request to the origin: the document a Label forced
/// onto `http` fetches arrives over `h2` with the same headers, values and
/// order as the one a Label forced onto `browser` navigates to, `priority`
/// included (ADR 0021; issue 2534).
///
/// Covers: story:5-121
#[test]
fn a_standard_sessions_http_tier_sends_its_browsers_document_request_over_tls_http2() {
    const HOST: &str = "fetch-edge.test";
    if skipped_without_gui_session(
        "the `http` tier sends the full build's identity, where the headless shell shows `HeadlessChrome`",
    ) {
        return;
    }
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&format!(
        "tls.trusted_cas.\"{HOST}\" = ['{}']\n",
        proving_ground.description().ca.display()
    ));
    let mut engine = engine(&env);
    let secure = |path: &str| format!("https://{HOST}:{}{path}", proving_ground.address().port());

    let finished = crawl_declaring(
        &mut engine,
        "http-identity-tls-h2",
        &[
            json!({ "url": secure("/target?tier=http"), "label": "http" }),
            json!({ "url": secure("/target?tier=browser"), "label": "browser" }),
        ],
        &json!({
            "http": { "settings": { "fetch": { "tier": "http" } } },
            "browser": { "settings": { "fetch": { "tier": "browser" } } },
        }),
        &settings(
            &proving_ground,
            &json!({ "site_preferences": { "respect_robots_txt": false } }),
        ),
        &mut reads_nothing(),
    );
    assert!(engine.finished());
    assert_eq!(finished["result"]["requests"]["succeeded"], 2, "{finished}");

    let over_http = observed(&proving_ground, HOST, "/target?tier=http");
    let navigated = observed(&proving_ground, HOST, "/target?tier=browser");
    assert_eq!((over_http.len(), navigated.len()), (1, 1));
    assert_eq!(
        (
            over_http[0].protocol.as_str(),
            navigated[0].protocol.as_str()
        ),
        ("h2", "h2"),
        "raw http={:?}\nraw browser={:?}",
        over_http[0].headers,
        navigated[0].headers
    );
    let over_http_headers = received(&proving_ground, HOST, "/target?tier=http");
    let navigated_headers = received(&proving_ground, HOST, "/target?tier=browser");
    assert_eq!(over_http_headers, navigated_headers);
    assert_eq!(
        header(&over_http_headers[0], "priority"),
        Some("u=0, i"),
        "{over_http_headers:?}"
    );
}

/// Over TLS HTTP/2, the robots.txt read, the first hop and each redirect
/// hop carry `priority: u=0, i` while a request setting its own `priority`
/// keeps it; over HTTP/1.1 (plain or over TLS), no `priority` is added
/// (ADR 0021; issue 2534).
///
/// Covers: story:5-121, story:5-124
#[test]
fn http2_priority_follows_protocol_hops_and_caller_override() {
    const H2_HOST: &str = "fetch-edge.test";
    const H1_TLS_HOST: &str = "h1.fetch-edge.test";
    const PLAIN_HOST: &str = "access.test";
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&format!(
        "tls.trusted_cas.\"{H2_HOST}\" = ['{}']\n",
        proving_ground.description().ca.display()
    ));
    let mut engine = engine(&env);
    let port = proving_ground.address().port();
    let h2_redirect = format!("https://{H2_HOST}:{port}/redirect/301");
    let h2_custom = format!("https://{H2_HOST}:{port}/target?custom-priority");
    let h1_tls_redirect = format!("https://{H1_TLS_HOST}:{port}/redirect/301");
    let plain_url = proving_ground.url(PLAIN_HOST, "/identity");

    let finished = crawl_with(
        &mut engine,
        "http-identity-priority",
        &[
            json!({ "url": h2_redirect, "label": "page" }),
            json!({ "url": h1_tls_redirect, "label": "page" }),
            json!({ "url": plain_url, "label": "page" }),
        ],
        &settings(&proving_ground, &json!({ "fetch": { "tier": "http" } })),
        &mut |inside: &mut Inside<'_>, handle: &Value| {
            if handle["crawl_request"]["url"]
                .as_str()
                .is_some_and(|url| url.starts_with(&format!("https://{H2_HOST}:")))
            {
                let answer = inside.call(
                    "page.request",
                    &json!({
                        "page_id": handle["page_id"],
                        "url": h2_custom,
                        "headers": { "Priority": "u=3" },
                    }),
                );
                assert_eq!(answer["result"]["status"], 200, "{answer}");
            }
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());
    assert_eq!(finished["result"]["requests"]["succeeded"], 3, "{finished}");

    for target in ["/robots.txt", "/redirect/301", "/target"] {
        let h2_requests = observed(&proving_ground, H2_HOST, target);
        assert_eq!(h2_requests.len(), 1, "h2 {target}: {h2_requests:?}");
        assert_eq!(h2_requests[0].protocol, "h2");
        let h2_headers = received(&proving_ground, H2_HOST, target);
        assert_eq!(
            h2_headers[0].last(),
            Some(&("priority".to_owned(), "u=0, i".to_owned())),
            "h2 {target}: {h2_headers:?}"
        );

        let h1_requests = observed(&proving_ground, H1_TLS_HOST, target);
        assert_eq!(h1_requests.len(), 1, "h1-tls {target}: {h1_requests:?}");
        assert_eq!(h1_requests[0].protocol, "http/1.1");
        let h1_headers = received(&proving_ground, H1_TLS_HOST, target);
        assert_eq!(
            header(&h1_headers[0], "priority"),
            None,
            "h1-tls {target}: {h1_headers:?}"
        );
    }

    let custom = observed(&proving_ground, H2_HOST, "/target?custom-priority");
    assert_eq!(custom.len(), 1, "{custom:?}");
    assert_eq!(custom[0].protocol, "h2");
    let custom_headers = received(&proving_ground, H2_HOST, "/target?custom-priority");
    let priorities: Vec<&str> = custom_headers[0]
        .iter()
        .filter(|(name, _)| name == "priority")
        .map(|(_, value)| value.as_str())
        .collect();
    assert_eq!(priorities, vec!["u=3"], "{custom_headers:?}");

    let plain = observed(&proving_ground, PLAIN_HOST, "/identity");
    assert_eq!(plain.len(), 1, "{plain:?}");
    assert_eq!(plain[0].protocol, "http/1.1");
    let plain_headers = received(&proving_ground, PLAIN_HOST, "/identity");
    assert_eq!(
        header(&plain_headers[0], "priority"),
        None,
        "plain: {plain_headers:?}"
    );
}

/// A crawl request forced onto `http` whose URL redirects: the robots.txt
/// read before it, its first hop and the hop its redirect leads to each
/// carry the Session's `User-Agent` and one header set.
///
/// Covers: story:5-121, story:5-124
#[test]
fn the_robots_txt_read_and_each_redirect_hop_carry_the_sessions_identity() {
    const HOST: &str = "fetch-edge.test";
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let finished = crawl_with(
        &mut engine,
        "http-identity-hops",
        &[json!({ "url": proving_ground.url(HOST, "/redirect/301"), "label": "page" })],
        &settings(&proving_ground, &json!({ "fetch": { "tier": "http" } })),
        &mut reads_nothing(),
    );
    assert!(engine.finished());
    assert_eq!(finished["result"]["requests"]["succeeded"], 1, "{finished}");

    let robots_txt = received(&proving_ground, HOST, "/robots.txt");
    let first = received(&proving_ground, HOST, "/redirect/301");
    let hop = received(&proving_ground, HOST, "/target");
    assert_eq!(
        (robots_txt.len(), first.len(), hop.len()),
        (1, 1, 1),
        "{robots_txt:?} {first:?} {hop:?}"
    );
    assert!(
        header(&first[0], "user-agent").is_some_and(|agent| agent.contains(" Chrome/")),
        "{first:?}"
    );
    assert_eq!((&robots_txt[0], &hop[0]), (&first[0], &first[0]));
}

/// A `page.request` on a page the `http` tier served sets `Accept` and a
/// header of its own: the site receives both as the request set them, and
/// the Session's `User-Agent` beside them.
///
/// Covers: story:5-121
#[test]
fn a_requests_own_headers_stay_over_the_sessions() {
    const HOST: &str = "access.test";
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let asked = proving_ground.url(HOST, "/identity?asked");

    let finished = crawl_with(
        &mut engine,
        "http-identity-own-headers",
        &[json!({ "url": proving_ground.url(HOST, "/identity"), "label": "page" })],
        &settings(&proving_ground, &json!({ "fetch": { "tier": "http" } })),
        &mut |inside: &mut Inside<'_>, handle: &Value| {
            let answer = inside.call(
                "page.request",
                &json!({
                    "page_id": handle["page_id"],
                    "url": asked,
                    "headers": { "Accept": "application/json", "x-own": "1" },
                }),
            );
            assert_eq!(answer["result"]["status"], 200, "{answer}");
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());
    assert_eq!(finished["result"]["requests"]["succeeded"], 1, "{finished}");

    let document = received(&proving_ground, HOST, "/identity");
    let requested = received(&proving_ground, HOST, "/identity?asked");
    assert_eq!((document.len(), requested.len()), (1, 1), "{requested:?}");
    let accepts: Vec<&str> = requested[0]
        .iter()
        .filter(|(name, _)| name == "accept")
        .map(|(_, value)| value.as_str())
        .collect();
    assert_eq!(
        (
            accepts,
            header(&requested[0], "x-own"),
            header(&requested[0], "user-agent"),
        ),
        (
            vec!["application/json"],
            Some("1"),
            header(&document[0], "user-agent"),
        )
    );
    assert!(header(&document[0], "user-agent").is_some());
}

/// On a plain HTTP site and on one in a secure context: a `GET` `page.request`
/// with no header of its own, a `POST` with a body and a `Content-Type`, and
/// a request setting its own headers each arrive with the same headers, values
/// and order from a page served on `http` as from a browser page (ADR 0021;
/// issue 2536).
///
/// Covers: story:5-121
#[rstest]
#[case::a_plain_http_site("access.test")]
#[case::a_site_in_a_secure_context("access.localhost")]
fn a_page_request_on_the_http_tier_matches_one_from_a_browser_page(#[case] host: &str) {
    // `{"ok":true}` in Base64.
    const POST_BODY: &str = "eyJvayI6dHJ1ZX0=";
    if skipped_without_gui_session(
        "the `http` tier sends the full build's identity, where the headless shell shows `HeadlessChrome`",
    ) {
        return;
    }

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let finished = crawl_declaring(
        &mut engine,
        "http-identity-page-request",
        &[
            json!({ "url": proving_ground.url(host, "/consistency/1?page=http"), "label": "http" }),
            json!({ "url": proving_ground.url(host, "/consistency/1?page=browser"), "label": "browser" }),
        ],
        &json!({
            "http": { "settings": { "fetch": { "tier": "http" } } },
            "browser": { "settings": { "fetch": { "tier": "browser" } } },
        }),
        &settings(&proving_ground, &json!({})),
        &mut |inside: &mut Inside<'_>, handle: &Value| {
            let tier = if handle["crawl_request"]["url"]
                .as_str()
                .is_some_and(|url| url.contains("page=http"))
            {
                "http"
            } else {
                "browser"
            };
            let get = inside.call(
                "page.request",
                &json!({
                    "page_id": handle["page_id"],
                    "url": proving_ground.url(host, &format!("/consistency/2?req=get&tier={tier}")),
                }),
            );
            assert_eq!(get["result"]["status"], 200, "{get}");
            let post = inside.call(
                "page.request",
                &json!({
                    "page_id": handle["page_id"],
                    "url": proving_ground.url(host, &format!("/consistency/2?req=post&tier={tier}")),
                    "method": "POST",
                    "headers": { "Content-Type": "application/json" },
                    "post_data": POST_BODY,
                }),
            );
            assert!(post["result"]["status"].is_u64(), "{post}");
            let own = inside.call(
                "page.request",
                &json!({
                    "page_id": handle["page_id"],
                    "url": proving_ground.url(host, &format!("/consistency/2?req=own&tier={tier}")),
                    "headers": { "Accept": "application/json", "x-own": "1" },
                }),
            );
            assert_eq!(own["result"]["status"], 200, "{own}");
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());
    assert_eq!(finished["result"]["requests"]["succeeded"], 2, "{finished}");

    let mut mismatches = Vec::new();
    for kind in ["get", "post", "own"] {
        let over_http = received(
            &proving_ground,
            host,
            &format!("/consistency/2?req={kind}&tier=http"),
        );
        let via_browser = received(
            &proving_ground,
            host,
            &format!("/consistency/2?req={kind}&tier=browser"),
        );
        assert_eq!(via_browser.len(), 1, "{kind}: {via_browser:?}");
        if over_http != via_browser {
            mismatches.push(format!(
                "{host} {kind}:\n  http:    {over_http:?}\n  browser: {via_browser:?}"
            ));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// Each observed request `host` received for `target`, in order.
fn observed(proving_ground: &ProvingGround, host: &str, target: &str) -> Vec<ObservedRequest> {
    proving_ground
        .received_requests()
        .unwrap()
        .every()
        .filter(|request| request.host.split(':').next() == Some(host) && request.target == target)
        .cloned()
        .collect()
}

/// An `identified` Session's own HTTP transport (`fetch.tier: http`) sends
/// the product user agent (`goodfetch-foxhound/<version>`, with an optional
/// ` (+<contact>)` from `identified.contact`), none of the browser document
/// headers claiming a browser (`Sec-CH-UA*`), and a verified Web Bot Auth
/// signature on its document, its redirect hops and its robots.txt read
/// (ADRs 0021, 0045 and 0090; issue 2497).
///
/// Covers: setting:identified.contact, setting:identified.signing_key, setting:identified.signature_agent, story:5-121
#[expect(
    clippy::doc_markdown,
    reason = "Covers: lists bare Feature IDs (ADR 0072)"
)]
#[rstest]
#[case::without_contact(None)]
#[case::with_contact(Some("https://bot.example/contact"))]
fn an_identified_sessions_http_tier_sends_the_product_user_agent_and_signature(
    #[case] contact: Option<&str>,
) {
    const REDIRECT_HOST: &str = "fetch-edge.test";
    const SECURE_HOST: &str = "access.localhost";
    const KEY_ENV: &str = "BOT_TEST_IDENTIFIED_HTTP_KEY";

    let key = new_key().expect("a fresh Ed25519 key");
    let public = public_key(&key).expect("the key's public half");
    let directory = format!(
        "data:application/http-message-signatures-directory;base64,{}",
        BASE64.encode(json!({ "keys": [public] }).to_string().as_bytes())
    );

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = attached_with(&env, Some(Duration::from_secs(60)), |command| {
        command.env(KEY_ENV, key.expose_secret());
    });

    let mut identified = json!({
        "signing_key": format!("env:{KEY_ENV}"),
        "signature_agent": directory,
    });
    if let Some(address) = contact {
        identified["contact"] = json!(address);
    }

    let finished = crawl_with(
        &mut engine,
        "http-identity-identified",
        &[
            json!({ "url": proving_ground.url(REDIRECT_HOST, "/redirect/301"), "label": "page" }),
            json!({ "url": proving_ground.url(SECURE_HOST, "/identity"), "label": "page" }),
        ],
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "http" },
                "browser": { "access_mode": "identified" },
                "identified": identified,
            }),
        ),
        &mut reads_nothing(),
    );
    assert!(engine.finished());
    assert_eq!(finished["result"]["requests"]["succeeded"], 2, "{finished}");

    let version = env!("CARGO_PKG_VERSION");
    let expected_ua = match contact {
        Some(address) => format!("goodfetch-foxhound/{version} (+{address})"),
        None => format!("goodfetch-foxhound/{version}"),
    };

    for (host, target, verifies_inline) in [
        (REDIRECT_HOST, "/robots.txt", true),
        (REDIRECT_HOST, "/redirect/301", true),
        (REDIRECT_HOST, "/target", true),
        (SECURE_HOST, "/robots.txt", false),
        (SECURE_HOST, "/identity", false),
    ] {
        let requests = observed(&proving_ground, host, target);
        assert_eq!(requests.len(), 1, "{host}{target}: {requests:?}");
        let request = &requests[0];
        let headers: Headers = request
            .headers
            .iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
            .collect();
        assert_eq!(
            header(&headers, "user-agent"),
            Some(expected_ua.as_str()),
            "{host}{target}: {headers:?}"
        );
        let browser_headers: Vec<&str> = headers
            .iter()
            .filter(|(name, _)| {
                name.starts_with("sec-ch-ua")
                    || name.starts_with("sec-fetch-")
                    || name == "upgrade-insecure-requests"
            })
            .map(|(name, _)| name.as_str())
            .collect();
        assert!(
            browser_headers.is_empty(),
            "{host}{target} carried browser headers: {browser_headers:?}"
        );
        let signature = request
            .message_signature
            .as_ref()
            .unwrap_or_else(|| panic!("{host}{target} carried no Web Bot Auth signature"));
        assert_eq!(
            signature["signature_agent"],
            json!(format!("\"{directory}\"")),
            "{host}{target}: {signature}"
        );
        assert!(
            signature["signature"]
                .as_str()
                .is_some_and(|s| s.starts_with("sig1=:")),
            "{host}{target}: {signature}"
        );
        if verifies_inline {
            let verification = &signature["verification"];
            assert_eq!(
                (&verification["verified"], &verification["key_id"]),
                (&json!(true), &json!(public.kid)),
                "{host}{target}: {signature}"
            );
        }
    }
}

/// An `identified` Session's HTTP transport with `identified.signature_profile: "ietf_01"`
/// emits `Signature-Agent: sig1="<url>"` (RFC 9651 `sf-dictionary`) and covers
/// `("@authority" "signature-agent";key="sig1")`, verified by the Proving ground
/// on robots.txt, redirect hops, and the target document (ADR 0045; #4611).
///
/// Covers: setting:identified.signing_key, setting:identified.signature_agent, setting:identified.signature_profile
#[expect(
    clippy::doc_markdown,
    reason = "Covers: lists bare Feature IDs (ADR 0072)"
)]
#[test]
fn an_identified_sessions_http_tier_with_ietf_01_profile_sends_dictionary_signature() {
    const REDIRECT_HOST: &str = "fetch-edge.test";
    const KEY_ENV: &str = "BOT_TEST_IDENTIFIED_HTTP_IETF01_KEY";

    let key = new_key().expect("a fresh Ed25519 key");
    let public = public_key(&key).expect("the key's public half");
    let directory = format!(
        "data:application/http-message-signatures-directory;base64,{}",
        BASE64.encode(json!({ "keys": [public] }).to_string().as_bytes())
    );

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = attached_with(&env, Some(Duration::from_secs(60)), |command| {
        command.env(KEY_ENV, key.expose_secret());
    });

    let finished = crawl_with(
        &mut engine,
        "http-identity-ietf-01",
        &[json!({ "url": proving_ground.url(REDIRECT_HOST, "/redirect/301"), "label": "page" })],
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "http" },
                "browser": { "access_mode": "identified" },
                "identified": {
                    "signing_key": format!("env:{KEY_ENV}"),
                    "signature_agent": directory,
                    "signature_profile": "ietf_01",
                },
            }),
        ),
        &mut reads_nothing(),
    );
    assert!(engine.finished());
    assert_eq!(finished["result"]["requests"]["succeeded"], 1, "{finished}");

    let expected_agent = format!("sig1=\"{directory}\"");
    for target in ["/robots.txt", "/redirect/301", "/target"] {
        let requests = observed(&proving_ground, REDIRECT_HOST, target);
        assert_eq!(requests.len(), 1, "{REDIRECT_HOST}{target}: {requests:?}");
        let signature = requests[0]
            .message_signature
            .as_ref()
            .unwrap_or_else(|| panic!("{REDIRECT_HOST}{target} carried no Web Bot Auth signature"));
        assert_eq!(
            signature["signature_agent"],
            json!(expected_agent),
            "{REDIRECT_HOST}{target}: {signature}"
        );
        assert!(
            signature["signature_input"]
                .as_str()
                .is_some_and(|input| input.contains(r#""signature-agent";key="sig1""#)),
            "{REDIRECT_HOST}{target}: {signature}"
        );
        let verification = &signature["verification"];
        assert_eq!(
            (&verification["verified"], &verification["key_id"]),
            (&json!(true), &json!(public.kid)),
            "{REDIRECT_HOST}{target}: {signature}"
        );
    }
}

/// With `browser.locale: "fr-FR"`, a crawl request forced onto `http` sends
/// the same `Accept-Language` as a Label forced onto `browser`, and its
/// robots.txt read and redirect hops carry the same value while a request's
/// own `Accept-Language` stays over the Session's (ADR 0021; issue 2533).
///
/// Covers: story:5-121, setting:browser.locale
#[test]
fn a_standard_sessions_http_tier_matches_browser_accept_language_for_locale() {
    const HOST: &str = "access.test";
    const REDIRECT_HOST: &str = "fetch-edge.test";
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let custom_url = proving_ground.url(HOST, "/identity?custom-lang");

    let finished = crawl_declaring(
        &mut engine,
        "http-identity-locale",
        &[
            json!({ "url": proving_ground.url(HOST, "/identity?tier=http"), "label": "http" }),
            json!({ "url": proving_ground.url(HOST, "/identity?tier=browser"), "label": "browser" }),
            json!({ "url": proving_ground.url(REDIRECT_HOST, "/redirect/301"), "label": "http" }),
        ],
        &json!({
            "http": { "settings": { "fetch": { "tier": "http" } } },
            "browser": { "settings": { "fetch": { "tier": "browser" } } },
        }),
        &settings(
            &proving_ground,
            &json!({ "browser": { "locale": "fr-FR" } }),
        ),
        &mut |inside: &mut Inside<'_>, handle: &Value| {
            if handle["crawl_request"]["url"]
                .as_str()
                .is_some_and(|url| url.contains("tier=http"))
            {
                let answer = inside.call(
                    "page.request",
                    &json!({
                        "page_id": handle["page_id"],
                        "url": custom_url,
                        "headers": { "Accept-Language": "ja-JP,ja;q=0.9" },
                    }),
                );
                assert_eq!(answer["result"]["status"], 200, "{answer}");
            }
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());
    assert_eq!(finished["result"]["requests"]["succeeded"], 3, "{finished}");

    let over_http = received(&proving_ground, HOST, "/identity?tier=http");
    let navigated = received(&proving_ground, HOST, "/identity?tier=browser");
    assert_eq!((over_http.len(), navigated.len()), (1, 1));
    let expected = header(&navigated[0], "accept-language");
    assert_eq!(
        header(&over_http[0], "accept-language"),
        expected,
        "http={over_http:?} browser={navigated:?}"
    );
    assert!(
        expected.is_some_and(|value| value.starts_with("fr-FR")),
        "browser={navigated:?}"
    );

    let robots = received(&proving_ground, REDIRECT_HOST, "/robots.txt");
    let redirect = received(&proving_ground, REDIRECT_HOST, "/redirect/301");
    let target = received(&proving_ground, REDIRECT_HOST, "/target");
    assert_eq!(
        (
            header(&robots[0], "accept-language"),
            header(&redirect[0], "accept-language"),
            header(&target[0], "accept-language"),
        ),
        (expected, expected, expected)
    );

    let custom = received(&proving_ground, HOST, "/identity?custom-lang");
    assert_eq!(
        header(&custom[0], "accept-language"),
        Some("ja-JP,ja;q=0.9")
    );
}

/// With no `browser.locale` on a host whose `LANG` is not English, a crawl
/// request forced onto `http` sends the same `Accept-Language` as a Label
/// forced onto `browser` (ADR 0021; issue 2533).
///
/// Covers: story:5-121
#[test]
fn a_standard_sessions_http_tier_matches_browser_accept_language_for_host_lang() {
    const HOST: &str = "access.test";
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = goodfetch_test_support::browser_cache(&env)
        .expect("Playwright's Chrome for Testing is installed");
    let mut engine = attached_with(&env, Some(Duration::from_secs(60)), |command| {
        command
            .env(goodfetch_protocol::settings::BROWSERS_PATH_VARIABLE, &cache)
            .env("LANG", "fr_FR.UTF-8");
    });

    let finished = crawl_declaring(
        &mut engine,
        "http-identity-host-lang",
        &[
            json!({ "url": proving_ground.url(HOST, "/identity?tier=http"), "label": "http" }),
            json!({ "url": proving_ground.url(HOST, "/identity?tier=browser"), "label": "browser" }),
        ],
        &json!({
            "http": { "settings": { "fetch": { "tier": "http" } } },
            "browser": { "settings": { "fetch": { "tier": "browser" } } },
        }),
        &settings(&proving_ground, &json!({})),
        &mut reads_nothing(),
    );
    assert!(engine.finished());
    assert_eq!(finished["result"]["requests"]["succeeded"], 2, "{finished}");

    let over_http = received(&proving_ground, HOST, "/identity?tier=http");
    let navigated = received(&proving_ground, HOST, "/identity?tier=browser");
    assert_eq!((over_http.len(), navigated.len()), (1, 1));
    let expected = header(&navigated[0], "accept-language");
    assert_eq!(
        header(&over_http[0], "accept-language"),
        expected,
        "http={over_http:?} browser={navigated:?}"
    );
    assert!(
        expected.is_some_and(|value| value.starts_with("fr-FR")),
        "browser={navigated:?}"
    );
}

/// An `identified` crawl missing `identified.signing_key`, or combining
/// `browser.access_mode: "identified"` with a masking `stealth.fingerprint_method`
/// in the same layer, fails `crawl.start` synchronously with `setting_invalid`
/// rather than starting and failing asynchronously with `run_state_unavailable`
/// (ADRs 0021 and 0045; issue 2497).
///
/// Covers: setting:browser.access_mode, setting:identified.signing_key
#[expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#[rstest]
#[case::unsigned_identified(json!({
    "fetch": { "tier": "http" },
    "browser": { "access_mode": "identified" },
}))]
#[case::identified_beside_masking_method(json!({
    "fetch": { "tier": "http" },
    "browser": { "access_mode": "identified" },
    "stealth": { "fingerprint_method": "basic" },
    "identified": {
        "signing_key": "env:BOT_TEST_UNUSED_KEY",
        "signature_agent": "https://bot.example",
    },
}))]
fn identified_crawl_with_invalid_access_mode_settings_fails_crawl_start_synchronously(
    #[case] extra: Value,
) {
    const HOST: &str = "access.test";
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "start",
        "method": "crawl.start",
        "params": {
            "run_id": "http-identity-invalid",
            "seeds": [{ "url": proving_ground.url(HOST, "/identity"), "label": "page" }],
            "labels": { "page": {} },
            "settings": settings(&proving_ground, &extra),
        },
    }));
    let answer = engine.next().expect("crawl.start reply");
    assert_eq!(
        answer["error"]["data"]["code"], "setting_invalid",
        "{answer}"
    );
}

/// An `identified` `fetch.tier: http` crawl whose `identified.signing_key`
/// Secret reference cannot be resolved ends the Run with the Secret
/// provider's own error code rather than `run_state_unavailable` (ADR 0045;
/// issue 2497).
///
/// Covers: setting:identified.signing_key
#[expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#[test]
fn identified_http_crawl_with_missing_signing_secret_fails_with_secret_error() {
    const HOST: &str = "access.test";
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let finished = crawl_with(
        &mut engine,
        "http-identity-missing-secret",
        &[json!({ "url": proving_ground.url(HOST, "/identity"), "label": "page" })],
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "http" },
                "browser": { "access_mode": "identified" },
                "identified": {
                    "signing_key": "env:GOODFETCH_MISSING_IDENTIFIED_KEY_2497",
                    "signature_agent": "https://bot.example",
                },
            }),
        ),
        &mut reads_nothing(),
    );
    assert!(engine.finished());
    assert_eq!(
        finished["error"]["data"]["code"], "secret_unavailable",
        "{finished}"
    );
    assert_eq!(
        finished["error"]["data"]["failure"], "missing",
        "{finished}"
    );
}

/// On Linux arm64 and musl Release-suite cells where `ci/host/distribution-chromium.sh`
/// installs the distribution's Chromium (issue 2556; ADR 0021): a crawl forced
/// onto `http` sends the `User-Agent` and document request header set a Label
/// forced onto `browser` sends on its navigation, in the same order.
///
/// Where `Platform::current()` selects `BrowserSource::Installed` (Linux arm64
/// and musl hosts), the engine starts without `GOODFETCH_BROWSERS_PATH` so
/// both tiers read and launch the distribution's Chromium directly. On a
/// static `linux-x64-musl` binary running on a glibc host (issue 2740),
/// `Platform::current()` selects the pinned build for launches, so this also
/// verifies that the installed distribution Chromium's `--version` derives a
/// document request through `DocumentRequest::of_source`.
///
/// Excluded by `.config/nextest.toml` outside `linux-arm64-gnu`,
/// `linux-arm64-musl` and `linux-x64-musl`.
///
/// Covers: story:5-121
#[rstest]
#[case::a_plain_http_site("access.test")]
#[case::a_site_in_a_secure_context("access.localhost")]
fn a_standard_sessions_http_tier_sends_the_distribution_chromiums_document_request(
    #[case] host: &str,
) {
    if skipped_without_gui_session(
        "the `http` tier sends the full build's identity, where the headless shell shows `HeadlessChrome`",
    ) {
        return;
    }
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let default_source = browser_source(
        Platform::current(),
        &BrowserChoice::Default,
        &BTreeMap::new(),
    );
    let mut engine = match default_source {
        BrowserSource::Installed { .. } => {
            attached_with(&env, Some(Duration::from_secs(60)), |_| {})
        }
        BrowserSource::Pinned { .. } => {
            // Static linux-x64-musl on a glibc runner (#2740): still verify
            // that the distribution's Chromium installed by
            // `ci/host/distribution-chromium.sh` answers `--version` and
            // derives a document request.
            let candidates: Vec<PathBuf> = [
                "/usr/bin/chromium",
                "/usr/bin/chromium-browser",
                "/usr/lib/chromium/chromium",
            ]
            .into_iter()
            .map(PathBuf::from)
            .collect();
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            let derived = goodfetch_test_support::runtime().block_on(DocumentRequest::of_source(
                BrowserSource::Installed {
                    candidates,
                    notice: None,
                },
                &[],
                &owner.blocking_threads(),
                &Clock::system(),
            ));
            assert!(
                matches!(derived, Ok(Some(_))),
                "expected distribution Chromium to derive a document request: {derived:?}"
            );
            engine(&env)
        }
    };

    let finished = crawl_declaring(
        &mut engine,
        "http-identity-distribution-chromium",
        &[
            json!({ "url": proving_ground.url(host, "/identity?tier=http"), "label": "http" }),
            json!({ "url": proving_ground.url(host, "/identity?tier=browser"), "label": "browser" }),
        ],
        &json!({
            "http": { "settings": { "fetch": { "tier": "http" } } },
            "browser": { "settings": { "fetch": { "tier": "browser" } } },
        }),
        &settings(&proving_ground, &json!({})),
        &mut reads_nothing(),
    );
    assert!(engine.finished());
    assert_eq!(finished["result"]["requests"]["succeeded"], 2, "{finished}");

    let over_http = received(&proving_ground, host, "/identity?tier=http");
    let navigated = received(&proving_ground, host, "/identity?tier=browser");
    assert_eq!(navigated.len(), 1, "{navigated:?}");
    assert!(
        header(&navigated[0], "user-agent").is_some_and(|agent| agent.contains(" Chrome/")),
        "{navigated:?}"
    );
    assert_eq!(over_http, navigated);
}
