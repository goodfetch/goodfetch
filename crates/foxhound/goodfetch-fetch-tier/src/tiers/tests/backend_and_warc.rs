//! Fetch backend transport decoration, in-browser exclusions, WARC capture wrapping, session local-source upstreams, proxy permit withholding, and untyped PDF refresh tests.

use std::net::Ipv4Addr;
use std::sync::Arc;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::dns::ResolverConfiguration;
use goodfetch_engine::egress::Policy;

use super::fixtures::*;
use crate::transports::LocalSource;

async fn live_backend_tier() -> (LiveRun, super::super::http_tier::HttpTier) {
    use goodfetch_engine::browser_cache::BuildPlatform;
    use goodfetch_page::document_request::DocumentRequest;
    use goodfetch_page::page_value::BrowserPages;
    use serde_json::json;

    let live = LiveRun::start_with(Some(json!({
        "fetch": { "backend": "stub-backend" }
    })))
    .await;
    let resolved = live.browser.identity.settings().unwrap().resolved();
    let doc = DocumentRequest::of_build("141.0.7390.54-linux64", BuildPlatform::LinuxX64).unwrap();
    let pages: Arc<dyn BrowserPages> = Arc::new(StubBrowserPages::counting_document_requests(
        Arc::new(crate::sync::AtomicU64::new(0)),
        Some(doc),
    ));
    let tier = super::super::http_tier::HttpTier::build(
        Some(&pages),
        None,
        &live.browser,
        &live.context,
        resolved,
        None,
    )
    .await
    .expect("HttpTier::build succeeds");
    assert!(tier.has_backend());
    (live, tier)
}

/// Calling [`HttpTier::of_session`] with `locale: None` on a tier carrying a
/// prior Session `Accept-Language` override and `fetch.backend` clears
/// `Accept-Language` across ordinary, secret, attempt-bound, `without_backend`,
/// and engine transports (spec #5181 / #5183).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async HttpTier::build with LiveRun"
)]
#[tokio::test]
async fn backend_http_tier_clears_locale_on_none() {
    use goodfetch_engine::lease::LeaseCheck;
    use goodfetch_engine::settings::Values;
    use url::Url;

    let (live, tier) = live_backend_tier().await;
    let sid = session("s-backend-clear");
    let lease: Arc<dyn LeaseCheck> = Arc::new(AlwaysLiveLease);
    let label_values = Values::default();
    let url = Url::parse("https://canaries.test/api").unwrap();
    let default_lang = tier
        .engine_transport()
        .presents(&url)
        .get("accept-language")
        .expect("default browser document request presents Accept-Language")
        .to_owned();
    assert_ne!(default_lang, "fr-FR");

    let cleared = tier
        .of_session(&sid, None, None, Some("fr-FR"))
        .unwrap()
        .keeping_cookies_of(&sid)
        .with_attempt(lease, &label_values)
        .of_session(&sid, None, None, None)
        .unwrap();

    let (deferred, _) = cleared.deferred_transport(cleared.following());
    let engine = cleared.engine_transport();
    let secret_pr = cleared.secret_page_request_transport();
    let secret_hop = cleared.secret_hop_transport(&engine);
    let no_backend = cleared.without_backend();
    assert!(!no_backend.has_backend());
    let assert_default_locale = |transport: &dyn crate::driver::Transport, label: &str| {
        assert_eq!(
            transport.presents(&url).get("accept-language"),
            Some(default_lang.as_str()),
            "{label} must revert Accept-Language to the default"
        );
    };
    assert_default_locale(deferred.as_ref(), "deferred");
    assert_default_locale(engine.as_ref(), "engine");
    assert_default_locale(secret_pr.as_ref(), "secret_page_request");
    assert_default_locale(secret_hop.as_ref(), "secret_hop");
    assert_default_locale(no_backend.engine_transport().as_ref(), "without_backend");

    drop((no_backend, cleared, tier));
    live.finish().await;
}

/// Builder call order of `of_session`, `keeping_cookies_of`,
/// `with_warc_capture`, `with_attempt`, and `without_backend` yields identical
/// transport composition, and distinct `with_attempt` bindings invalidate the
/// cached per-Session `WithJar` chain (spec #5181 / #5183).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async HttpTier::build with LiveRun"
)]
#[tokio::test]
async fn backend_http_tier_is_builder_order_invariant_and_invalidates_per_attempt() {
    use goodfetch_engine::lease::LeaseCheck;
    use goodfetch_engine::mask::Masks;
    use goodfetch_engine::settings::Values;
    use goodfetch_protocol::foxhound::warc::WarcContent;
    use url::Url;

    let (live, tier) = live_backend_tier().await;
    let sid = session("s-backend-order");
    let lease: Arc<dyn LeaseCheck> = Arc::new(AlwaysLiveLease);
    let label_values = Values::default();
    let url = Url::parse("https://canaries.test/api").unwrap();
    let masks = Masks::new();
    let cap = warc_capture(WarcContent::All, &masks, live.browser.identity.clock());

    let order_a = tier
        .of_session(&sid, None, None, Some("de-DE"))
        .unwrap()
        .keeping_cookies_of(&sid)
        .with_warc_capture(cap.clone())
        .with_attempt(Arc::clone(&lease), &label_values)
        .without_backend();
    let order_b = tier
        .without_backend()
        .with_attempt(Arc::clone(&lease), &label_values)
        .with_warc_capture(cap)
        .keeping_cookies_of(&sid)
        .of_session(&sid, None, None, Some("de-DE"))
        .unwrap();
    assert!(!order_a.has_backend());
    assert!(!order_b.has_backend());
    assert_eq!(
        order_a
            .engine_transport()
            .presents(&url)
            .get("accept-language"),
        Some("de-DE")
    );
    assert_eq!(
        order_b
            .engine_transport()
            .presents(&url)
            .get("accept-language"),
        Some("de-DE")
    );

    let attempt_1 = tier
        .of_session(&sid, None, None, Some("de-DE"))
        .unwrap()
        .keeping_cookies_of(&sid)
        .with_attempt(Arc::clone(&lease), &label_values);
    let attempt_2 = tier
        .of_session(&sid, None, None, Some("de-DE"))
        .unwrap()
        .keeping_cookies_of(&sid)
        .with_attempt(lease, &label_values);
    assert!(!Arc::ptr_eq(
        &attempt_1.deferred_transport(attempt_1.following()).0,
        &attempt_2.deferred_transport(attempt_2.following()).0
    ));

    drop((attempt_1, attempt_2, order_a, order_b, tier));
    live.finish().await;
}

