//! Served document opening, conditional 304/cache revisits, block classification, cookie jars, and secret-hop transport checks.

use std::sync::Arc;

use goodfetch_engine::clock::Clock;
use goodfetch_protocol::response_cache::CacheMode;

use super::fixtures::*;

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives the in-memory HTTP tier and Run"
)]
#[tokio::test]
async fn a_first_feed_read_rejects_an_unsolicited_304() {
    let fx = ServeFixture::start(false).await;
    let url = url::Url::parse("http://shop.test/revisit").unwrap();

    let answer = fx.read_feed(&url, None).await;
    fx.live.finish().await;

    let requests = fx.hits.lock();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].headers.get("if-none-match"), None);
    assert_eq!(requests[0].headers.get("if-modified-since"), None);
    assert_eq!(answer.unwrap_err().error().code(), "response_not_ok");
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives the in-memory HTTP tier and Run"
)]
#[tokio::test]
async fn only_a_conditional_feed_read_accepts_a_304_and_refreshes_validators() {
    use crate::{ConditionalRevisit, SourceFetched};

    let fx = ServeFixture::start(false).await;
    let url = url::Url::parse("http://shop.test/revisit").unwrap();
    let validators = ConditionalRevisit {
        etag: Some("\"old\"".to_owned()),
        last_modified: Some("Tue, 20 Jan 2026 12:00:00 GMT".to_owned()),
    };

    let answer = fx.read_feed(&url, Some(validators.clone())).await;
    fx.live.finish().await;

    let requests = fx.hits.lock();
    assert_eq!(requests.len(), 1);
    let headers = &requests[0].headers;
    assert_eq!(headers.get("if-none-match"), validators.etag.as_deref());
    assert_eq!(
        headers.get("if-modified-since"),
        validators.last_modified.as_deref()
    );
    let SourceFetched::NotModified { headers } = answer.unwrap() else {
        panic!("a 304 carries no new feed body");
    };
    let (etag, _) = headers.revisit.validators(None);
    assert_eq!(etag.as_deref(), Some("\"updated\""));
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives the in-memory HTTP tier and Run"
)]
#[tokio::test]
async fn a_stale_cache_entry_cannot_consume_a_feed_revisits_304() {
    use crate::{ConditionalRevisit, SourceFetched};

    let fx = ServeFixture::with_cache(false, CacheMode::Revalidate).await;
    let url = url::Url::parse("http://shop.test/revisit").unwrap();
    fx.cache_previous_read(&url, "max-age=0").await;
    let validators = ConditionalRevisit {
        etag: Some("\"updated\"".to_owned()),
        last_modified: None,
    };

    let answer = fx.read_feed(&url, Some(validators)).await;
    fx.live.finish().await;

    let SourceFetched::NotModified { headers } = answer.unwrap() else {
        panic!("a 304 must skip parsing the stored feed");
    };
    assert_eq!(headers.link, ["<https://hub.test/>; rel=\"hub\""]);
    let requests = fx.hits.lock();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].headers.get("if-none-match"),
        Some("\"updated\"")
    );
    assert!(!requests[0].headers.contains("if-modified-since"));
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives the in-memory HTTP tier and Run"
)]
#[tokio::test]
async fn a_fresh_cache_entry_cannot_hide_a_page_revisits_304() {
    use goodfetch_counted_work::Row;

    use crate::{ConditionalRevisit, Stop, Unfollowed};

    let fx = ServeFixture::with_cache(false, CacheMode::Revalidate).await;
    let url = url::Url::parse("http://shop.test/revisit").unwrap();
    fx.cache_previous_read(&url, "max-age=3600").await;
    let modified = "Sun, 18 Jan 2026 10:00:00 GMT";
    let revisit = hand_over_with(
        &fx.hand_over("next", true, crate::content_types::ContentTypes::default()),
        |inputs| {
            inputs.conditional_revisit = Some(ConditionalRevisit {
                etag: None,
                last_modified: Some(modified.to_owned()),
            });
        },
    );

    let answer = fx.try_serve_page("next", url.as_str(), revisit).await;
    let parses = fx
        .live
        .parts
        .identity
        .metrics()
        .counted_work()
        .read(Row::PageParses);
    fx.live.finish().await;

    assert!(matches!(
        answer,
        Err(Unfollowed {
            stop: Stop::NotModified { .. },
            ..
        })
    ));
    assert_eq!(parses, 0);
    let requests = fx.hits.lock();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].headers.get("if-modified-since"), Some(modified));
    assert!(!requests[0].headers.contains("if-none-match"));
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives the in-memory HTTP tier and Run"
)]
#[tokio::test]
async fn explicit_cache_replay_serves_a_feed_revisit_without_a_request() {
    use crate::{ConditionalRevisit, SourceFetched};

    let fx = ServeFixture::with_cache(false, CacheMode::Replay).await;
    let url = url::Url::parse("http://shop.test/ok").unwrap();
    let first = fx.read_feed(&url, None).await;
    let validators = ConditionalRevisit {
        etag: Some("\"previous\"".to_owned()),
        last_modified: None,
    };

    let replayed = fx.read_feed(&url, Some(validators)).await;
    fx.live.finish().await;

    let SourceFetched::Modified { body, .. } = first.unwrap() else {
        panic!("the initial read must supply the feed");
    };
    let SourceFetched::Modified { body: copy, .. } = replayed.unwrap() else {
        panic!("replay must return the original response");
    };
    assert_eq!(copy, body);
    assert_eq!(fx.hits.lock().len(), 1);
}

