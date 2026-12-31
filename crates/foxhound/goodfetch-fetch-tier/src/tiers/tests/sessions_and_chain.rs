//! Session local-source transport pools, Accept-Language, browser redirect chains, robots.txt, release options, header preservation, and `HandOver` isolation tests.

use std::sync::Arc;

use goodfetch_engine::clock::Clock;

use super::super::http_tier::SessionTransports;
use super::fixtures::*;

/// After the last Session holding a local source closes, the tier holds no
/// transport for that source, and a later Session given the same source
/// builds a new one.
#[test]
fn after_the_last_session_for_a_local_source_closes_its_transport_is_dropped_and_rebuilt() {
    let sessions = SessionTransports::owned(
        config(),
        None,
        None,
        None,
        None,
        goodfetch_engine::sync::StateOwner::new(|| {}),
    );
    let local = source(2);

    let first = sessions.of(&session("s1"), &local).unwrap().0;
    let same_session = sessions.of(&session("s1"), &local).unwrap().0;
    assert!(Arc::ptr_eq(&first, &same_session));
    assert_eq!(kept_count(&sessions), 1);

    sessions.forget(&session("s1"));
    assert_eq!(kept_count(&sessions), 0);

    let rebuilt = sessions.of(&session("s2"), &local).unwrap().0;
    assert!(!Arc::ptr_eq(&first, &rebuilt));
    assert_eq!(kept_count(&sessions), 1);
}

/// A source still held by an open Session keeps its transport when another
/// Session on the same source closes, and drops it once the last open
/// Session closes.
#[test]
fn a_local_source_keeps_its_transport_while_another_open_session_holds_it() {
    let sessions = SessionTransports::owned(
        config(),
        None,
        None,
        None,
        None,
        goodfetch_engine::sync::StateOwner::new(|| {}),
    );
    let local = source(3);

    let first = sessions.of(&session("s1"), &local).unwrap().0;
    let second = sessions.of(&session("s2"), &local).unwrap().0;
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(kept_count(&sessions), 1);

    sessions.forget(&session("s1"));
    let third = sessions.of(&session("s3"), &local).unwrap().0;
    assert!(Arc::ptr_eq(&first, &third));
    assert_eq!(kept_count(&sessions), 1);

    sessions.forget(&session("s2"));
    assert_eq!(kept_count(&sessions), 1);

    sessions.forget(&session("s3"));
    assert_eq!(kept_count(&sessions), 0);

    let fresh = sessions.of(&session("s4"), &local).unwrap().0;
    assert!(!Arc::ptr_eq(&first, &fresh));
}

/// Two Sessions of one Run bound through [`HttpTier::of_session`] with
/// different `browser.locale` values each send their own `Accept-Language`
/// over the wire (whether holding a Session-specific local address or sharing
/// the Run's transport, and keeping per-Session cookies), while preserving
/// the Run's browser `User-Agent` (ADR 0021; issue 2533).
///
/// Covers: `story:5-121`, `setting:browser.locale`
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test builds a test runtime for a local loopback HTTP fixture"
)]
#[expect(
    clippy::disallowed_types,
    reason = "loopback test fixture listener inspecting wire headers (ADR 0060)"
)]
#[tokio::test]
async fn two_sessions_of_one_run_with_different_locales_present_their_own_accept_language() {
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_protocol::catalog::Product;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use url::Url;

    use crate::driver::Hop;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    let (run_tier, _bounds) = loopback_browser_run_tier(&resolved);

    let french_id = session("s-fr");
    let german_id = session("s-de");
    let french = run_tier
        .of_session(&french_id, None, Some(&source(1)), Some("fr-FR"))
        .unwrap()
        .keeping_cookies_of(&french_id);
    let german = run_tier
        .of_session(&german_id, None, None, Some("de-DE"))
        .unwrap()
        .keeping_cookies_of(&german_id);

    let url = Url::parse(&format!("http://{addr}/page")).unwrap();
    let hop = Hop::get(url);
    let clock = Clock::system();
    let server = async {
        let mut captured = Vec::new();
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0_u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            let raw = String::from_utf8_lossy(&buf[..n]).into_owned();
            captured.push(raw);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
        }
        captured
    };
    let client = async {
        let fr_res = french.fetch_hop(&hop, &clock).await;
        assert!(fr_res.is_ok(), "{fr_res:?}");
        let de_res = german.fetch_hop(&hop, &clock).await;
        assert!(de_res.is_ok(), "{de_res:?}");
    };
    let (raw_requests, ()) = tokio::join!(server, client);
    assert_eq!(
        raw_header(&raw_requests[0], "accept-language").as_deref(),
        Some("fr-FR")
    );
    assert_eq!(
        raw_header(&raw_requests[1], "accept-language").as_deref(),
        Some("de-DE")
    );
    assert_eq!(
        raw_header(&raw_requests[0], "user-agent"),
        raw_header(&raw_requests[1], "user-agent"),
    );
    assert!(
        raw_header(&raw_requests[0], "user-agent")
            .as_deref()
            .is_some_and(|ua| ua.contains("Chrome/141."))
    );
}