/// Send-level verification that `SecretCrawlDocument` and
/// `PageRequestTransport::Secret` bypass a configured `fetch.backend` while
/// preserving Session `Accept-Language`, Session cookies, and Response
/// recording replay when `replaying()` is true, and that `SiteFile` /
/// `BypassBackend` hops do not evict the Session's cached backend `WithJar`
/// chain (spec #5181 / #5183).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async HttpTier sends with LiveRun and WARC replay"
)]
#[tokio::test]
async fn secret_hops_skip_configured_fetch_backend_and_preserve_replay() {
    use bytes::Bytes;
    use goodfetch_engine::browser_cache::BuildPlatform;
    use goodfetch_engine::deadline::Deadline;
    use goodfetch_engine::mask::Masks;
    use goodfetch_engine::response_limits::Limits;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_page::document_request::DocumentRequest;
    use goodfetch_page::page_value::BrowserPages;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::foxhound::provenance::ResponseOrigin;
    use goodfetch_protocol::response_limits::DEFAULT_MAX_DECOMPRESSION_RATIO;
    use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_FIRST_BYTE, TIMEOUT_NAVIGATION};
    use serde_json::json;
    use url::Url;

    use super::super::http_tier::{HopPurpose, HttpTier, PageRequestTransport};
    use crate::driver::{Body, FetchBounds, Hop, Reuse, Sending, Sent, Transport, fetch};
    use crate::headers::Headers;

    struct StaticBody(Option<Bytes>);

    impl Body for StaticBody {
        fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
            let chunk = self.0.take();
            Box::pin(async move { Ok(chunk) })
        }
    }

    #[derive(Clone, Debug)]
    struct SeenRequest {
        path: String,
        accept_language: Option<String>,
        cookie: Option<String>,
    }

    struct RecordingSite {
        seen: Arc<crate::sync::Mutex<Vec<SeenRequest>>>,
    }

    impl Transport for RecordingSite {
        fn tier(&self) -> FetchTier {
            FetchTier::Http
        }

        fn send<'a>(&'a self, hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
            let path = hop.url.path().to_owned();
            let accept_language = hop.headers.get("accept-language").map(str::to_owned);
            let cookie = hop.headers.get("cookie").map(str::to_owned);
            self.seen.lock().push(SeenRequest {
                path: path.clone(),
                accept_language,
                cookie,
            });
            let mut headers = Headers::new();
            headers.push("content-type", "text/plain");
            if path == "/set-cookie" {
                headers.push("set-cookie", "sid=secret-live; Path=/");
            }
            Box::pin(async move {
                Ok(Sent {
                    status: 200,
                    headers,
                    body: Box::new(StaticBody(Some(Bytes::from_static(b"live-ok")))),
                    reused: false,
                    decoded: false,
                    certificate_exception: None,
                    custom_tls: false,
                    origin: None,
                    forwarded: false,
                })
            })
        }

        fn presents(&self, _url: &Url) -> Headers {
            let mut headers = Headers::new();
            headers.push("accept-language", "en-US");
            headers
        }
    }

    const SECRET_REPLAY_WARC: &str = concat!(
        "WARC/1.1\r\n",
        "WARC-Type: warcinfo\r\n",
        "WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000011>\r\n",
        "WARC-Date: 2026-01-05T09:00:00Z\r\n",
        "Content-Type: application/warc-fields\r\n",
        "Content-Length: 23\r\n\r\n",
        "software: goodfetch/0.1\r\n\r\n",
        "WARC/1.1\r\n",
        "WARC-Type: response\r\n",
        "WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000012>\r\n",
        "WARC-Date: 2026-01-05T09:00:01Z\r\n",
        "WARC-Target-URI: https://cache.test/page\r\n",
        "Content-Type: application/http; msgtype=response\r\n",
        "Content-Length: 55\r\n\r\n",
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<p>warc</p>\r\n\r\n",
    );

    let bounds = FetchBounds {
        first_byte: Deadline::given(&TIMEOUT_FIRST_BYTE, 30_000, SettingsLayer::Run),
        navigation: Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Run),
        limits: Limits::default(),
    };

    // 1. Live mode with configured `fetch.backend`: non-secret hops hit the
    //    backend (failing on nonexistent plugin), while Secret hops bypass it
    //    and preserve Session locale and cookies.
    let live = LiveRun::start_with(Some(json!({
        "fetch": { "backend": "nonexistent-backend" }
    })))
    .await;
    let resolved = live.browser.identity.settings().unwrap().resolved();
    let doc = DocumentRequest::of_build("141.0.7390.54-linux64", BuildPlatform::LinuxX64).unwrap();
    let pages: Arc<dyn BrowserPages> = Arc::new(StubBrowserPages::counting_document_requests(
        Arc::new(crate::sync::AtomicU64::new(0)),
        Some(doc),
    ));
    let mut tier = HttpTier::build(
        Some(&pages),
        None,
        &live.browser,
        &live.context,
        resolved,
        None,
    )
    .await
    .expect("HttpTier::build succeeds");
    assert!(tier.has_backend());
    assert!(!tier.replaying());

    let seen = Arc::new(crate::sync::Mutex::new(Vec::new()));
    tier.with_test_transport(Arc::new(RecordingSite {
        seen: Arc::clone(&seen),
    }));
    let sid = session("s-secret-backend");
    let session_tier = tier
        .of_session(&sid, None, None, Some("fr-FR"))
        .unwrap()
        .keeping_cookies_of(&sid);
    let clock = live.browser.identity.clock();

    // Interleaving `SiteFile` and `BypassBackend` does not evict the cached
    // backend `WithJar` chain for `Ordinary` hops.
    let ordinary_before = session_tier.resolve_transport(HopPurpose::Ordinary);
    let _site_file = session_tier.engine_transport();
    let _bypass = session_tier
        .resolve_transport(HopPurpose::PageRequest(PageRequestTransport::BypassBackend));
    let ordinary_after = session_tier.resolve_transport(HopPurpose::Ordinary);
    assert!(
        Arc::ptr_eq(&ordinary_before, &ordinary_after),
        "SiteFile and BypassBackend must not evict cached backend WithJar chain"
    );

    let set_cookie_url = Url::parse("https://canaries.test/set-cookie").unwrap();
    let check_url = Url::parse("https://canaries.test/secret").unwrap();

    // Non-secret hops attempt the configured backend and fail without reaching site.
    assert!(
        session_tier
            .fetch_hop(&Hop::get(check_url.clone()), &clock)
            .await
            .is_err(),
        "ordinary hop must invoke configured fetch.backend"
    );
    assert!(
        session_tier
            .send_page_request(
                &Hop::get(check_url.clone()),
                &clock,
                PageRequestTransport::Standard,
            )
            .await
            .is_err(),
        "Standard page.request must invoke configured fetch.backend"
    );
    assert!(
        seen.lock().is_empty(),
        "non-secret backend failures must not fall through to direct site transport"
    );

    // Secret `page.request` and `SecretCrawlDocument` bypass backend and share
    // Session locale + cookies.
    let secret_pr = session_tier
        .send_page_request(
            &Hop::get(set_cookie_url),
            &clock,
            PageRequestTransport::Secret,
        )
        .await
        .expect("Secret page.request must bypass configured fetch.backend");
    assert_eq!(secret_pr.status, 200);
    assert_eq!(secret_pr.body.as_ref(), b"live-ok");

    let serve_transport = session_tier.engine_transport();
    let secret_hop = session_tier.secret_hop_transport(&serve_transport);
    let secret_doc = fetch(secret_hop.as_ref(), &Hop::get(check_url), &bounds, &clock)
        .await
        .expect("SecretCrawlDocument must bypass configured fetch.backend");
    assert_eq!(secret_doc.status, 200);
    assert_eq!(secret_doc.body.as_ref(), b"live-ok");

    let recorded = seen.lock().clone();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].path, "/set-cookie");
    assert_eq!(recorded[0].accept_language.as_deref(), Some("fr-FR"));
    assert_eq!(recorded[1].path, "/secret");
    assert_eq!(recorded[1].accept_language.as_deref(), Some("fr-FR"));
    assert_eq!(recorded[1].cookie.as_deref(), Some("sid=secret-live"));

    drop((
        secret_hop,
        serve_transport,
        ordinary_before,
        ordinary_after,
        session_tier,
        tier,
    ));
    live.finish().await;

    // 2. Replaying mode with configured `fetch.backend`: both Secret hops
    //    answer from the Response recording with zero live hits and zero
    //    backend invocations.
    let replay_live = LiveRun::start_with(Some(json!({
        "fetch": { "backend": "nonexistent-backend" }
    })))
    .await;
    let warc_file = replay_live.env.folder().join("secret-replay.warc");
    std::fs::write(&warc_file, SECRET_REPLAY_WARC.as_bytes()).unwrap();
    let warc_path = warc_file.to_string_lossy().into_owned();
    let replay_owner = TaskOwner::root(BlockingPolicy::Inline);
    let replayed = replay_live
        .engine
        .recordings()
        .open_replay(
            &warc_path,
            Masks::new(),
            DEFAULT_MAX_DECOMPRESSION_RATIO,
            &replay_owner,
        )
        .await
        .expect("open_replay succeeds");
    replay_live
        .engine
        .recordings()
        .attach(replay_live.browser.identity.id().clone(), replayed);

    let replay_resolved = replay_live.browser.identity.settings().unwrap().resolved();
    let mut replay_tier = HttpTier::build(
        Some(&pages),
        None,
        &replay_live.browser,
        &replay_live.context,
        replay_resolved,
        None,
    )
    .await
    .expect("replaying HttpTier::build succeeds");
    assert!(replay_tier.has_backend());
    assert!(replay_tier.replaying());

    let replay_seen = Arc::new(crate::sync::Mutex::new(Vec::new()));
    replay_tier.with_test_transport(Arc::new(RecordingSite {
        seen: Arc::clone(&replay_seen),
    }));
    let replay_sid = session("s-secret-replay");
    let replay_session = replay_tier
        .of_session(&replay_sid, None, None, Some("fr-FR"))
        .unwrap()
        .keeping_cookies_of(&replay_sid);
    let replay_clock = replay_live.browser.identity.clock();
    let recorded_url = Url::parse("https://cache.test/page").unwrap();

    let replayed_pr = replay_session
        .send_page_request(
            &Hop::get(recorded_url.clone()),
            &replay_clock,
            PageRequestTransport::Secret,
        )
        .await
        .expect("replaying Secret page.request succeeds without backend");
    assert_eq!(replayed_pr.body.as_ref(), b"<p>warc</p>");
    assert!(matches!(
        replayed_pr.origin,
        Some(ResponseOrigin::ResponseRecording { .. })
    ));

    let replay_serve = replay_session.engine_transport();
    let replay_secret_hop = replay_session.secret_hop_transport(&replay_serve);
    let replayed_doc = fetch(
        replay_secret_hop.as_ref(),
        &Hop::get(recorded_url),
        &bounds,
        &replay_clock,
    )
    .await
    .expect("replaying SecretCrawlDocument succeeds without backend");
    assert_eq!(replayed_doc.body.as_ref(), b"<p>warc</p>");
    assert!(matches!(
        replayed_doc.origin,
        Some(ResponseOrigin::ResponseRecording { .. })
    ));
    assert!(
        replay_seen.lock().is_empty(),
        "replaying secret hops must not hit live transport"
    );

    drop((replay_secret_hop, replay_serve, replay_session, replay_tier));
    replay_live.finish().await;
}