/// Behavioral coverage for spec #4974 / #4978: read-ahead unblocked pages,
/// read-ahead blocked pages, fallback-classified blocked pages, and
/// `fetch.block_classification: false` preserve `PageResponse`, `Block`,
/// `CallError` details, and Response cache inclusion/exclusion.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives in-memory FetchTiers serve/block behavioral tests"
)]
#[tokio::test]
async fn fetch_tiers_block_preserves_read_ahead_fallback_verdicts_and_cache_exclusion() {
    use goodfetch_protocol::block::BlockCause;
    use goodfetch_protocol::page::{BLOCKED, BlockedDetails};

    use crate::content_types::ContentTypes;

    let fx = ServeFixture::start(true).await;

    // 1. Read-ahead unblocked page: zero extra classify in block(), metadata & links intact,
    //    and cacheable response commits to Response cache.
    let (page_ok, _g_ok) = fx
        .serve_page(
            "req-ok",
            "http://shop.test/ok",
            true,
            ContentTypes::default(),
        )
        .await;
    assert_eq!(fx.classify_calls.lock().len(), 1);
    assert!(fx.tiers.block(&page_ok).await.is_none());
    assert_eq!(fx.classify_calls.lock().len(), 1);
    let resp_ok = fx.tiers.facts(&page_ok).unwrap().response.unwrap();
    assert_eq!(resp_ok.url, "http://shop.test/ok");
    assert_eq!(resp_ok.status, 200);
    assert_eq!(resp_ok.status_text, "OK");
    assert_eq!(resp_ok.request_id, format!("{}-response", page_ok.0));
    assert_eq!(resp_ok.encoding.as_deref(), Some("UTF-8"));
    assert_eq!(
        resp_ok.headers.get("x-multi").map(String::as_str),
        Some("a=1, b=2")
    );
    assert_eq!(
        fx.tiers.served.page_links(&page_ok).get("link"),
        Some("</next>; rel=\"next\"")
    );
    assert_eq!(resp_ok.redirect_chain.len(), 0);
    fx.tiers.commit_cached(&page_ok).await;
    let hits_before = fx.hits.lock().len();
    let _cached = fx
        .serve_page(
            "req-ok-2",
            "http://shop.test/ok",
            true,
            ContentTypes::default(),
        )
        .await;
    assert_eq!(
        fx.hits.lock().len(),
        hits_before,
        "unblocked page commits to cache"
    );

    // 2. Read-ahead blocked page: zero extra classify, Retry-After in CallError, excluded from cache.
    fx.classify_calls.lock().clear();
    let (page_blk, _g_blk) = fx
        .serve_page(
            "req-blk",
            "http://shop.test/blocked",
            true,
            ContentTypes::default(),
        )
        .await;
    assert_eq!(fx.classify_calls.lock().len(), 1);
    let (blk, blk_err) = fx.tiers.block(&page_blk).await.expect("read-ahead block");
    assert_eq!(fx.classify_calls.lock().len(), 1);
    assert_eq!(
        (&blk.cause, blk.rule, blk_err.code()),
        (&BlockCause::Challenge, "test-challenge", BLOCKED.name)
    );
    let details: BlockedDetails = serde_json::from_value(serde_json::Value::Object(
        blk_err.details().expect("blocked details").clone(),
    ))
    .unwrap();
    assert_eq!(details.cause, BlockCause::Challenge);
    assert_eq!(details.url, "http://shop.test/blocked");
    assert_eq!(details.status, Some(403));
    assert!(details.retry_after.is_some());
    assert_eq!(
        fx.tiers
            .facts(&page_blk)
            .unwrap()
            .response
            .unwrap()
            .headers
            .get("x-tag")
            .map(String::as_str),
        Some("one, two")
    );
    fx.tiers.commit_cached(&page_blk).await;
    let hits_before = fx.hits.lock().len();
    let _retry = fx
        .serve_page(
            "req-blk-2",
            "http://shop.test/blocked",
            true,
            ContentTypes::default(),
        )
        .await;
    assert_eq!(
        fx.hits.lock().len(),
        hits_before + 1,
        "blocked page excluded from cache"
    );
    fx.live.finish().await;
}