/// `BrowserChain` tracks the post-redirect method and body for `final_hop`
/// (302 turns POST into bodiless GET; 307 keeps POST and body; refresh turns
/// into bodiless GET) and keeps staged hops out of `redirects()` until
/// committed on admission or `Duplicate` (ADR 0118, ADR 0120; issue 1604).
///
/// Covers: `story:5-124`, `story:5-125`
#[test]
fn browser_chain_tracks_post_redirect_method_body_and_commits_hops_only_on_admission() {
    use bytes::Bytes;
    use goodfetch_protocol::foxhound::frontier::HttpMethod;
    use url::Url;

    use crate::chain::Redirected;
    use crate::gate::BrowserChain;

    let chain = BrowserChain::default();
    let post = HttpMethod::parse("POST").unwrap();
    let body = Bytes::from_static(b"q=1");

    // 1. POST -> 302 -> GET drops body and updates final_hop method to GET.
    chain.start("https://site.test/start", &post, Some(body.clone()));
    chain.stage_hop(
        Redirected {
            from: Url::parse("https://site.test/start").unwrap(),
            to: Url::parse("https://site.test/target").unwrap(),
            method: http::Method::POST,
            body: Some(body.clone()),
            status: 302,
            refresh: false,
        },
        http::Method::GET,
        None,
    );
    // Staged hop is not visible in `redirects()` until admitted/committed.
    assert!(chain.redirects().is_empty());
    let pending = chain.take_pending().expect("staged hop present");
    chain.commit_pending(pending);
    assert_eq!(chain.redirects().len(), 1);
    let final_302 = chain
        .final_hop("req-1", "https://site.test/target")
        .expect("valid URL");
    assert_eq!(final_302.method.as_str(), "GET");
    assert_eq!(final_302.body, None);

    // 2. Discarding a staged hop (e.g., OutOfScope / RobotsTxt / Retry-After)
    // leaves `redirects()` unchanged and preserves the prior method/body.
    chain.stage_hop(
        Redirected {
            from: Url::parse("https://site.test/target").unwrap(),
            to: Url::parse("https://other.test/blocked").unwrap(),
            method: http::Method::GET,
            body: None,
            status: 302,
            refresh: false,
        },
        http::Method::GET,
        None,
    );
    drop(chain.take_pending());
    assert_eq!(chain.redirects().len(), 1);

    // 3. POST -> 307 -> POST preserves method and body in `final_hop`.
    chain.start("https://site.test/start", &post, Some(body.clone()));
    chain.stage_hop(
        Redirected {
            from: Url::parse("https://site.test/start").unwrap(),
            to: Url::parse("https://site.test/kept").unwrap(),
            method: http::Method::POST,
            body: Some(body.clone()),
            status: 307,
            refresh: false,
        },
        http::Method::POST,
        Some(body.clone()),
    );
    let pending = chain.take_pending().expect("staged 307 hop");
    chain.commit_pending(pending);
    let final_307 = chain
        .final_hop("req-2", "https://site.test/kept")
        .expect("valid URL");
    assert_eq!(final_307.method.as_str(), "POST");
    assert_eq!(final_307.body, Some(body));

    // 4. Refresh stub transitions to bodiless GET upon admission.
    chain.stage_refresh(
        Url::parse("https://site.test/kept").unwrap(),
        Url::parse("https://site.test/refreshed").unwrap(),
        200,
    );
    let pending = chain.take_pending().expect("staged refresh hop");
    chain.commit_pending(pending);
    let redirects = chain.redirects();
    assert_eq!(redirects.len(), 2);
    assert_eq!(redirects[0].status, 307);
    assert!(!redirects[0].refresh);
    assert_eq!(redirects[1].status, 200);
    assert!(redirects[1].refresh);
    let final_refresh = chain
        .final_hop("req-2", "https://site.test/refreshed")
        .expect("valid URL");
    assert_eq!(final_refresh.method.as_str(), "GET");
    assert_eq!(final_refresh.body, None);
}