/// [`HttpTier::in_browser`] excludes Response caching, cookie jars, locale
/// overrides, and Fetch backends while preserving `other_code_may_read` and
/// WARC capture regardless of `with_warc_capture` call order (spec #5181 / #5183).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async HttpTier::in_browser with ServeFixture"
)]
#[tokio::test]
async fn in_browser_excludes_cache_cookies_and_backend_while_preserving_warc_and_guard() {
    use goodfetch_engine::mask::Masks;
    use goodfetch_page::page_value::{HeldPlace, PooledSession, ReleaseOptions};
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::foxhound::warc::WarcContent;
    use goodfetch_protocol::settings::session_source::{BrowserName, SessionSource};
    use url::Url;

    let fx = ServeFixture::start(false).await;
    let (of_run, second_copies) = test_run_hand_over(&fx.live);
    let hand_over = test_hand_over(
        &of_run,
        &second_copies,
        "req-bf",
        1,
        Arc::new(AlwaysLiveLease),
    );
    let pages: Arc<dyn goodfetch_page::page_value::BrowserPages> =
        Arc::new(StubBrowserPages::counting_document_requests(
            Arc::new(crate::sync::AtomicU64::new(0)),
            None,
        ));
    let sid = session("s-in-browser-exclusions");
    let pooled = PooledSession {
        id: sid.clone(),
        source: Some(Some(SessionSource::RunningBrowser {
            browser: BrowserName::Chrome,
            domains: vec!["shop.test".to_owned()],
            path: None,
        })),
        source_origin: None,
        address_ordinal: None,
        proxy_kind: None,
        place: HeldPlace::default(),
        local_cdp: None,
    };
    let masks = Masks::new();
    let cap_before = warc_capture(WarcContent::All, &masks, fx.live.browser.identity.clock());
    let cap_after = warc_capture(WarcContent::All, &masks, fx.live.browser.identity.clock());

    let prepared = fx
        .http
        .of_session(&sid, None, None, Some("fr-FR"))
        .unwrap()
        .keeping_cookies_of(&sid);
    let warc_then_browser = prepared.with_warc_capture(cap_before).in_browser(
        Arc::clone(&pages),
        &fx.live.browser.identity,
        &pooled,
        &hand_over,
        &fx.live.context,
        ReleaseOptions::default(),
    );
    let browser_then_warc = prepared
        .in_browser(
            pages,
            &fx.live.browser.identity,
            &pooled,
            &hand_over,
            &fx.live.context,
            ReleaseOptions::default(),
        )
        .with_warc_capture(cap_after);

    let url = Url::parse("https://shop.test/ok").unwrap();
    let assert_in_browser_invariants = |tier: &super::super::HttpTier| {
        assert!(!tier.has_backend());
        assert!(!tier.replaying());
        assert_eq!(tier.sent_on(FetchTier::Http), FetchTier::BrowserFetch);
        assert!(tier.secret_hop_access(&url).other_code_may_read);
        assert_eq!(tier.engine_transport().presents(&url).get("cookie"), None);
        assert_eq!(
            tier.engine_transport()
                .presents(&url)
                .get("accept-language"),
            None
        );
        // `deferred_transport` and `engine_transport` share the single `WarcTap`.
        let (deferred, _) = tier.deferred_transport(tier.following());
        assert!(Arc::ptr_eq(&tier.engine_transport(), &deferred));
    };
    assert_in_browser_invariants(&warc_then_browser);
    assert_in_browser_invariants(&browser_then_warc);

    drop((
        warc_then_browser,
        browser_then_warc,
        prepared,
        hand_over,
        of_run,
        second_copies,
    ));
    fx.live.finish().await;
}