/// Behavioral coverage for spec #4974 / #4978: streaming (`Classified::NotRead`)
/// pages classify on the fallback path in `FetchTiers::block` (excluding
/// blocked responses from the Response cache) and skip classification when
/// `fetch.block_classification` is disabled.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives in-memory FetchTiers fallback block behavioral test"
)]
#[tokio::test]
async fn fetch_tiers_block_fallback_classifies_streaming_pages_and_respects_setting() {
    use goodfetch_counted_work::Row;
    use goodfetch_protocol::block::BlockCause;
    use goodfetch_protocol::page::{BLOCKED, BlockedDetails};

    use crate::content_types::ContentTypes;

    let fx = ServeFixture::start(true).await;
    let (page_fb, _g_fb) = fx
        .serve_page(
            "req-fb",
            "http://shop.test/fallback-blocked",
            false,
            ContentTypes::default(),
        )
        .await;
    assert_eq!(fx.classify_calls.lock().len(), 0);
    let (fb_blk, fb_err) = fx.tiers.block(&page_fb).await.expect("fallback block");
    assert_eq!(fx.classify_calls.lock().len(), 1);
    assert_eq!(
        (&fb_blk.cause, fb_blk.rule, fb_err.code()),
        (&BlockCause::Challenge, "test-challenge", BLOCKED.name)
    );
    let details: BlockedDetails = serde_json::from_value(serde_json::Value::Object(
        fb_err.details().expect("fallback blocked details").clone(),
    ))
    .unwrap();
    assert_eq!(details.cause, BlockCause::Challenge);
    assert_eq!(details.url, "http://shop.test/fallback-blocked");
    assert_eq!(details.status, Some(403));
    assert!(details.retry_after.is_some());
    fx.tiers.commit_cached(&page_fb).await;
    let hits_before = fx.hits.lock().len();
    let _retry_fb = fx
        .serve_page(
            "req-fb-2",
            "http://shop.test/fallback-blocked",
            false,
            ContentTypes::default(),
        )
        .await;
    assert_eq!(
        fx.hits.lock().len(),
        hits_before + 1,
        "fallback blocked page excluded from cache"
    );
    fx.live.finish().await;

    let fx_off = ServeFixture::start(false).await;
    let (page_off, _g_off) = fx_off
        .serve_page(
            "req-off",
            "http://shop.test/fallback-blocked",
            false,
            ContentTypes::default(),
        )
        .await;
    assert!(fx_off.tiers.block(&page_off).await.is_none());
    assert_eq!(fx_off.classify_calls.lock().len(), 0);
    assert_eq!(
        fx_off
            .live
            .browser
            .identity
            .metrics()
            .counted_work()
            .read(Row::PageBlockClassifications),
        0
    );
    fx_off.live.finish().await;
}