/// [`HttpTier::robots_txt`] treats a `3xx` lacking a valid `Location` header
/// (such as a bare `302`, an unparsable `Location`, or a `304`) as
/// `Unreachable("answered <status>")`, rather than misreporting 0 redirects as
/// hitting the 5-redirect limit; only a `3xx` with a valid `Location` still
/// redirecting after 5 hops becomes `Unavailable`.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test builds a test runtime for a local loopback HTTP fixture"
)]
#[expect(
    clippy::disallowed_types,
    reason = "loopback test fixture listener serving synthetic 3xx responses (ADR 0060)"
)]
#[tokio::test]
async fn robots_txt_distinguishes_redirect_limit_from_3xx_without_valid_location() {
    use goodfetch_engine::robots_txt::{Answer, Fetched};
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_protocol::catalog::Product;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;
    use url::Url;

    let live = LiveRun::start().await;
    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    let (run_tier, _) = loopback_browser_run_tier(&resolved);

    let responses: &[(&str, &str)] = &[
        (
            "302 without Location",
            "HTTP/1.1 302 Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ),
        (
            "304 Not Modified",
            "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n",
        ),
        (
            "302 with unparsable Location",
            "HTTP/1.1 302 Found\r\nLocation: http://[::1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ),
    ];

    for (label, raw_response) in responses {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let raw_response = *raw_response;
        let server = async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0_u8; 4096];
            let _ = stream.read(&mut buf).await.unwrap();
            stream.write_all(raw_response.as_bytes()).await.unwrap();
        };
        let location = Url::parse(&format!("http://{addr}/robots.txt")).unwrap();
        let ((), answer) =
            tokio::join!(server, run_tier.robots_txt(&live.parts.identity, &location));
        let expected_status = if raw_response.contains("304") {
            304
        } else {
            302
        };
        assert_eq!(
            answer,
            Answer::Unreachable(format!("answered {expected_status}")),
            "case: {label}"
        );
    }

    // Positive control: 6 redirects with a valid Location hit the 5-redirect
    // limit and read as Unavailable.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = async move {
        for hop in 1..=6 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0_u8; 4096];
            let _ = stream.read(&mut buf).await.unwrap();
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: /robots/{hop}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        }
    };
    let location = Url::parse(&format!("http://{addr}/robots.txt")).unwrap();
    let ((), answer) = tokio::join!(server, run_tier.robots_txt(&live.parts.identity, &location));
    assert_eq!(
        answer.fetched(),
        Fetched::Unavailable("still redirecting after the 5-redirect limit".to_owned())
    );

    live.finish().await;
}