fn warc_run_tier() -> (super::super::HttpTier, crate::driver::FetchBounds) {
    use bytes::Bytes;
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::foxhound::fetch::FetchTier;

    use crate::driver::{Hop, Reuse, Sending, Sent, Transport};
    use crate::headers::Headers;

    struct OkTransport;

    impl Transport for OkTransport {
        fn tier(&self) -> FetchTier {
            FetchTier::Http
        }

        fn send<'a>(&'a self, _hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
            let mut headers = Headers::new();
            headers.push("content-type", "text/plain");
            Box::pin(async move {
                Ok(Sent {
                    status: 200,
                    headers,
                    body: Box::new(TestBody(Some(Bytes::from_static(b"ok")))),
                    reused: false,
                    decoded: false,
                    certificate_exception: None,
                    custom_tls: false,
                    origin: None,
                    forwarded: false,
                })
            })
        }
    }

    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    let (mut run_tier, bounds) = loopback_browser_run_tier(&resolved);
    run_tier.with_test_transport(Arc::new(OkTransport));
    (run_tier, bounds)
}

fn warc_capture(
    content: goodfetch_protocol::foxhound::warc::WarcContent,
    masks: &goodfetch_engine::mask::Masks,
    clock: Clock,
) -> crate::warc::WarcCapture {
    use goodfetch_engine::mask::Redaction;
    use goodfetch_engine::sync::StateOwner;

    crate::warc::WarcCapture::new(
        content,
        masks.for_run(Redaction::On),
        clock,
        StateOwner::new(|| {}),
    )
}

/// [`HttpTier::with_warc_capture`] and [`HttpTier::deferred_transport`] share
/// the run-level `Arc<HttpTierConfig>`, preserve cached `WithJar` reuse when
/// WARC captures documents only, and never double-wrap `WarcTap` when
/// `warc.content` is `all` or replaced (ADRs 0105 and 0122; issue #5016).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async fetch over an in-memory transport"
)]
#[tokio::test]
async fn with_warc_capture_and_deferred_transport_avoid_double_wrapping() {
    use goodfetch_engine::mask::Masks;
    use goodfetch_protocol::foxhound::warc::WarcContent;
    use url::Url;

    use crate::driver::{Hop, fetch};

    let (run_tier, bounds) = warc_run_tier();
    let s1 = session("s-warc-1");
    let clock = Clock::system();
    let masks = Masks::new();
    let hop = Hop::get(Url::parse("http://127.0.0.1/doc").unwrap());
    let session_tier = run_tier.keeping_cookies_of(&s1);
    let cached_with_jar = session_tier.deferred_transport(session_tier.following()).0;

    // `WarcContent::Documents`: non-document `engine_transport` reuses the
    // cached `WithJar` directly; `deferred_transport` wraps it once.
    let docs_capture = warc_capture(WarcContent::Documents, &masks, clock);
    let docs_tier = session_tier.with_warc_capture(docs_capture.clone());
    assert!(std::ptr::eq(run_tier.following(), docs_tier.following()));
    assert!(Arc::ptr_eq(&cached_with_jar, &docs_tier.engine_transport()));
    docs_tier.fetch_hop(&hop, &clock).await.unwrap();
    assert_eq!(docs_capture.take().len(), 0);
    let (docs_deferred, _) = docs_tier.deferred_transport(docs_tier.following());
    fetch(docs_deferred.as_ref(), &hop, &bounds, &clock)
        .await
        .unwrap();
    assert_eq!(docs_capture.take().len(), 1);

    // `WarcContent::All`: `transport` is already wrapped once, so
    // `deferred_transport` reuses it without double-capturing.
    let all_capture = warc_capture(WarcContent::All, &masks, clock);
    let all_tier = session_tier.with_warc_capture(all_capture.clone());
    assert!(std::ptr::eq(run_tier.following(), all_tier.following()));
    let (all_deferred, _) = all_tier.deferred_transport(all_tier.following());
    assert!(Arc::ptr_eq(&all_tier.engine_transport(), &all_deferred));
    fetch(all_deferred.as_ref(), &hop, &bounds, &clock)
        .await
        .unwrap();
    assert_eq!(all_capture.take().len(), 1);

    // Replacing an existing `All` capture unwraps the previous `WarcTap` so the
    // old capture records nothing and the replacement records exactly once.
    let replacement = warc_capture(WarcContent::All, &masks, clock);
    let replaced_tier = all_tier.with_warc_capture(replacement.clone());
    replaced_tier.fetch_hop(&hop, &clock).await.unwrap();
    assert_eq!(all_capture.take().len(), 0);
    assert_eq!(replacement.take().len(), 1);
}

#[rstest::rstest]
#[case::ordinary_hop(false, 0)]
#[case::document_on_the_secret_transport(true, 1)]
fn narrowing_warc_capture_to_documents_replaces_the_previous_capture(
    #[case] via_secret_transport: bool,
    #[case] expected_documents: usize,
) {
    use goodfetch_engine::mask::Masks;
    use goodfetch_protocol::foxhound::warc::WarcContent;
    use url::Url;

    use crate::driver::{Hop, fetch};

    goodfetch_test_support::runtime().block_on(async {
        let (run_tier, bounds) = warc_run_tier();
        let clock = Clock::system();
        let masks = Masks::new();
        let hop = Hop::get(Url::parse("http://127.0.0.1/doc").unwrap());
        let all_capture = warc_capture(WarcContent::All, &masks, clock);
        let docs_capture = warc_capture(WarcContent::Documents, &masks, clock);
        let narrowed = run_tier
            .keeping_cookies_of(&session("s-warc-1"))
            .with_warc_capture(all_capture.clone())
            .with_warc_capture(docs_capture.clone());

        if via_secret_transport {
            let secret = narrowed.secret_hop_transport(&narrowed.engine_transport());
            fetch(secret.as_ref(), &hop, &bounds, &clock).await.unwrap();
        } else {
            narrowed.fetch_hop(&hop, &clock).await.unwrap();
        }

        assert_eq!(all_capture.take().len(), 0);
        assert_eq!(docs_capture.take().len(), expected_documents);
    });
}