/// Behavioral coverage for spec #4974 / #4978: non-document responses,
/// redirect chains with repeated headers, and `serve_saved` with read-ahead
/// preserve `PageResponse` metadata (`url`, `request_id`, `encoding`,
/// `redirect_chain`, and joined repeated headers).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives in-memory FetchTiers open_served behavioral tests"
)]
#[tokio::test]
async fn fetch_tiers_open_served_preserves_non_document_redirects_and_saved_responses() {
    use bytes::Bytes;
    use serde_json::json;
    use url::Url;

    use crate::content_types::ContentTypes;

    let fx = ServeFixture::start(true).await;

    // 1. Non-document response: block() returns None without classifying; metadata intact.
    let (page_json, _g_json) = fx
        .serve_page(
            "req-json",
            "http://shop.test/data.json",
            true,
            ContentTypes::of(&json!(["application/json"])).unwrap(),
        )
        .await;
    assert!(fx.tiers.block(&page_json).await.is_none());
    assert_eq!(fx.classify_calls.lock().len(), 0);
    let facts_json = fx.tiers.facts(&page_json).unwrap();
    assert_eq!(facts_json.not_document.as_deref(), Some("application/json"));
    let resp_json = facts_json.response.unwrap();
    assert_eq!(resp_json.encoding, None);
    assert_eq!(
        resp_json.headers.get("x-item").map(String::as_str),
        Some("first, second")
    );

    // 2. Redirect chain + repeated headers + read-ahead.
    let (page_redir, _g_redir) = fx
        .serve_page(
            "req-redir",
            "http://shop.test/old",
            true,
            ContentTypes::default(),
        )
        .await;
    assert_eq!(fx.classify_calls.lock().len(), 1);
    assert!(fx.tiers.block(&page_redir).await.is_none());
    assert_eq!(fx.classify_calls.lock().len(), 1);
    let resp_redir = fx.tiers.facts(&page_redir).unwrap().response.unwrap();
    assert_eq!(resp_redir.url, "http://shop.test/final");
    assert_eq!(resp_redir.request_id, format!("{}-response", page_redir.0));
    assert_eq!(resp_redir.encoding.as_deref(), Some("UTF-8"));
    assert_eq!(
        resp_redir.headers.get("x-hop").map(String::as_str),
        Some("h1, h2")
    );
    assert_eq!(
        resp_redir.headers.get("set-cookie").map(String::as_str),
        Some("s=1, s=2")
    );
    assert_eq!(resp_redir.redirect_chain.len(), 1);
    assert_eq!(resp_redir.redirect_chain[0].url, "http://shop.test/old");
    assert_eq!(resp_redir.redirect_chain[0].status, 302);
    assert!(!resp_redir.redirect_chain[0].refresh);

    // 3. serve_saved with read-ahead (opened == None entering open_served, on_pool == true).
    fx.classify_calls.lock().clear();
    let ho_saved = fx.hand_over("req-saved", true, ContentTypes::default());
    let _g_saved = fx.tiers.attempt_pages(Arc::clone(&ho_saved));
    let page_saved = fx
        .tiers
        .serve_saved(
            &fx.http,
            &fx.live.browser,
            &fx.choice,
            &ho_saved,
            super::super::SavedResponse {
                url: Url::parse("http://shop.test/saved").unwrap(),
                status: 200,
                headers: vec![
                    (
                        "Content-Type".to_owned(),
                        "text/html; charset=utf-8".to_owned(),
                    ),
                    ("X-Dup".to_owned(), "v1".to_owned()),
                    ("X-Dup".to_owned(), "v2".to_owned()),
                ],
                body: Bytes::from_static(b"<html><body><main>Saved body</main></body></html>"),
                origin: None,
            },
        )
        .await
        .expect("serve_saved");
    assert_eq!(fx.classify_calls.lock().len(), 1);
    assert!(fx.tiers.block(&page_saved).await.is_none());
    assert_eq!(fx.classify_calls.lock().len(), 1);
    let resp_saved = fx.tiers.facts(&page_saved).unwrap().response.unwrap();
    assert_eq!(resp_saved.url, "http://shop.test/saved");
    assert_eq!(resp_saved.request_id, format!("{}-response", page_saved.0));
    assert_eq!(resp_saved.encoding.as_deref(), Some("UTF-8"));
    assert_eq!(
        resp_saved.headers.get("x-dup").map(String::as_str),
        Some("v1, v2")
    );
    assert_eq!(
        fx.tiers.served.open_for_fields(&page_saved).unwrap().2,
        None,
        "undated inline SavedResponse must leave observed_at None"
    );

    // 4. Inline SavedResponse with HTTP Date header keeps observed_at on HTTP tier (browser parity).
    let expected_date = goodfetch_engine::response_recording::http_date_from_headers(&[(
        "Date".to_owned(),
        "Sat, 10 Jan 2026 08:30:00 GMT".to_owned(),
    )])
    .expect("valid HTTP Date");
    let ho_dated = fx.hand_over("req-saved-dated", true, ContentTypes::default());
    let _g_dated = fx.tiers.attempt_pages(Arc::clone(&ho_dated));
    let page_dated = fx
        .tiers
        .serve_saved(
            &fx.http,
            &fx.live.browser,
            &fx.choice,
            &ho_dated,
            super::super::SavedResponse {
                url: Url::parse("http://shop.test/saved-dated").unwrap(),
                status: 200,
                headers: vec![
                    (
                        "Content-Type".to_owned(),
                        "text/html; charset=utf-8".to_owned(),
                    ),
                    (
                        "Date".to_owned(),
                        "Sat, 10 Jan 2026 08:30:00 GMT".to_owned(),
                    ),
                ],
                body: Bytes::from_static(b"<html><body><main>Dated body</main></body></html>"),
                origin: None,
            },
        )
        .await
        .expect("serve_saved dated");
    assert_eq!(
        fx.tiers.served.open_for_fields(&page_dated).unwrap().2,
        Some(expected_date),
        "inline SavedResponse with HTTP Date header must set observed_at on HTTP tier"
    );

    fx.live.finish().await;
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CookieEchoRecord {
    path: String,
    cookie: Option<String>,
    accept_language: Option<String>,
}

struct CookieEchoTransport {
    seen: Arc<crate::sync::Mutex<Vec<CookieEchoRecord>>>,
}

impl crate::driver::Transport for CookieEchoTransport {
    fn tier(&self) -> goodfetch_protocol::foxhound::fetch::FetchTier {
        goodfetch_protocol::foxhound::fetch::FetchTier::Http
    }

    fn send<'a>(
        &'a self,
        hop: &'a crate::driver::Hop,
        _reuse: crate::driver::Reuse,
    ) -> crate::driver::Sending<'a, crate::driver::Sent> {
        let path = hop.url.path().to_owned();
        let cookie = hop.headers.get("cookie").map(str::to_owned);
        let accept_language = hop.headers.get("accept-language").map(str::to_owned);
        self.seen.lock().push(CookieEchoRecord {
            path: path.clone(),
            cookie,
            accept_language,
        });
        let mut headers = crate::headers::Headers::new();
        headers.push("content-type", "text/plain");
        if path == "/login" {
            headers.push("set-cookie", "sid=alpha; Path=/");
        }
        Box::pin(async move {
            Ok(crate::driver::Sent {
                status: 200,
                headers,
                body: Box::new(TestBody(Some(bytes::Bytes::from_static(b"ok")))),
                reused: false,
                decoded: false,
                certificate_exception: None,
                custom_tls: false,
                origin: None,
                forwarded: false,
            })
        })
    }

    fn presents(&self, _url: &url::Url) -> crate::headers::Headers {
        let mut headers = crate::headers::Headers::new();
        headers.push("accept-language", "en-US");
        headers
    }
}