/// Under `strict_replay`, a missing `robots.txt` propagates
/// `Answer::NotRecorded` (`response_not_recorded`) rather than synthesizing
/// HTTP 404 "no rules", while ordinary `replay` keeps ADR 0105's 404 fallback
/// intact (#4868).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives LiveRun's in-memory engine and writes a temporary WARC fixture"
)]
#[tokio::test]
async fn robots_txt_strict_replay_returns_not_recorded_while_ordinary_replay_returns_404() {
    use goodfetch_engine::robots_txt::{Answer, Fetched};
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_protocol::catalog::Product;
    use serde_json::json;
    use url::Url;

    use super::super::HttpTier;

    let warc_env = goodfetch_test_support::TestEnv::new();
    let warc_path = warc_env.folder().join("empty.warc");
    let body = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\nok";
    let warc = format!(
        "WARC/1.1\r\nWARC-Type: response\r\nWARC-Record-ID: <urn:uuid:1>\r\nWARC-Target-URI: https://example.test/page\r\nWARC-Date: 2026-12-01T00:00:00Z\r\nContent-Type: application/http; msgtype=response\r\nContent-Length: {}\r\n\r\n{body}\r\n\r\n",
        body.len()
    );
    std::fs::write(&warc_path, warc).unwrap();
    let location = Url::parse("https://example.test/robots.txt").unwrap();
    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();

    // 1. Strict replay propagates Answer::NotRecorded -> Fetched::NotRecorded.
    let strict_live = LiveRun::start_with_recording(json!({
        "mode": "strict_replay",
        "path": warc_path.display().to_string(),
    }))
    .await;
    assert!(strict_live.parts.identity.is_strict_replay());
    let strict_tier = HttpTier::build(
        None,
        None,
        &strict_live.browser,
        &strict_live.context,
        &resolved,
        None,
    )
    .await
    .unwrap();
    let strict_answer = strict_tier
        .robots_txt(&strict_live.parts.identity, &location)
        .await;
    assert!(
        matches!(strict_answer, Answer::NotRecorded(_)),
        "expected Answer::NotRecorded under strict_replay, got {strict_answer:?}"
    );
    assert!(matches!(strict_answer.fetched(), Fetched::NotRecorded(_)));
    strict_live.finish().await;

    // 2. Ordinary replay keeps ADR 0105's 404 ("no rules") fallback intact.
    let ordinary_live = LiveRun::start_with_recording(json!({
        "mode": "replay",
        "path": warc_path.display().to_string(),
    }))
    .await;
    assert!(!ordinary_live.parts.identity.is_strict_replay());
    let ordinary_tier = HttpTier::build(
        None,
        None,
        &ordinary_live.browser,
        &ordinary_live.context,
        &resolved,
        None,
    )
    .await
    .unwrap();
    let ordinary_answer = ordinary_tier
        .robots_txt(&ordinary_live.parts.identity, &location)
        .await;
    assert_eq!(
        ordinary_answer,
        Answer::Response {
            status: 404,
            body: Vec::new(),
        }
    );
    ordinary_live.finish().await;
}

/// [`super::super::release_options`] reads `crawl.browser.page_reuse`,
/// `crawl.browser.spare_page`, and `crawl.browser.spare_page_idle` from a live
/// Run's resolved settings with their catalog types (ADR 0143).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives LiveRun's in-memory engine"
)]
#[tokio::test]
async fn release_options_reads_crawl_browser_settings_from_resolved_run() {
    use std::time::Duration;

    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_page::page_value::{ReleaseOptions, SparePageMode};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::settings::SettingsLayer;
    use serde_json::json;

    let default_run = LiveRun::start().await;
    assert_eq!(
        super::super::served::release_options(&default_run.parts.identity, true),
        ReleaseOptions {
            reuse: true,
            healthy: true,
            spare_page: SparePageMode::Live,
            idle_timeout: Some(Duration::from_secs(30)),
        }
    );
    default_run.finish().await;

    let cleared_map = json!({
        "crawl": {
            "browser": {
                "page_reuse": false,
                "spare_page": "blank",
                "spare_page_idle": null,
            }
        }
    });
    let cleared = resolve(
        &Layers {
            run: Values::read(
                SettingsLayer::Run,
                cleared_map.as_object().unwrap(),
                Product::Foxhound,
            )
            .unwrap(),
            ..Layers::default()
        },
        Product::Foxhound,
        Product::Foxhound,
    )
    .unwrap();
    assert_eq!(
        super::super::served::types::release_options_from_resolved(&cleared, false),
        ReleaseOptions {
            reuse: false,
            healthy: false,
            spare_page: SparePageMode::Blank,
            idle_timeout: None,
        }
    );

    let custom_idle_map = json!({
        "crawl": {
            "browser": {
                "spare_page_idle": 5_000,
            }
        }
    });
    let custom_idle = resolve(
        &Layers {
            run: Values::read(
                SettingsLayer::Run,
                custom_idle_map.as_object().unwrap(),
                Product::Foxhound,
            )
            .unwrap(),
            ..Layers::default()
        },
        Product::Foxhound,
        Product::Foxhound,
    )
    .unwrap();
    assert_eq!(
        super::super::served::types::release_options_from_resolved(&custom_idle, true),
        ReleaseOptions {
            reuse: true,
            healthy: true,
            spare_page: SparePageMode::Live,
            idle_timeout: Some(Duration::from_secs(5)),
        }
    );
}