/// Answers TCP DNS `A` queries over `listener` with `127.0.0.1` and empty
/// `NOERROR` for other record types so loopback `AddressCheck` tests stay offline.
#[expect(
    clippy::disallowed_types,
    reason = "loopback test fixture TCP DNS stub verifying SessionUpstream isolation (ADR 0060)"
)]
async fn serve_loopback_dns(listener: tokio::net::TcpListener) -> ! {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            std::future::pending::<()>().await;
            unreachable!();
        };
        let mut len_buf = [0u8; 2];
        if stream.read_exact(&mut len_buf).await.is_err() {
            continue;
        }
        let len = usize::from(u16::from_be_bytes(len_buf));
        let mut buf = vec![0u8; len];
        if stream.read_exact(&mut buf).await.is_err() || len < 12 {
            continue;
        }
        let mut offset = 12;
        while offset < len && buf[offset] != 0 {
            offset += 1 + usize::from(buf[offset]);
        }
        if offset + 5 > len {
            continue;
        }
        let qtype = u16::from_be_bytes([buf[offset + 1], buf[offset + 2]]);
        let qend = offset + 5;
        let mut reply = Vec::with_capacity(qend + 16);
        reply.extend_from_slice(&buf[..2]);
        reply.extend_from_slice(&[0x81, 0x80, 0x00, 0x01]);
        if qtype == 1 {
            reply.extend_from_slice(&[0x00, 0x01, 0x00, 0x00, 0x00, 0x00]);
            reply.extend_from_slice(&buf[12..qend]);
            reply.extend_from_slice(&[
                0xc0, 0x0c, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x3c, 0x00, 0x04, 127, 0, 0,
                1,
            ]);
        } else {
            reply.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
            reply.extend_from_slice(&buf[12..qend]);
        }
        if let Ok(reply_len) = u16::try_from(reply.len()) {
            let _ = stream.write_all(&reply_len.to_be_bytes()).await;
            let _ = stream.write_all(&reply).await;
        }
    }
}

/// A Session bound to its own [`LocalSource`] overrides [`HttpTier::address_check`]
/// and [`HttpTier::bridge_upstream`] via `SessionUpstream` without mutating
/// `HttpTierConfig`'s default seen by the Run tier or sibling Sessions (ADR 0044;
/// issue #5016).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async loopback DNS/TCP isolation assertions"
)]
#[expect(
    clippy::disallowed_types,
    reason = "loopback test fixture listeners verifying SessionUpstream isolation (ADR 0060)"
)]
#[tokio::test]
async fn session_local_source_upstream_overrides_are_isolated_from_sibling_and_run_defaults() {
    use std::net::{IpAddr, Ipv6Addr};
    use std::time::Duration;

    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_protocol::catalog::Product;
    use tokio::net::TcpListener;
    use url::Url;

    use super::super::HttpTier;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tcp_port = listener.local_addr().unwrap().port();
    let dns_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dns_addr = dns_listener.local_addr().unwrap();

    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    let mut cfg = config();
    cfg.egress = Policy::new(&["*"], &[] as &[&str])
        .unwrap()
        .with_private_ranges(&["127.0.0.1"])
        .unwrap();
    cfg.resolver = ResolverConfiguration::name_servers([dns_addr]).into();
    // IPv4-only Run default keeps Route::LocalAddress active on every OS.
    cfg.local = Some(LocalSource {
        ipv4: Some(Ipv4Addr::LOCALHOST),
        ipv6: None,
        interface: None,
    });
    let (run_tier, _bounds) = HttpTier::with_config(&resolved, cfg, None);

    let s_override_id = session("s-upstream-override");
    let s_default_id = session("s-upstream-default");
    let ipv6_only = LocalSource {
        ipv4: None,
        ipv6: Some(Ipv6Addr::LOCALHOST),
        interface: None,
    };

    let s_override = run_tier
        .of_session(&s_override_id, None, Some(&ipv6_only), None)
        .unwrap();
    let s_default = run_tier
        .of_session(&s_default_id, None, None, None)
        .unwrap();
    assert!(std::ptr::eq(run_tier.following(), s_override.following()));
    assert!(std::ptr::eq(run_tier.following(), s_default.following()));

    let clock = Clock::system();
    let url = Url::parse("http://isolated.test/").unwrap();
    let deadline = Duration::from_secs(1);
    let ipv4_target = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
    let expected_v4 = Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);

    let assertions = async {
        // `s_override` (IPv6-only `LocalSource`) drops the IPv4 name server and
        // skips IPv4 TCP targets, while `s_default` and `run_tier` continue
        // using `HttpTierConfig`'s IPv4 default (including after `keeping_cookies_of`).
        let s_override_cookies = s_override.keeping_cookies_of(&s_override_id);
        let s_default_cookies = s_default.keeping_cookies_of(&s_default_id);
        for tier in [&s_override, &s_override_cookies] {
            assert_eq!(tier.address_check().connectable(&url).await, Err(None));
            assert!(
                tier.bridge_upstream()
                    .connect_tcp(&ipv4_target, tcp_port, &clock, deadline)
                    .await
                    .is_none()
            );
        }
        for tier in [&s_default, &s_default_cookies, &run_tier] {
            assert_eq!(tier.address_check().connectable(&url).await, expected_v4);
            assert!(
                tier.bridge_upstream()
                    .connect_tcp(&ipv4_target, tcp_port, &clock, deadline)
                    .await
                    .is_some()
            );
        }
        run_tier.forget_session(&s_override_id).await;
        run_tier.forget_session(&s_default_id).await;
    };

    tokio::select! {
        biased;
        () = assertions => {}
        _ = serve_loopback_dns(dns_listener) => {}
    }
    drop(listener);
}