/// [`HttpTier::keeping_cookies_of`] caches each Session's [`WithJar`] wrapper
/// (and [`HttpTier::deferred_transport`] reuses it when Response caching is
/// off), isolates cookies across distinct Sessions (ADR 0021), rebuilds the
/// wrapper while preserving the Session's jar when the underlying transport
/// changes, and drops both jar and cached wrapper on
/// [`HttpTier::forget_session`] (issue #5016).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async fetch_hop and forget_session over an in-memory transport"
)]
#[tokio::test]
async fn keeping_cookies_of_reuses_cached_with_jar_isolates_sessions_and_rebuilds_on_transport_change()
 {
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_protocol::catalog::Product;
    use url::Url;

    use crate::driver::Hop;
    use crate::sync::Mutex;

    let seen = Arc::new(Mutex::new(Vec::new()));
    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    let (mut run_tier, _bounds) = loopback_browser_run_tier(&resolved);
    run_tier.with_test_transport(Arc::new(CookieEchoTransport {
        seen: Arc::clone(&seen),
    }));

    let s1 = session("s-cache-1");
    let s2 = session("s-cache-2");
    let clock = Clock::system();
    let login = Hop::get(Url::parse("http://127.0.0.1/login").unwrap());
    let next = Hop::get(Url::parse("http://127.0.0.1/next").unwrap());

    // Repeated calls for the same Session reuse the cached WithJar across both
    // `keeping_cookies_of` and `deferred_transport`, and every clone/derived
    // tier shares the same `Arc<HttpTierConfig>`.
    let cloned = run_tier.clone();
    assert!(std::ptr::eq(run_tier.following(), cloned.following()));
    let s1_first = run_tier.keeping_cookies_of(&s1);
    let s1_second = run_tier.keeping_cookies_of(&s1);
    let s1_nested = s1_first.keeping_cookies_of(&s1);
    assert!(std::ptr::eq(run_tier.following(), s1_first.following()));
    assert!(std::ptr::eq(run_tier.following(), s1_nested.following()));
    let s1_first_transport = s1_first.deferred_transport(s1_first.following()).0;
    assert!(Arc::ptr_eq(
        &s1_first_transport,
        &s1_second.deferred_transport(s1_second.following()).0
    ));
    assert!(Arc::ptr_eq(
        &s1_first_transport,
        &s1_nested.deferred_transport(s1_nested.following()).0
    ));

    // A distinct Session gets its own WithJar and never sees s1's cookies.
    let s2_tier = run_tier.keeping_cookies_of(&s2);
    assert!(!Arc::ptr_eq(
        &s1_first_transport,
        &s2_tier.deferred_transport(s2_tier.following()).0
    ));

    s1_first.fetch_hop(&login, &clock).await.unwrap();
    s1_second.fetch_hop(&next, &clock).await.unwrap();
    s2_tier.fetch_hop(&next, &clock).await.unwrap();

    // Changing the underlying transport (locale override) rebuilds WithJar over
    // the new transport while preserving the Session's existing cookies and
    // sharing the run-level config Arc.
    let s1_locale = run_tier
        .of_session(&s1, None, None, Some("fr-FR"))
        .unwrap()
        .keeping_cookies_of(&s1);
    assert!(std::ptr::eq(run_tier.following(), s1_locale.following()));
    assert!(!Arc::ptr_eq(
        &s1_first_transport,
        &s1_locale.deferred_transport(s1_locale.following()).0
    ));
    s1_locale.fetch_hop(&next, &clock).await.unwrap();

    // Retiring the Session drops both its cached WithJar and its cookie jar.
    run_tier.forget_session(&s1).await;
    let s1_after = run_tier.keeping_cookies_of(&s1);
    assert!(!Arc::ptr_eq(
        &s1_first_transport,
        &s1_after.deferred_transport(s1_after.following()).0
    ));
    s1_after.fetch_hop(&next, &clock).await.unwrap();

    let rec = |path: &str, cookie: Option<&str>, lang: &str| CookieEchoRecord {
        path: path.to_owned(),
        cookie: cookie.map(str::to_owned),
        accept_language: Some(lang.to_owned()),
    };
    assert_eq!(
        *seen.lock(),
        vec![
            rec("/login", None, "en-US"),
            rec("/next", Some("sid=alpha"), "en-US"),
            rec("/next", None, "en-US"),
            rec("/next", Some("sid=alpha"), "fr-FR"),
            rec("/next", None, "en-US"),
        ]
    );
}