/// `Reqwest::send_on` collects HTTP response headers into `Headers` with
/// lowercase names, preserved repeated-header order, and lossy UTF-8 value
/// decoding (spec #4974 / #4978).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives a loopback HTTP fixture exercising Reqwest::send_on"
)]
#[expect(
    clippy::disallowed_types,
    reason = "loopback test fixture listener inspecting wire response headers (ADR 0060)"
)]
#[tokio::test]
async fn reqwest_response_headers_preserve_lowercase_repeated_order_and_lossy_utf8() {
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_protocol::catalog::Product;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use url::Url;

    use crate::driver::Hop;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    let (run_tier, _bounds) = loopback_browser_run_tier(&resolved);
    let url = Url::parse(&format!("http://{addr}/headers")).unwrap();
    let hop = Hop::get(url);
    let clock = Clock::system();

    let server = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = vec![0_u8; 4096];
        let _ = stream.read(&mut buf).await.unwrap();
        let mut raw = Vec::new();
        raw.extend_from_slice(
            b"HTTP/1.1 200 OK\r\n\
              Content-Type: text/html; charset=utf-8\r\n\
              Set-Cookie: a=1\r\n\
              X-Mixed-Case: val\xff\r\n\
              SET-COOKIE: b=2\r\n\
              X-Order: first\r\n\
              X-Order: second\r\n\
              Content-Length: 2\r\n\
              Connection: close\r\n\r\nok",
        );
        stream.write_all(&raw).await.unwrap();
    };
    let client = async { run_tier.fetch_hop(&hop, &clock).await.unwrap() };
    let ((), fetched) = tokio::join!(server, client);

    assert_eq!(fetched.status, 200);
    assert!(
        fetched
            .headers
            .iter()
            .all(|(name, _)| !name.bytes().any(|b| b.is_ascii_uppercase())),
        "all collected header names must be ASCII lowercase: {:?}",
        fetched.headers
    );
    let cookies: Vec<&str> = fetched.headers.all("set-cookie").collect();
    assert_eq!(cookies, vec!["a=1", "b=2"]);
    let ordered: Vec<&str> = fetched.headers.all("x-order").collect();
    assert_eq!(ordered, vec!["first", "second"]);
    assert_eq!(fetched.headers.get("x-mixed-case"), Some("val\u{FFFD}"));
    assert_eq!(
        fetched.headers.get("content-type"),
        Some("text/html; charset=utf-8")
    );
}