/// When a mandatory proxy Permit cannot be acquired during `HttpTier::robots_txt`,
/// `HttpTier::robots_txt` returns `Answer::Withheld` (zero proxy hits, never
/// `Answer::Unreachable`), `SitePreferences` returns `NotAllowed::Withheld`
/// (never `RefusedBy::UnreachableRobotsTxt` / `SkipReason::RobotsTxt`), and
/// `RobotsTxtCopies` never caches the transient local withholding (#4904).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives in-memory HttpTier + SitePreferences with loopback proxy listener"
)]
#[expect(
    clippy::disallowed_types,
    reason = "loopback TcpListener asserts zero connections reached the proxy (ADR 0060)"
)]
#[tokio::test]
async fn http_tier_robots_txt_withheld_proxy_permit_preserves_local_failure_without_caching() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::Home;
    use goodfetch_engine::politeness::{
        PolitenessOptions, PolitenessTables, RunPoliteness, RunPolitenessParts, SharedPoliteness,
        SharedPolitenessParts,
    };
    use goodfetch_engine::robots_txt::Answer;
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::run::RUN_STATE_UNAVAILABLE;
    use goodfetch_protocol::settings::SettingsLayer;
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use url::Url;

    use super::super::HttpTier;
    use crate::site_preferences::{NotAllowed, Request, RobotsTxtCopies, SitePreferences};

    let live = LiveRun::start().await;
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&proxy_hits);
    let proxy_task = tokio::spawn(async move {
        while proxy_listener.accept().await.is_ok() {
            hits_c.fetch_add(1, Ordering::SeqCst);
        }
    });

    // Broken Politeness store path -> SessionProxy opens in `OpenFailed`.
    let broken_dir = live.env.home().join("robots-txt-broken-store");
    std::fs::create_dir_all(&broken_dir).unwrap();
    let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let tables = PolitenessTables {
        name: "goodfetch-page",
        statements: &["CREATE TABLE IF NOT EXISTS proxy_limits (
            key TEXT NOT NULL PRIMARY KEY,
            ready_at INTEGER,
            backoff INTEGER,
            ceiling INTEGER,
            ceiling_changed_at INTEGER,
            last_start INTEGER
        ) STRICT"],
        prepared: &[],
    };
    let home = Home::new(live.env.home().to_path_buf());
    let secrets = goodfetch_engine::secrets::Secrets::new(
        goodfetch_engine::secrets::Carried {
            environment: std::collections::BTreeMap::new(),
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: home.clone(),
            entropy: Entropy::seeded(1),
        },
        Arc::new(goodfetch_engine::audit::AuditLog::of(
            &home,
            None,
            Arc::clone(&store_owner),
        )),
        Arc::clone(&store_owner),
        live.parts.identity.clock(),
    );
    let shared = Arc::new(SharedPoliteness::new(SharedPolitenessParts {
        path: broken_dir,
        options: PolitenessOptions::default(),
        tables: vec![tables],
        holder_gone: |_, _| false,
        engine: "test-robots-txt".to_owned(),
        clock: live.parts.identity.clock(),
        secrets,
        owner: store_owner.part("Politeness store"),
    }));
    let politeness = RunPoliteness::new(RunPolitenessParts {
        shared,
        run_id: live.parts.identity.id().to_string(),
        epoch: 1,
        folder: live.parts.identity.folder().to_owned(),
        admits: false,
        on_storage_failures: Box::new(|_, _| {}),
        on_store_degraded: None,
        owner: live.parts.identity.owner().state_owner(),
    });
    let mut parts = live.parts.clone();
    parts.politeness = politeness;
    let browser_run = goodfetch_page::BrowserRun::of(&parts, &live.engine);

    let Value::Object(run_map) = json!({
        "proxy": { "server": format!("http://{proxy_addr}") },
        "politeness": { "proxy": { "concurrency": 1 } },
        "network": { "resolve": { "proxied.test": ["127.0.0.1"] } },
        "egress": { "private_ranges": ["127.0.0.0/8"] },
    }) else {
        unreachable!()
    };
    let settings = resolve(
        &Layers {
            run: Values::read(SettingsLayer::Run, &run_map, Product::Foxhound).unwrap(),
            ..Layers::default()
        },
        Product::Foxhound,
        Product::Foxhound,
    )
    .unwrap();
    let http_tier = HttpTier::build(None, None, &browser_run, &live.context, &settings, None)
        .await
        .expect("HttpTier builds with OpenFailed SessionProxy");

    let robots_url = Url::parse("http://proxied.test/robots.txt").unwrap();
    let answer = http_tier
        .robots_txt(&browser_run.identity, &robots_url)
        .await;
    match &answer {
        Answer::Withheld(withheld) => {
            assert_eq!(withheld.0.code(), RUN_STATE_UNAVAILABLE.name);
            assert!(!withheld.0.retryable());
        }
        other => panic!("expected Answer::Withheld, got {other:?}"),
    }
    assert_eq!(
        proxy_hits.load(Ordering::SeqCst),
        0,
        "withheld robots.txt must send zero bytes to proxy"
    );

    // SitePreferences propagates `NotAllowed::Withheld` (never `UnreachableRobotsTxt`)
    // and never caches the withheld result in `RobotsTxtCopies`.
    let preferences = SitePreferences::of(&settings);
    let copies = RobotsTxtCopies::of(&browser_run.identity, &live.parts.own_robots_txt);
    let page_url = Url::parse("http://proxied.test/articles/1").unwrap();
    let fetch_calls = Arc::new(AtomicUsize::new(0));
    let check_withheld_uncached = |expected_calls: usize| {
        let calls = Arc::clone(&fetch_calls);
        let observed = Arc::clone(&fetch_calls);
        let tier = http_tier.clone();
        let identity = browser_run.identity.clone();
        let preferences = &preferences;
        let copies = &copies;
        let trace = &live.parts.trace;
        let page_url = &page_url;
        async move {
            let reading = preferences
                .read_robots_txt(copies, trace, page_url, |loc| async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    tier.robots_txt(&identity, &loc).await
                })
                .await;
            let err = preferences
                .judged(
                    Request::CrawlRequest,
                    page_url,
                    reading.as_ref(),
                    |_| async { unreachable!("judged must stop at Withheld robots.txt") },
                )
                .await
                .expect_err("withheld robots.txt must fail judged with NotAllowed::Withheld");
            match err {
                NotAllowed::Withheld(withheld) => {
                    assert_eq!(withheld.0.code(), RUN_STATE_UNAVAILABLE.name);
                }
                other => panic!("expected NotAllowed::Withheld, got {other:?}"),
            }
            assert_eq!(
                observed.load(Ordering::SeqCst),
                expected_calls,
                "withheld robots.txt must never be cached"
            );
        }
    };
    check_withheld_uncached(1).await;
    check_withheld_uncached(2).await;
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 0);

    proxy_task.abort();
    store_owner.stop().await;
    drop((http_tier, browser_run, parts));
    live.finish().await;
}