/// With Response caching active, [`HttpTier::keeping_cookies_of`] reuses the
/// cached per-Session [`WithJar`] and Session cache partition across repeated
/// calls (including re-wrapping a Session-scoped tier), isolates distinct
/// Sessions, and drops the cached entry on [`HttpTier::forget_session`]
/// (ADR 0046; issue #5016).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test runs LiveRun and async forget_session for cached WithJar reuse"
)]
#[tokio::test]
async fn keeping_cookies_of_with_response_cache_reuses_cached_with_jar_per_session() {
    let fx = ServeFixture::start(false).await;
    let s1 = session("s-cached-1");
    let s2 = session("s-cached-2");

    let s1_a = fx.http.keeping_cookies_of(&s1);
    let s1_b = fx.http.keeping_cookies_of(&s1);
    let s1_re = s1_a.keeping_cookies_of(&s1);
    let s2_a = fx.http.keeping_cookies_of(&s2);
    assert!(std::ptr::eq(fx.http.following(), s1_a.following()));
    assert!(std::ptr::eq(fx.http.following(), s2_a.following()));

    let t1_a = s1_a.engine_transport();
    assert!(Arc::ptr_eq(&t1_a, &s1_b.engine_transport()));
    assert!(Arc::ptr_eq(&t1_a, &s1_re.engine_transport()));
    assert!(!Arc::ptr_eq(&t1_a, &s2_a.engine_transport()));

    fx.http.forget_session(&s1).await;
    let s1_after = fx.http.keeping_cookies_of(&s1);
    assert!(!Arc::ptr_eq(&t1_a, &s1_after.engine_transport()));

    fx.live.finish().await;
}

/// [`super::super::http_tier::PageRequestTransport::Secret`] routes `page.request`
/// through the engine's uncached transport so plaintext Secrets never read
/// from or store into the Response cache (ADRs 0033 and 0092; ticket #689).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async send_page_request over ServeFixture's cached HttpTier"
)]
#[tokio::test]
async fn secret_page_request_transport_bypasses_response_cache() {
    use super::super::http_tier::PageRequestTransport;
    use crate::driver::Hop;

    let fx = ServeFixture::start(false).await;
    let clock = fx.live.browser.identity.clock();
    let url = url::Url::parse("http://shop.test/ok").unwrap();

    // Two Secret requests to the same cacheable URL both hit the upstream
    // transport directly (never reading or populating the Response cache).
    let first = fx
        .http
        .send_page_request(&Hop::get(url.clone()), &clock, PageRequestTransport::Secret)
        .await
        .expect("first secret page.request succeeds");
    let second = fx
        .http
        .send_page_request(&Hop::get(url.clone()), &clock, PageRequestTransport::Secret)
        .await
        .expect("second secret page.request succeeds");
    assert_eq!(first.status, 200);
    assert_eq!(second.status, 200);
    assert_eq!(
        fx.hits.lock().len(),
        2,
        "Secret transport must bypass the Response cache on every hop"
    );

    // By contrast, Standard transport populates and replays the Response cache.
    let _ = fx
        .http
        .send_page_request(
            &Hop::get(url.clone()),
            &clock,
            PageRequestTransport::Standard,
        )
        .await
        .expect("first standard page.request populates cache");
    let _ = fx
        .http
        .send_page_request(&Hop::get(url), &clock, PageRequestTransport::Standard)
        .await
        .expect("second standard page.request replays cache");
    assert_eq!(
        fx.hits.lock().len(),
        3,
        "Standard transport hits upstream once and serves the repeat from cache"
    );

    fx.live.finish().await;
}