/// Regression proof for #5170 (`disp B-4`): `HandOver::with_navigation_cancelled`
/// allocates isolated `BrowserStop` and `BrowserChain` cells so a detached losing
/// tier-race navigation cannot pollute an escalating parent attempt's stop reason
/// or redirect chain, while retaining its own isolated chain if it wins.
#[test]
fn hand_over_with_navigation_cancelled_isolates_browser_stop_and_browser_chain() {
    use bytes::Bytes;
    use goodfetch_protocol::foxhound::frontier::HttpMethod;
    use goodfetch_protocol::page::ResponseRedirect;

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let (of_run, second_copies) = test_run_hand_over(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let parent = test_hand_over(&of_run, &second_copies, "req-race", 1, lease);
        parent.start_browser_chain(
            "https://shop.test/parent",
            &HttpMethod::get(),
            Some(Bytes::from_static(b"parent-body")),
        );

        let (nav_ho, cancel) = parent.with_navigation_cancelled();

        nav_ho.record_browser_stop(crate::chain::Stop::RobotsTxtUnreachable {
            message: "loser navigation stop".to_owned(),
            on_own_domain: true,
        });
        nav_ho.start_browser_chain(
            "https://shop.test/loser-start",
            &HttpMethod::parse("POST").unwrap(),
            Some(Bytes::from_static(b"loser-body")),
        );
        nav_ho.record_observed_browser_chain(
            &[ResponseRedirect {
                url: "https://shop.test/loser-start".to_owned(),
                status: 307,
                refresh: false,
            }],
            "https://shop.test/loser-end",
        );

        assert!(
            parent.take_browser_stop().is_none(),
            "parent browser_stop must not be mutated by nav_hand_over"
        );
        assert!(
            parent.browser_redirects().is_empty(),
            "parent browser_chain redirects must not be mutated by nav_hand_over"
        );
        let parent_final = parent
            .browser_final_hop("https://shop.test/parent")
            .expect("parent final_hop parses");
        assert_eq!(parent_final.method, HttpMethod::get());
        assert_eq!(
            parent_final.body.as_deref(),
            Some(b"parent-body".as_slice()),
            "parent browser_chain body must not be clobbered by nav_hand_over"
        );

        assert!(
            nav_ho.take_browser_stop().is_some(),
            "nav_hand_over must keep its own browser_stop"
        );
        assert_eq!(
            nav_ho.browser_redirects().len(),
            1,
            "nav_hand_over must keep its own redirect chain for winning races"
        );
        let nav_final = nav_ho
            .browser_final_hop("https://shop.test/loser-end")
            .expect("nav final_hop parses");
        assert_eq!(nav_final.method, HttpMethod::parse("POST").unwrap());
        assert_eq!(nav_final.body.as_deref(), Some(b"loser-body".as_slice()));

        cancel.cancel();
        assert!(nav_ho.is_navigation_cancelled());
        assert!(!parent.is_navigation_cancelled());

        live.finish().await;
    });
}

/// Behavioral proof for #5182: `HandOver::new(HandOverInputs)` initializes
/// fetch-tier-private coordination state cleanly and exposes narrow methods
/// for secret headers, browser stop/redirects, and sample capture scoping.
#[test]
fn hand_over_inputs_initialize_clean_private_state_and_narrow_methods_work() {
    use goodfetch_protocol::page::request::SecretHeader;

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let (of_run, second_copies) = test_run_hand_over(&live);
        let base = test_hand_over(
            &of_run,
            &second_copies,
            "req-narrow",
            2,
            Arc::new(AlwaysLiveLease),
        );

        assert!(!base.has_secret_headers());
        assert!(base.take_browser_stop().is_none());
        assert!(base.browser_redirects().is_empty());
        assert!(base.capture().is_none());
        assert!(base.kept_responses().is_none());
        assert!(!base.is_navigation_cancelled());

        let secrets = std::collections::BTreeMap::from([(
            "authorization".to_owned(),
            SecretHeader::Value {
                placeholder: "tok".to_owned(),
                prefix: Some("Bearer ".to_owned()),
            },
        )]);
        let updated = base.with_secret_headers(secrets);
        assert!(updated.has_secret_headers());
        assert!(!base.has_secret_headers());

        let final_hop = updated
            .browser_final_hop("https://shop.test/final")
            .expect("final hop parses");
        assert_eq!(final_hop.crawl_request, "req-narrow");
        assert_eq!(final_hop.url.as_str(), "https://shop.test/final");

        live.finish().await;
    });
}