/// Run-level `HttpTier::build` (without `of_session`) wires the Run's
/// `SessionProxies::of_run()` into `FetchBackendTransport`, so Run-level
/// `fetch_hop` and `websub_subscribe` withhold proxied hops unsent under both
/// Politeness store-open failure and permit-take failure (`IoFault::Full`)
/// while `proxy.bypass` still reaches the Fetch backend (#4904, B1 + S1).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives in-memory HttpTier with loopback proxy listener and CrashVfs"
)]
#[expect(
    clippy::disallowed_types,
    reason = "loopback TcpListener asserts zero connections reached the proxy (ADR 0060)"
)]
#[tokio::test]
async fn run_level_http_tier_with_fetch_backend_withholds_proxied_hops_unsent() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::Home;
    use goodfetch_engine::politeness::{
        PolitenessOptions, PolitenessTables, RunPoliteness, RunPolitenessParts, SharedPoliteness,
        SharedPolitenessParts,
    };
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::run::RUN_STATE_UNAVAILABLE;
    use goodfetch_protocol::settings::SettingsLayer;
    use goodfetch_test_support::{CrashVfs, IoFault};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use url::Url;

    use super::super::{HttpTier, WebSubSubscribeError};
    use crate::driver::Hop;

    let live = LiveRun::start().await;
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&proxy_hits);
    let proxy_task = tokio::spawn(async move {
        while proxy_listener.accept().await.is_ok() {
            hits_c.fetch_add(1, Ordering::SeqCst);
        }
    });

    let make_politeness =
        |path: std::path::PathBuf, owner: &Arc<TaskOwner>, vfs: Option<String>| {
            let tables = PolitenessTables {
                name: "goodfetch-page",
                statements: &["CREATE TABLE IF NOT EXISTS proxy_limits (
                    key TEXT NOT NULL PRIMARY KEY,
                    ready_at INTEGER,
                    backoff INTEGER,
                    ceiling INTEGER,
                    ceiling_changed_at INTEGER,
                    last_start INTEGER
                ) STRICT"],
                prepared: &[],
            };
            let home = Home::new(live.env.home().to_path_buf());
            let secrets = goodfetch_engine::secrets::Secrets::new(
                goodfetch_engine::secrets::Carried {
                    environment: std::collections::BTreeMap::new(),
                    keychain: goodfetch_engine::secrets::Keychain::absent(),
                    home: home.clone(),
                    entropy: Entropy::seeded(1),
                },
                Arc::new(goodfetch_engine::audit::AuditLog::of(
                    &home,
                    None,
                    Arc::clone(owner),
                )),
                Arc::clone(owner),
                live.parts.identity.clock(),
            );
            let shared = Arc::new(SharedPoliteness::new(SharedPolitenessParts {
                path,
                options: PolitenessOptions {
                    vfs,
                    ..PolitenessOptions::default()
                },
                tables: vec![tables],
                holder_gone: |_, _| false,
                engine: "test-run-level-backend".to_owned(),
                clock: live.parts.identity.clock(),
                secrets,
                owner: owner.part("Politeness store"),
            }));
            RunPoliteness::new(RunPolitenessParts {
                shared,
                run_id: live.parts.identity.id().to_string(),
                epoch: 1,
                folder: live.parts.identity.folder().to_owned(),
                admits: false,
                on_storage_failures: Box::new(|_, _| {}),
                on_store_degraded: None,
                owner: live.parts.identity.owner().state_owner(),
            })
        };

    let Value::Object(run_map) = json!({
        "proxy": {
            "server": format!("http://{proxy_addr}"),
            "bypass": "direct.test",
        },
        "fetch": { "backend": "nonexistent-backend" },
        "politeness": { "delegation": false, "proxy": { "concurrency": 1 } },
        "network": { "resolve": { "proxied.test": ["127.0.0.1"], "direct.test": ["127.0.0.1"] } },
        "egress": { "private_ranges": ["127.0.0.0/8"] },
    }) else {
        unreachable!()
    };
    let settings = resolve(
        &Layers {
            run: Values::read(SettingsLayer::Run, &run_map, Product::Foxhound).unwrap(),
            ..Layers::default()
        },
        Product::Foxhound,
        Product::Foxhound,
    )
    .unwrap();
    let clock = live.parts.identity.clock();
    let proxied_url = Url::parse("http://proxied.test/websub").unwrap();
    let bypass_url = Url::parse("http://direct.test/websub").unwrap();

    // 1. Store-open failure on Run-level HttpTier (no `of_session`) withholds
    //    `fetch_hop` and `websub_subscribe` unsent before invoking the backend,
    //    while `proxy.bypass` still reaches the Fetch backend.
    let store_owner_open = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let broken_dir = live.env.home().join("run-backend-broken-store");
    std::fs::create_dir_all(&broken_dir).unwrap();
    let mut open_parts = live.parts.clone();
    open_parts.politeness = make_politeness(broken_dir, &store_owner_open, None);
    let open_run = goodfetch_page::BrowserRun::of(&open_parts, &live.engine);
    let open_tier = HttpTier::build(None, None, &open_run, &live.context, &settings, None)
        .await
        .expect("Run-level HttpTier builds under OpenFailed");

    let hop_err = open_tier
        .fetch_hop(&Hop::get(proxied_url.clone()), &clock)
        .await
        .expect_err("Run-level fetch_hop must withhold proxied hop under OpenFailed");
    assert_eq!(hop_err.error().code(), RUN_STATE_UNAVAILABLE.name);
    assert!(!hop_err.error().retryable());

    let sub_err = open_tier
        .websub_subscribe(&proxied_url, b"hub.mode=subscribe".to_vec(), &clock)
        .await
        .expect_err("Run-level websub_subscribe must withhold proxied hop under OpenFailed");
    match sub_err {
        WebSubSubscribeError::Transport { code, .. } => {
            assert_eq!(code, RUN_STATE_UNAVAILABLE.name);
        }
        other @ WebSubSubscribeError::UnexpectedStatus { .. } => {
            panic!("expected WebSubSubscribeError::Transport, got {other:?}");
        }
    }

    let bypass_err = open_tier
        .fetch_hop(&Hop::get(bypass_url), &clock)
        .await
        .expect_err("proxy.bypass hop reaches nonexistent backend instead of withholding");
    assert_ne!(
        bypass_err.error().code(),
        RUN_STATE_UNAVAILABLE.name,
        "proxy.bypass must not be withheld by proxy Permit"
    );
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 0);

    // 2. Permit-take failure (`IoFault::Full`) on Run-level HttpTier (no `of_session`)
    //    also withholds `fetch_hop` and `websub_subscribe` unsent.
    let store_owner_take = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let vfs = CrashVfs::register(
        &live.env.unique_name("run-level-backend-take"),
        live.env.seed(),
    )
    .unwrap();
    let mut take_parts = live.parts.clone();
    take_parts.politeness = make_politeness(
        live.env.home().join("run-backend-take.sqlite"),
        &store_owner_take,
        Some(vfs.name().to_owned()),
    );
    let take_run = goodfetch_page::BrowserRun::of(&take_parts, &live.engine);
    let take_tier = HttpTier::build(None, None, &take_run, &live.context, &settings, None)
        .await
        .expect("Run-level HttpTier builds with CrashVfs");

    // Warm the store open (first hop grants Permit, then fails on missing backend).
    let warmup_err = take_tier
        .fetch_hop(&Hop::get(proxied_url.clone()), &clock)
        .await
        .expect_err("warmup hop reaches nonexistent backend after acquiring Permit");
    assert_ne!(warmup_err.error().code(), RUN_STATE_UNAVAILABLE.name);

    // Inject IoFault::Full -> Run-level `fetch_hop` and `websub_subscribe` withhold unsent.
    vfs.fail_at(vfs.operations(), IoFault::Full);
    let take_err = take_tier
        .fetch_hop(&Hop::get(proxied_url.clone()), &clock)
        .await
        .expect_err("Run-level fetch_hop must withhold on IoFault::Full");
    assert_eq!(take_err.error().code(), RUN_STATE_UNAVAILABLE.name);
    assert!(!take_err.error().retryable());

    let take_sub_err = take_tier
        .websub_subscribe(&proxied_url, b"hub.mode=subscribe".to_vec(), &clock)
        .await
        .expect_err("Run-level websub_subscribe must withhold on IoFault::Full");
    match take_sub_err {
        WebSubSubscribeError::Transport { code, .. } => {
            assert_eq!(code, RUN_STATE_UNAVAILABLE.name);
        }
        other @ WebSubSubscribeError::UnexpectedStatus { .. } => {
            panic!("expected WebSubSubscribeError::Transport, got {other:?}");
        }
    }
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 0);

    proxy_task.abort();
    store_owner_open.stop().await;
    store_owner_take.stop().await;
    drop((
        open_tier, open_run, open_parts, take_tier, take_run, take_parts,
    ));
    live.finish().await;
}