/// [`HttpTier::secret_hop_access`] flags `https:` and `wss:` hosts covered by
/// `tls.accept_invalid_certs` (`null` or `"any"`) on the very first hop, while
/// leaving plain `http:` and non-exception hosts clear (ADR 0042).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async HttpTier::build with LiveRun"
)]
#[tokio::test]
async fn http_tier_secret_hop_access_flags_https_and_wss_certificate_exceptions_only() {
    use serde_json::json;
    use url::Url;

    let live = LiveRun::start_with(Some(json!({
        "tls": { "accept_invalid_certs": { "certificates.test": null } }
    })))
    .await;
    let resolved = live.browser.identity.settings().unwrap().resolved();
    let tier = super::super::http_tier::HttpTier::build(
        None,
        None,
        &live.browser,
        &live.context,
        resolved,
        None,
    )
    .await
    .expect("HttpTier::build succeeds");

    let https_expired = Url::parse("https://expired.certificates.test/api").unwrap();
    let wss_expired = Url::parse("wss://expired.certificates.test/ws").unwrap();
    let plain_http_expired = Url::parse("http://expired.certificates.test/api").unwrap();
    let https_other = Url::parse("https://canaries.test/api").unwrap();

    assert!(tier.secret_hop_access(&https_expired).tls_exception);
    assert!(tier.secret_hop_access(&wss_expired).tls_exception);
    assert!(!tier.secret_hop_access(&plain_http_expired).tls_exception);
    assert!(!tier.secret_hop_access(&https_other).tls_exception);
    assert!(!tier.secret_hop_access(&https_expired).other_code_may_read);

    drop(tier);
    live.finish().await;
}

enum PooledSourceCase {
    InheritRun,
    Fresh,
    Own(goodfetch_protocol::settings::session_source::SessionSource),
}

/// [`HttpTier::in_browser`] sets `other_code_may_read` whenever the Session's
/// effective `SessionSource` (`pooled.source` falling back to Run
/// `session.source`) is a Borrowed browser other code may read
/// (`RunningBrowser` or non-exclusive `CdpUrl`), and clears it for exclusive
/// `CdpUrl`, `SavedIdentity`, or fresh Sessions (ADR 0092).
#[rstest::rstest]
#[case::pooled_running_browser(
    None,
    PooledSourceCase::Own(goodfetch_protocol::settings::session_source::SessionSource::RunningBrowser {
        browser: goodfetch_protocol::settings::session_source::BrowserName::Chrome,
        domains: vec!["canaries.test".to_owned()],
        path: None,
    }),
    true,
)]
#[case::pooled_shared_cdp_url_default(
    None,
    PooledSourceCase::Own(goodfetch_protocol::settings::session_source::SessionSource::CdpUrl {
        url: "ws://127.0.0.1:9222/devtools/browser/abc".to_owned(),
        headers: None,
        domains: Some(vec!["canaries.test".to_owned()]),
        exclusive: None,
    }),
    true,
)]
#[case::pooled_shared_cdp_url_false(
    None,
    PooledSourceCase::Own(goodfetch_protocol::settings::session_source::SessionSource::CdpUrl {
        url: "ws://127.0.0.1:9222/devtools/browser/abc".to_owned(),
        headers: None,
        domains: Some(vec!["canaries.test".to_owned()]),
        exclusive: Some(false),
    }),
    true,
)]
#[case::pooled_exclusive_cdp_url(
    None,
    PooledSourceCase::Own(goodfetch_protocol::settings::session_source::SessionSource::CdpUrl {
        url: "ws://127.0.0.1:9222/devtools/browser/abc".to_owned(),
        headers: None,
        domains: Some(vec!["canaries.test".to_owned()]),
        exclusive: Some(true),
    }),
    false,
)]
#[case::pooled_saved_identity(
    None,
    PooledSourceCase::Own(goodfetch_protocol::settings::session_source::SessionSource::SavedIdentity {
        name: "account".to_owned(),
    }),
    false,
)]
#[case::run_running_browser_inherited(
    Some(serde_json::json!({
        "session": {
            "source": {
                "kind": "running_browser",
                "browser": "chrome",
                "domains": ["canaries.test"],
            }
        }
    })),
    PooledSourceCase::InheritRun,
    true,
)]
#[case::pooled_fresh_overrides_run_running_browser(
    Some(serde_json::json!({
        "session": {
            "source": {
                "kind": "running_browser",
                "browser": "chrome",
                "domains": ["canaries.test"],
            }
        }
    })),
    PooledSourceCase::Fresh,
    false,
)]
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async HttpTier::build with LiveRun"
)]
#[tokio::test]
async fn http_tier_in_browser_flags_borrowed_browser_other_code_may_read(
    #[case] run_settings: Option<serde_json::Value>,
    #[case] pooled_source: PooledSourceCase,
    #[case] expected: bool,
) {
    use goodfetch_page::page_value::{HeldPlace, PooledSession, ReleaseOptions};
    use url::Url;

    let live = LiveRun::start_with(run_settings).await;
    let resolved = live.browser.identity.settings().unwrap().resolved();
    let (of_run, second_copies) = test_run_hand_over(&live);
    let hand_over = test_hand_over(
        &of_run,
        &second_copies,
        "req-1",
        1,
        Arc::new(AlwaysLiveLease),
    );
    let pages: Arc<dyn goodfetch_page::page_value::BrowserPages> =
        Arc::new(StubBrowserPages::counting_document_requests(
            Arc::new(crate::sync::AtomicU64::new(0)),
            None,
        ));
    let base = super::super::http_tier::HttpTier::build(
        None,
        None,
        &live.browser,
        &live.context,
        resolved,
        None,
    )
    .await
    .expect("HttpTier::build succeeds");
    let pooled = PooledSession {
        id: session("s-browser-fetch"),
        source: match pooled_source {
            PooledSourceCase::InheritRun => None,
            PooledSourceCase::Fresh => Some(None),
            PooledSourceCase::Own(source) => Some(Some(source)),
        },
        source_origin: None,
        address_ordinal: None,
        proxy_kind: None,
        place: HeldPlace::default(),
        local_cdp: None,
    };
    let in_browser = base.in_browser(
        pages,
        &live.browser.identity,
        &pooled,
        &hand_over,
        &live.context,
        ReleaseOptions::default(),
    );
    let url = Url::parse("https://canaries.test/api").unwrap();
    assert_eq!(
        in_browser.secret_hop_access(&url).other_code_may_read,
        expected
    );
    drop((in_browser, base, hand_over, of_run, second_copies));
    live.finish().await;
}

/// Both [`HttpTier::secret_page_request_transport`] and
/// [`HttpTier::secret_hop_transport`] preserve a Session's [`WithLocale`]
/// `Accept-Language` override when `fetch.backend` is configured (ADR 0021).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async HttpTier::build with LiveRun"
)]
#[tokio::test]
async fn secret_transports_preserve_session_locale_when_fetch_backend_is_configured() {
    use goodfetch_engine::browser_cache::BuildPlatform;
    use goodfetch_page::document_request::DocumentRequest;
    use goodfetch_page::page_value::BrowserPages;
    use serde_json::json;
    use url::Url;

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

    let sid = session("s-fr-backend");
    let session_tier = tier
        .of_session(&sid, None, None, Some("fr-FR"))
        .expect("of_session succeeds")
        .keeping_cookies_of(&sid);

    let url = Url::parse("https://canaries.test/api").unwrap();
    let page_req_transport = session_tier.secret_page_request_transport();
    assert_eq!(
        page_req_transport.presents(&url).get("accept-language"),
        Some("fr-FR"),
        "secret_page_request_transport must preserve Session WithLocale when fetch.backend is set"
    );
    let serve_transport = session_tier.engine_transport();
    let hop_transport = session_tier.secret_hop_transport(&serve_transport);
    assert_eq!(
        hop_transport.presents(&url).get("accept-language"),
        Some("fr-FR"),
        "secret_hop_transport must preserve Session WithLocale when fetch.backend is set"
    );
    assert_eq!(
        serve_transport.presents(&url).get("accept-language"),
        Some("fr-FR"),
        "engine_transport must preserve Session WithLocale when fetch.backend is set"
    );

    drop((
        hop_transport,
        serve_transport,
        page_req_transport,
        session_tier,
        tier,
    ));
    live.finish().await;
}