/// Regression test for F7: an untyped `%PDF-` response accepted with
/// `fetch.refresh = true` must record zero `Row::PageParses` and ignore any
/// embedded `<meta http-equiv="refresh">` bytes, while an untyped `text/plain`
/// refresh stub still follows refresh.
#[test]
fn untyped_pdf_with_fetch_refresh_records_zero_page_parses_and_ignores_meta_refresh() {
    use goodfetch_counted_work::Row;

    use super::super::decoding::{OpenedReading, ReadAhead};
    use crate::chain::{Following, ReadingRuntime, follow_reading};
    use crate::driver::{FetchFailure, Fetched, Hop};
    use crate::gate::ChainGate;
    use crate::headers::Headers;
    use crate::untouched::{UntouchedDemand, UntouchedReaders};

    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let live = LiveRun::start().await;
        let layers = goodfetch_engine::settings::Layers {
            run: goodfetch_engine::settings::Values::read(
                goodfetch_protocol::settings::SettingsLayer::Run,
                serde_json::json!({
                    "site_preferences": {
                        "respect_robots_txt": false,
                        "respect_use_signals": false,
                    }
                })
                .as_object()
                .unwrap(),
                goodfetch_protocol::catalog::Product::Foxhound,
            )
            .unwrap(),
            ..goodfetch_engine::settings::Layers::default()
        };
        let (of_run, second_copies) = test_run_hand_over_with(&live, &layers);
        let hand_over = test_hand_over(
            &of_run,
            &second_copies,
            "req-untyped-pdf-refresh",
            1,
            Arc::new(AlwaysLiveLease),
        );
        let gate = ChainGate {
            hand_over: Arc::clone(&hand_over),
        };
        let reading = Arc::new(OpenedReading::new(
            Arc::clone(&live.browser),
            None,
            None,
            Arc::new(UntouchedReaders::of(
                UntouchedDemand::default(),
                live.browser.identity.metrics().counted_work(),
            )),
            ReadAhead::default(),
        ));
        let following = Following {
            max: 5,
            refresh: true,
            refresh_max_delay: Some(std::time::Duration::from_secs(5)),
            handled: std::collections::BTreeSet::new(),
            retry_after_max: None,
            conditional_revisit: false,
        };

        // 1. Untyped `%PDF-` response containing an embedded `<meta http-equiv="refresh">`.
        let pdf_hop = Hop::get(url::Url::parse("https://docs.test/report").unwrap());
        let pdf_followed = follow_reading(
            pdf_hop,
            &following,
            &gate,
            ReadingRuntime {
                clock: &live.browser.identity.clock(),
                owner: live.browser.identity.owner(),
                reading: &reading,
            },
            |hop| async move {
                let body: &'static [u8] =
                    b"%PDF-1.7\n%<meta http-equiv=\"refresh\" content=\"0;url=/hijack\">\n%%EOF\n";
                Ok::<_, FetchFailure>(Fetched {
                    url: hop.url,
                    status: 200,
                    headers: Headers::from_pairs(Vec::new()),
                    body: bytes::Bytes::from_static(body),
                    unaccepted: None,
                    text: None,
                    pass: None,
                    certificate_exception: None,
                    origin: None,
                    observed_at: None,
                    forwarded: false,
                })
            },
        )
        .await
        .expect("untyped PDF hop must succeed");

        assert!(
            pdf_followed.redirects.is_empty(),
            "binary PDF must not follow embedded meta refresh"
        );
        let pdf_parts = pdf_followed
            .read
            .expect("OpenedReading produces Opened")
            .into_parts();
        assert_eq!(pdf_parts.not_document.as_deref(), Some("application/pdf"));
        assert_eq!(
            live.browser
                .identity
                .metrics()
                .counted_work()
                .read(Row::PageParses),
            0,
            "untyped PDF must trigger zero HTML Row::PageParses"
        );

        // 2. Untyped `text/plain` refresh stub still follows `<meta http-equiv="refresh">`.
        let stub_hop = Hop::get(url::Url::parse("https://docs.test/stub").unwrap());
        let stub_followed = follow_reading(
            stub_hop,
            &following,
            &gate,
            ReadingRuntime {
                clock: &live.browser.identity.clock(),
                owner: live.browser.identity.owner(),
                reading: &reading,
            },
            |hop| async move {
                let body: &'static [u8] = if hop.url.path() == "/stub" {
                    br#"<meta http-equiv="refresh" content="0;url=/landing">"#
                } else {
                    b"<!doctype html><html><body>Landed</body></html>"
                };
                Ok::<_, FetchFailure>(Fetched {
                    url: hop.url,
                    status: 200,
                    headers: Headers::from_pairs(Vec::new()),
                    body: bytes::Bytes::from_static(body),
                    unaccepted: None,
                    text: None,
                    pass: None,
                    certificate_exception: None,
                    origin: None,
                    observed_at: None,
                    forwarded: false,
                })
            },
        )
        .await
        .expect("untyped text/plain refresh stub must succeed");

        assert_eq!(stub_followed.redirects.len(), 1);
        assert_eq!(stub_followed.fetched.url.path(), "/landing");

        live.finish().await;
    });
}
