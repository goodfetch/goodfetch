//! Scripted `light_browser` opening, `before_navigation` hook guards, early cleanup on error/cancellation, and light/browser table coexistence tests.

use std::sync::Arc;

use super::fixtures::*;

/// Proof for #5167: when `FetchTiers::serves_in_memory` and a scripted
/// `BrowserPages` adapter is registered via `FetchTiers::open_scripted_browser`,
/// `FetchTiers::open_light` opens directly on that `BrowserPages` without
/// launching `lightpanda serve`, forwards `BeforeNavigate` with the opened
/// `PageId`, registers `LightPage` for `browser_signature` / `light_escalated`
/// / `light_exception`, and cleans up on `close_light`, `release_light`, and
/// `AttemptPages` drop.
#[test]
fn open_light_over_scripted_browser_pages_forwards_before_navigate_serves_signature_and_cleans_up()
{
    use std::sync::atomic::Ordering;

    use goodfetch_page::page_value::PooledSession;
    use goodfetch_protocol::browser_cache::PinnedBy;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::foxhound::frontier::{CrawlRequest, HttpMethod};
    use goodfetch_protocol::page::{Locator, PageId};

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let resolved = live
            .browser
            .identity
            .settings()
            .expect("live run has settings")
            .resolved();
        let (http, _) = loopback_browser_run_tier(resolved);
        let transport: Arc<dyn crate::driver::Transport> = Arc::new(UnusedTransport);
        let tiers = super::super::FetchTiers::serving(transport);
        assert!(tiers.serves_in_memory());
        assert!(!tiers.light_uses_browser());

        let html = "<!doctype html><html><body><main><h1>Light</h1></main></body></html>";
        let scripted = Arc::new(StubBrowserPages::scripted_light(html));
        tiers.open_scripted_browser(
            Arc::clone(&scripted) as Arc<dyn goodfetch_page::page_value::BrowserPages>
        );
        assert!(tiers.light_uses_browser());

        let (of_run, second_copies) = test_run_hand_over(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let pooled = PooledSession {
            id: session("pool-1"),
            source: None,
            source_origin: None,
            address_ordinal: None,
            proxy_kind: None,
            place: goodfetch_page::page_value::HeldPlace::default(),
            local_cdp: None,
        };
        let pinned_by = PinnedBy {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
        };
        let home = live.context.engine().home();
        let auto_choice = crate::choice::TierChoice {
            tier: FetchTier::LightBrowser,
            forced: None,
        };
        let request = CrawlRequest {
            id: "req-1".to_owned(),
            url: "https://shop.test/light".to_owned(),
            label: "page".to_owned(),
            payload: None,
            depth: 0,
            method: HttpMethod::get(),
            headers: std::collections::BTreeMap::new(),
            body: None,
        };

        // 1. BeforeNavigate receives the opened PageId; browser_signature hashes
        // rendered HTML; light_exception is None; light_escalated records an
        // unserved call; close_light clears light_pages.
        let hand_over = test_hand_over(&of_run, &second_copies, "req-1", 1, Arc::clone(&lease));
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));
        let seen_before_nav = crate::sync::Mutex::new(Vec::<PageId>::new());
        let before_nav_cb = |page_id: PageId| {
            let slot = &seen_before_nav;
            Box::pin(async move {
                slot.lock().push(page_id);
                Ok(())
            })
                as goodfetch_page::page_value::Opening<'_, Result<(), goodfetch_engine::CallError>>
        };
        let (page_id, navigated) = tiers
            .open_light(
                super::super::LightOpen {
                    tier: &http,
                    run: &live.browser,
                    pooled: &pooled,
                    request: &request,
                    choice: &auto_choice,
                    hand_over: &hand_over,
                    home,
                    pinned_by: &pinned_by,
                    before_navigate: Some(&before_nav_cb),
                },
                &live.context,
            )
            .await
            .expect("scripted open_light with BeforeNavigate succeeds");
        assert_eq!(
            navigated.response.as_ref().map(|r| r.url.as_str()),
            Some("https://shop.test/light")
        );
        assert_eq!(
            seen_before_nav.lock().as_slice(),
            std::slice::from_ref(&page_id)
        );
        assert_eq!(scripted.before_nav_opens.load(Ordering::SeqCst), 1);
        assert_eq!(scripted.plain_opens.load(Ordering::SeqCst), 0);
        assert_eq!(tiers.table_counts().light_pages, 1);
        assert!(
            tiers
                .light_exception(&page_id, "https://shop.test/light")
                .is_none()
        );
        assert!(tiers.light_escalated(&page_id).is_none());

        let sig = tiers
            .browser_signature(
                &live.browser.identity,
                &page_id,
                "https://shop.test/light",
                None,
            )
            .await
            .expect("browser_signature succeeds")
            .expect("scripted read returns signature");
        let expected_sig = goodfetch_extractor::page_signature(
            &goodfetch_extractor::Document {
                html,
                url: "https://shop.test/light",
                base_url: "https://shop.test/light",
                serialization: goodfetch_extractor::Serialization::Served,
            },
            super::super::provenance::chosen_extractor(&live.browser.identity, None).extractor(),
            live.browser.identity.metrics().counted_work(),
        );
        assert_eq!(sig, expected_sig);

        let locator = Locator::new(page_id.clone(), "a.more");
        let _ = tiers
            .discover_links_by_clicking(&locator, &live.context)
            .await
            .expect_err("clicking links on light_browser under auto escalates");
        assert!(tiers.light_escalated(&page_id).is_some());

        tiers.close_light(&page_id).await;
        assert_eq!(tiers.table_counts().light_pages, 0);
        assert_eq!(tiers.table_counts().own_browser_owners, 0);
        assert!(scripted.closed.lock().contains(&page_id));
        drop(attempt_pages);
        assert!(tiers.table_counts().is_empty());

        // 2. Without BeforeNavigate, open() is called (zero hook overhead), and
        // release_light clears light_pages.
        let hand_over_2 = test_hand_over(&of_run, &second_copies, "req-2", 1, Arc::clone(&lease));
        let attempt_pages_2 = tiers.attempt_pages(Arc::clone(&hand_over_2));
        let (page_id_2, _) = tiers
            .open_light(
                super::super::LightOpen {
                    tier: &http,
                    run: &live.browser,
                    pooled: &pooled,
                    request: &request,
                    choice: &auto_choice,
                    hand_over: &hand_over_2,
                    home,
                    pinned_by: &pinned_by,
                    before_navigate: None,
                },
                &live.context,
            )
            .await
            .expect("scripted open_light without BeforeNavigate succeeds");
        assert_eq!(scripted.plain_opens.load(Ordering::SeqCst), 1);
        assert_eq!(tiers.table_counts().light_pages, 1);
        tiers.release_light(&page_id_2);
        assert_eq!(tiers.table_counts().light_pages, 0);
        drop(attempt_pages_2);
        assert!(tiers.table_counts().is_empty());

        // 3. Dropping AttemptPages without close_light/release_light leaves zero
        // table entries.
        let hand_over_3 = test_hand_over(&of_run, &second_copies, "req-3", 1, Arc::clone(&lease));
        let attempt_pages_3 = tiers.attempt_pages(Arc::clone(&hand_over_3));
        let (_page_id_3, _) = tiers
            .open_light(
                super::super::LightOpen {
                    tier: &http,
                    run: &live.browser,
                    pooled: &pooled,
                    request: &request,
                    choice: &auto_choice,
                    hand_over: &hand_over_3,
                    home,
                    pinned_by: &pinned_by,
                    before_navigate: None,
                },
                &live.context,
            )
            .await
            .expect("scripted open_light for drop test succeeds");
        assert_eq!(tiers.table_counts().light_pages, 1);
        drop(attempt_pages_3);
        assert!(tiers.table_counts().is_empty());

        live.finish().await;
    });
}

#[derive(Clone, Copy)]
enum UnsendableLightRequest {
    PostMethod,
    RequestBody,
    CustomHeader,
    SecretHeader,
}

/// Proof for #5167 (`std B-1`): unsendable `light_browser` requests (non-GET
/// method, request body, custom header, or secret header) fail with
/// `browser_required` before opening a page.
#[rstest::rstest]
#[case::post_method(UnsendableLightRequest::PostMethod)]
#[case::request_body(UnsendableLightRequest::RequestBody)]
#[case::custom_header(UnsendableLightRequest::CustomHeader)]
#[case::secret_header(UnsendableLightRequest::SecretHeader)]
fn open_light_over_scripted_browser_pages_rejects_unsendable_request_before_opening(
    #[case] kind: UnsendableLightRequest,
) {
    use std::sync::atomic::Ordering;

    use goodfetch_page::page_value::PooledSession;
    use goodfetch_protocol::browser_cache::PinnedBy;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::foxhound::frontier::{CrawlRequest, HttpBody, HttpMethod};
    use goodfetch_protocol::page::request::SecretHeader;

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let resolved = live
            .browser
            .identity
            .settings()
            .expect("live run has settings")
            .resolved();
        let (http, _) = loopback_browser_run_tier(resolved);
        let tiers = super::super::FetchTiers::serving(Arc::new(UnusedTransport));
        let scripted = Arc::new(StubBrowserPages::scripted_light("<html></html>"));
        tiers.open_scripted_browser(
            Arc::clone(&scripted) as Arc<dyn goodfetch_page::page_value::BrowserPages>
        );
        let (of_run, second_copies) = test_run_hand_over(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let mut hand_over = (*test_hand_over(&of_run, &second_copies, "req-bad", 1, lease)).clone();
        let pooled = PooledSession {
            id: session("pool-unsendable"),
            source: None,
            source_origin: None,
            address_ordinal: None,
            proxy_kind: None,
            place: goodfetch_page::page_value::HeldPlace::default(),
            local_cdp: None,
        };
        let pinned_by = PinnedBy {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
        };
        let home = live.context.engine().home();
        let forced_choice = crate::choice::TierChoice {
            tier: FetchTier::LightBrowser,
            forced: Some(crate::choice::Forced {
                label: None,
                strict_http: false,
            }),
        };
        let mut request = CrawlRequest {
            id: "req-bad".to_owned(),
            url: "https://shop.test/light".to_owned(),
            label: "page".to_owned(),
            payload: None,
            depth: 0,
            method: HttpMethod::get(),
            headers: std::collections::BTreeMap::new(),
            body: None,
        };
        match kind {
            UnsendableLightRequest::PostMethod => {
                request.method = HttpMethod::parse("POST").unwrap();
            }
            UnsendableLightRequest::RequestBody => {
                request.body = Some(HttpBody::new(b"payload".to_vec()));
            }
            UnsendableLightRequest::CustomHeader => {
                request
                    .headers
                    .insert("x-custom".to_owned(), "1".to_owned());
            }
            UnsendableLightRequest::SecretHeader => {
                let mut secrets = std::collections::BTreeMap::new();
                secrets.insert(
                    "authorization".to_owned(),
                    SecretHeader::Value {
                        placeholder: "token".to_owned(),
                        prefix: Some("Bearer ".to_owned()),
                    },
                );
                hand_over = hand_over.with_secret_headers(secrets);
            }
        }
        let hand_over = Arc::new(hand_over);

        let err = tiers
            .open_light(
                super::super::LightOpen {
                    tier: &http,
                    run: &live.browser,
                    pooled: &pooled,
                    request: &request,
                    choice: &forced_choice,
                    hand_over: &hand_over,
                    home,
                    pinned_by: &pinned_by,
                    before_navigate: None,
                },
                &live.context,
            )
            .await
            .expect_err("unsendable light_browser request must fail before opening");
        assert_eq!(
            err.code(),
            goodfetch_protocol::foxhound::fetch::BROWSER_REQUIRED.name,
            "{err}"
        );
        assert_eq!(
            scripted.plain_opens.load(Ordering::SeqCst)
                + scripted.before_nav_opens.load(Ordering::SeqCst),
            0,
            "unsendable requests must not open a page"
        );
        assert!(tiers.table_counts().is_empty());

        live.finish().await;
    });
}

/// Regression proof for #5167 (`disp B-3`): `FetchTiers::open_light` registers
/// `LightPage` before invoking `BeforeNavigate`, so `discover_links_by_clicking`,
/// `Layout`/`Gesture` RPC guards (`page.aria_snapshot`), and `page.request` HTTP
/// routing all hit `light_pages` inside the hook, and bodies recorded during the
/// hook stay readable via `response.body` after `open_light` returns.
#[test]
fn open_light_registers_light_page_before_before_navigate_so_guards_and_page_request_apply() {
    use std::sync::atomic::Ordering;

    use goodfetch_page::page_value::PooledSession;
    use goodfetch_protocol::browser_cache::PinnedBy;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::foxhound::fetch::{BROWSER_REQUIRED, FetchTier};
    use goodfetch_protocol::foxhound::frontier::{CrawlRequest, HttpMethod};
    use goodfetch_protocol::page::{Locator, PageId};
    use serde_json::json;

    goodfetch_test_support::runtime().block_on(async {
        let hits = Arc::new(crate::sync::Mutex::new(Vec::new()));
        let transport: Arc<dyn crate::driver::Transport> = Arc::new(RouteTransport {
            routes: scripted_fetch_routes(),
            hits: Arc::clone(&hits),
        });
        let tiers = super::super::FetchTiers::serving(transport);
        let scripted = Arc::new(StubBrowserPages::scripted_light(
            "<!doctype html><html><body><h1>Light</h1></body></html>",
        ));
        tiers.open_scripted_browser(
            Arc::clone(&scripted) as Arc<dyn goodfetch_page::page_value::BrowserPages>
        );
        let mut live = LiveRun::start_with_tiers(tiers.clone()).await;
        let run_map = json!({
            "site_preferences.respect_robots_txt": false,
        });
        let run_layer = goodfetch_engine::settings::Values::read(
            goodfetch_protocol::settings::SettingsLayer::Run,
            run_map.as_object().unwrap(),
            Product::Foxhound,
        )
        .unwrap();
        let layers = goodfetch_engine::settings::Layers {
            run: run_layer,
            ..goodfetch_engine::settings::Layers::default()
        };
        let resolved =
            goodfetch_engine::settings::resolve(&layers, Product::Foxhound, Product::Foxhound)
                .unwrap();
        let http = tiers
            .built(&live.browser, &live.context, &resolved, None)
            .await
            .expect("build HttpTier over RouteTransport");
        let (of_run, second_copies) = test_run_hand_over_with(&live, &layers);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = test_hand_over(&of_run, &second_copies, "req-b3-guard", 1, lease);
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));
        let pooled = PooledSession {
            id: session("pool-b3-1"),
            source: None,
            source_origin: None,
            address_ordinal: None,
            proxy_kind: None,
            place: goodfetch_page::page_value::HeldPlace::default(),
            local_cdp: None,
        };
        let pinned_by = PinnedBy {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
        };
        let home = live.context.engine().home();
        let forced_choice = crate::choice::TierChoice {
            tier: FetchTier::LightBrowser,
            forced: Some(crate::choice::Forced {
                label: None,
                strict_http: false,
            }),
        };
        let request = CrawlRequest {
            id: "req-b3-guard".to_owned(),
            url: "https://shop.test/light".to_owned(),
            label: "page".to_owned(),
            payload: None,
            depth: 0,
            method: HttpMethod::get(),
            headers: std::collections::BTreeMap::new(),
            body: None,
        };

        let rpc = crate::sync::AsyncMutex::new((&mut live.writer, &mut live.lines));
        let hook_request_id = crate::sync::Mutex::new(Option::<String>::None);
        let before_nav_cb = |page_id: PageId| {
            let tiers = &tiers;
            let scripted = &scripted;
            let hits = &hits;
            let context = &live.context;
            let rpc = &rpc;
            let hook_request_id = &hook_request_id;
            Box::pin(async move {
                assert_eq!(
                    tiers.table_counts().light_pages,
                    1,
                    "LightPage must already be registered when BeforeNavigate runs"
                );
                let locator = Locator::new(page_id.clone(), "a.more");
                let click_err = tiers
                    .discover_links_by_clicking(&locator, context)
                    .await
                    .expect_err("discover_links_by_clicking must be guarded inside BeforeNavigate");
                assert_eq!(click_err.code(), BROWSER_REQUIRED.name, "{click_err}");
                assert_eq!(
                    scripted.click_calls.load(Ordering::SeqCst),
                    0,
                    "guarded click must never forward to BrowserPages"
                );

                let mut guard = rpc.lock().await;
                let (writer, lines) = &mut *guard;
                let aria_reply = send_rpc_raw(
                    writer,
                    lines,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": 10,
                        "method": "page.aria_snapshot",
                        "params": { "page_id": page_id },
                    }),
                )
                .await;
                assert_eq!(
                    aria_reply["error"]["data"]["code"],
                    json!(BROWSER_REQUIRED.name),
                    "Layout op page.aria_snapshot must return browser_required inside BeforeNavigate: {aria_reply}"
                );

                let req_reply = send_rpc_raw(
                    writer,
                    lines,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": 11,
                        "method": "page.request",
                        "params": {
                            "page_id": page_id,
                            "url": "http://shop.test/ok",
                        },
                    }),
                )
                .await;
                assert!(
                    req_reply.get("result").is_some(),
                    "page.request inside BeforeNavigate must route over HTTP transport: {req_reply}"
                );
                assert_eq!(
                    hits.lock().len(),
                    1,
                    "page.request inside BeforeNavigate must hit the Session HTTP Transport"
                );
                let req_id = req_reply["result"]["request_id"]
                    .as_str()
                    .expect("page.request returns request_id")
                    .to_owned();
                *hook_request_id.lock() = Some(req_id);
                Ok(())
            })
                as goodfetch_page::page_value::Opening<'_, Result<(), goodfetch_engine::CallError>>
        };

        let (page_id, _) = tiers
            .open_light(
            super::super::LightOpen {
                tier: &http,
                run: &live.browser,
                pooled: &pooled,
                request: &request,
                choice: &forced_choice,
                hand_over: &hand_over,
                home,
                pinned_by: &pinned_by,
                before_navigate: Some(&before_nav_cb),
            },
            &live.context,
        )
            .await
            .expect("open_light with guarded BeforeNavigate succeeds");
        drop(rpc);

        let recorded_req_id = hook_request_id
            .lock()
            .clone()
            .expect("BeforeNavigate recorded page.request ID");
        let body_reply = send_rpc_raw(
            &mut live.writer,
            &mut live.lines,
            &json!({
                "jsonrpc": "2.0",
                "id": 12,
                "method": "response.body",
                "params": {
                    "page_id": page_id,
                    "request_id": recorded_req_id,
                },
            }),
        )
        .await;
        assert!(
            body_reply.get("result").is_some(),
            "response.body after open_light must still find body stored during BeforeNavigate: {body_reply}"
        );

        tiers.close_light(&page_id).await;
        drop(attempt_pages);
        assert!(tiers.table_counts().is_empty());
        live.finish().await;
    });
}

/// Regression proof for #5167 (`disp B-3`): when a `BeforeNavigate` hook on
/// `light_browser` under `auto` triggers an unserved operation and returns
/// `Ok(())`, `open_light` preserves the `escalated` mark on `LightPage`.
#[test]
fn open_light_preserves_before_navigate_escalation_under_auto() {
    use std::sync::atomic::Ordering;

    use goodfetch_page::page_value::PooledSession;
    use goodfetch_protocol::browser_cache::PinnedBy;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::foxhound::frontier::{CrawlRequest, HttpMethod};
    use goodfetch_protocol::page::{Locator, PageId};

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let resolved = live
            .browser
            .identity
            .settings()
            .expect("live run has settings")
            .resolved();
        let (http, _) = loopback_browser_run_tier(resolved);
        let tiers = super::super::FetchTiers::serving(Arc::new(UnusedTransport));
        let scripted = Arc::new(StubBrowserPages::scripted_light(
            "<!doctype html><html><body><h1>Auto</h1></body></html>",
        ));
        tiers.open_scripted_browser(
            Arc::clone(&scripted) as Arc<dyn goodfetch_page::page_value::BrowserPages>
        );
        let (of_run, second_copies) = test_run_hand_over(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = test_hand_over(&of_run, &second_copies, "req-b3-auto", 1, lease);
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));
        let pooled = PooledSession {
            id: session("pool-b3-auto"),
            source: None,
            source_origin: None,
            address_ordinal: None,
            proxy_kind: None,
            place: goodfetch_page::page_value::HeldPlace::default(),
            local_cdp: None,
        };
        let pinned_by = PinnedBy {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
        };
        let home = live.context.engine().home();
        let auto_choice = crate::choice::TierChoice {
            tier: FetchTier::LightBrowser,
            forced: None,
        };
        let request = CrawlRequest {
            id: "req-b3-auto".to_owned(),
            url: "https://shop.test/light".to_owned(),
            label: "page".to_owned(),
            payload: None,
            depth: 0,
            method: HttpMethod::get(),
            headers: std::collections::BTreeMap::new(),
            body: None,
        };

        let before_nav_cb = |page_id: PageId| {
            let tiers = &tiers;
            let scripted = &scripted;
            let context = &live.context;
            Box::pin(async move {
                let locator = Locator::new(page_id, "a.more");
                let err = tiers
                    .discover_links_by_clicking(&locator, context)
                    .await
                    .expect_err(
                        "unserved Gesture call under auto must escalate inside BeforeNavigate",
                    );
                assert_eq!(
                    err.code(),
                    goodfetch_protocol::foxhound::crawl::ATTEMPT_ENDED.name,
                    "{err}"
                );
                assert_eq!(scripted.click_calls.load(Ordering::SeqCst), 0);
                Ok(())
            })
                as goodfetch_page::page_value::Opening<'_, Result<(), goodfetch_engine::CallError>>
        };

        let (page_id, _) = tiers
            .open_light(
                super::super::LightOpen {
                    tier: &http,
                    run: &live.browser,
                    pooled: &pooled,
                    request: &request,
                    choice: &auto_choice,
                    hand_over: &hand_over,
                    home,
                    pinned_by: &pinned_by,
                    before_navigate: Some(&before_nav_cb),
                },
                &live.context,
            )
            .await
            .expect("open_light succeeds when hook absorbs escalation error");
        assert!(
            tiers.light_escalated(&page_id).is_some(),
            "finish_light_page must preserve escalated mark recorded during BeforeNavigate"
        );

        tiers.close_light(&page_id).await;
        drop(attempt_pages);
        assert!(tiers.table_counts().is_empty());
        live.finish().await;
    });
}

/// Regression proof for #5167 (`disp B-3`): when `BeforeNavigate` returns an
/// error, `open_light` cleans up the early-registered `LightPage` entry
/// immediately rather than leaking it in `light_pages`.
#[test]
fn open_light_cleans_up_early_light_page_when_before_navigate_fails() {
    use goodfetch_page::page_value::PooledSession;
    use goodfetch_protocol::browser_cache::PinnedBy;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::foxhound::frontier::{CrawlRequest, HttpMethod};
    use goodfetch_protocol::jsonrpc::ProtocolFailure;
    use goodfetch_protocol::page::PageId;

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let resolved = live
            .browser
            .identity
            .settings()
            .expect("live run has settings")
            .resolved();
        let (http, _) = loopback_browser_run_tier(resolved);
        let tiers = super::super::FetchTiers::serving(Arc::new(UnusedTransport));
        let scripted = Arc::new(StubBrowserPages::scripted_light("<html></html>"));
        tiers.open_scripted_browser(
            Arc::clone(&scripted) as Arc<dyn goodfetch_page::page_value::BrowserPages>
        );
        let (of_run, second_copies) = test_run_hand_over(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = test_hand_over(&of_run, &second_copies, "req-b3-fail", 1, lease);
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));
        let pooled = PooledSession {
            id: session("pool-b3-fail"),
            source: None,
            source_origin: None,
            address_ordinal: None,
            proxy_kind: None,
            place: goodfetch_page::page_value::HeldPlace::default(),
            local_cdp: None,
        };
        let pinned_by = PinnedBy {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
        };
        let home = live.context.engine().home();
        let auto_choice = crate::choice::TierChoice {
            tier: FetchTier::LightBrowser,
            forced: None,
        };
        let request = CrawlRequest {
            id: "req-b3-fail".to_owned(),
            url: "https://shop.test/light".to_owned(),
            label: "page".to_owned(),
            payload: None,
            depth: 0,
            method: HttpMethod::get(),
            headers: std::collections::BTreeMap::new(),
            body: None,
        };

        let before_nav_cb = |_page_id: PageId| {
            let tiers = &tiers;
            Box::pin(async move {
                assert_eq!(tiers.table_counts().light_pages, 1);
                Err(goodfetch_engine::CallError::protocol(
                    ProtocolFailure::InternalError,
                    "hook aborted navigation",
                ))
            })
                as goodfetch_page::page_value::Opening<'_, Result<(), goodfetch_engine::CallError>>
        };

        let _ = tiers
            .open_light(
                super::super::LightOpen {
                    tier: &http,
                    run: &live.browser,
                    pooled: &pooled,
                    request: &request,
                    choice: &auto_choice,
                    hand_over: &hand_over,
                    home,
                    pinned_by: &pinned_by,
                    before_navigate: Some(&before_nav_cb),
                },
                &live.context,
            )
            .await
            .expect_err("failed BeforeNavigate must fail open_light");
        assert_eq!(
            tiers.table_counts().light_pages,
            0,
            "failed BeforeNavigate must clean up early LightPage immediately"
        );
        drop(attempt_pages);
        assert!(tiers.table_counts().is_empty());
        live.finish().await;
    });
}

/// Regression proof for #5167 (`disp B-3`): dropping an `open_light` future
/// while suspended inside `BeforeNavigate` cleans up the early-registered
/// `LightPage` via drop guard without leaking `light_pages`.
#[test]
fn open_light_cleans_up_early_light_page_when_cancelled_during_before_navigate() {
    use goodfetch_page::page_value::PooledSession;
    use goodfetch_protocol::browser_cache::PinnedBy;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::foxhound::frontier::{CrawlRequest, HttpMethod};
    use goodfetch_protocol::page::PageId;

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let resolved = live
            .browser
            .identity
            .settings()
            .expect("live run has settings")
            .resolved();
        let (http, _) = loopback_browser_run_tier(resolved);
        let tiers = super::super::FetchTiers::serving(Arc::new(UnusedTransport));
        let scripted = Arc::new(StubBrowserPages::scripted_light("<html></html>"));
        tiers.open_scripted_browser(
            Arc::clone(&scripted) as Arc<dyn goodfetch_page::page_value::BrowserPages>
        );
        let (of_run, second_copies) = test_run_hand_over(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = test_hand_over(&of_run, &second_copies, "req-b3-cancel", 1, lease);
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));
        let pooled = PooledSession {
            id: session("pool-b3-cancel"),
            source: None,
            source_origin: None,
            address_ordinal: None,
            proxy_kind: None,
            place: goodfetch_page::page_value::HeldPlace::default(),
            local_cdp: None,
        };
        let pinned_by = PinnedBy {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
        };
        let home = live.context.engine().home();
        let auto_choice = crate::choice::TierChoice {
            tier: FetchTier::LightBrowser,
            forced: None,
        };
        let request = CrawlRequest {
            id: "req-b3-cancel".to_owned(),
            url: "https://shop.test/light".to_owned(),
            label: "page".to_owned(),
            payload: None,
            depth: 0,
            method: HttpMethod::get(),
            headers: std::collections::BTreeMap::new(),
            body: None,
        };

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let entered_slot = crate::sync::Mutex::new(Some(entered_tx));
        let before_nav_cb = |_page_id: PageId| {
            let tiers = &tiers;
            let entered_slot = &entered_slot;
            Box::pin(async move {
                assert_eq!(tiers.table_counts().light_pages, 1);
                if let Some(tx) = entered_slot.lock().take() {
                    let _ = tx.send(());
                }
                std::future::pending::<()>().await;
                Ok(())
            })
                as goodfetch_page::page_value::Opening<'_, Result<(), goodfetch_engine::CallError>>
        };

        {
            let opening = tiers.open_light(
                super::super::LightOpen {
                    tier: &http,
                    run: &live.browser,
                    pooled: &pooled,
                    request: &request,
                    choice: &auto_choice,
                    hand_over: &hand_over,
                    home,
                    pinned_by: &pinned_by,
                    before_navigate: Some(&before_nav_cb),
                },
                &live.context,
            );
            tokio::select! {
                _ = opening => panic!("open_light unexpectedly completed while hook pended"),
                _ = entered_rx => {}
            }
        }

        assert_eq!(
            tiers.table_counts().light_pages,
            0,
            "dropping open_light mid-BeforeNavigate must clean up early LightPage"
        );
        drop(attempt_pages);
        assert!(tiers.table_counts().is_empty());
        live.finish().await;
    });
}

/// Regression proof for #5182: closing a `light_browser` page that also holds
/// `BrowserRead` state through `page.close` must not drop `page_id` from attempt
/// ownership while leaving its `LightPage` leaked in `Served` after
/// `AttemptPages` drops.
#[test]
fn light_page_with_browser_state_closed_via_page_close_reclaims_light_page_on_attempt_drop() {
    use goodfetch_page::page_value::{DocumentReader as _, PooledSession, ReadDocument};
    use goodfetch_protocol::browser_cache::PinnedBy;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::foxhound::frontier::{CrawlRequest, HttpMethod};
    use goodfetch_protocol::page::session_pages::PAGE_CLOSE;

    goodfetch_test_support::runtime().block_on(async {
        let tiers = super::super::FetchTiers::serving(Arc::new(UnusedTransport));
        let scripted = Arc::new(StubBrowserPages::scripted_light(
            "<!doctype html><html><body><h1>Light</h1></body></html>",
        ));
        tiers.open_scripted_browser(
            Arc::clone(&scripted) as Arc<dyn goodfetch_page::page_value::BrowserPages>
        );
        let mut live = LiveRun::start_with_tiers(tiers.clone()).await;
        let resolved = live
            .browser
            .identity
            .settings()
            .expect("live run has settings")
            .resolved();
        let (http, _) = loopback_browser_run_tier(resolved);
        let (of_run, second_copies) = test_run_hand_over(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = test_hand_over(&of_run, &second_copies, "req-light-close", 1, lease);
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));
        let pooled = PooledSession {
            id: session("pool-light-close"),
            source: None,
            source_origin: None,
            address_ordinal: None,
            proxy_kind: None,
            place: goodfetch_page::page_value::HeldPlace::default(),
            local_cdp: None,
        };
        let pinned_by = PinnedBy {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
        };
        let home = live.context.engine().home();
        let auto_choice = crate::choice::TierChoice {
            tier: FetchTier::LightBrowser,
            forced: None,
        };
        let request = CrawlRequest {
            id: "req-light-close".to_owned(),
            url: "https://shop.test/light".to_owned(),
            label: "page".to_owned(),
            payload: None,
            depth: 0,
            method: HttpMethod::get(),
            headers: std::collections::BTreeMap::new(),
            body: None,
        };

        let (page_id, _) = tiers
            .open_light(
            super::super::LightOpen {
                tier: &http,
                run: &live.browser,
                pooled: &pooled,
                request: &request,
                choice: &auto_choice,
                hand_over: &hand_over,
                home,
                pinned_by: &pinned_by,
                before_navigate: None,
            },
            &live.context,
        )
            .await
            .expect("scripted open_light succeeds");

        // Record BrowserRead state on the same PageId, as BrowserReader does
        // during a live light_browser navigation.
        let reader =
            super::super::reading::BrowserReader::new(Arc::clone(&tiers.served), Arc::clone(&hand_over));
        let headers = vec![("content-type".to_owned(), "text/html".to_owned())];
        let _ = reader.read(
            &ReadDocument {
                page_id: &page_id,
                request_id: "net-light-1",
                own: true,
                url: "https://shop.test/light",
                status: 200,
                headers: &headers,
            },
            Some(b"<!doctype html><html><body><h1>Light</h1></body></html>"),
        );
        assert_eq!(tiers.table_counts().light_pages, 1);
        assert_eq!(tiers.table_counts().browser, 1);

        // Dispatch `page.close` through the RPC call guard without calling `close_light`.
        let _ = send_rpc_raw(
            &mut live.writer,
            &mut live.lines,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": 91,
                "method": PAGE_CLOSE.name,
                "params": { "page_id": page_id },
            }),
        )
        .await;

        drop(attempt_pages);
        assert!(
            tiers.table_counts().is_empty(),
            "dropping AttemptPages after page.close on a light_browser page must reclaim every table entry, got {:?}",
            tiers.table_counts()
        );
        live.finish().await;
    });
}

/// Regression proof for #5182: `FetchTiers::sweep_run` must reclaim an
/// ownerless `ReplacedBody` browser entry recorded without a live
/// `AttemptPages` guard.
#[test]
fn sweep_run_reclaims_ownerless_replaced_browser_body() {
    use goodfetch_page::page_value::HandlerPages as _;
    use goodfetch_protocol::page::PageId;

    goodfetch_test_support::runtime().block_on(async {
        let reads = Arc::new(crate::sync::Mutex::new(Vec::new()));
        let tiers = super::super::FetchTiers::new();
        tiers.opened(Arc::new(StubBrowserPages::recording_reads(Arc::clone(
            &reads,
        ))));
        let live = LiveRun::start().await;

        let page_id = PageId("ownerless-replaced-page".to_owned());
        tiers
            .replace_body(
                &live.browser,
                &page_id,
                Some("req-ownerless"),
                b"<html><body>replaced</body></html>".to_vec(),
                goodfetch_engine::run_files::BodyEncodingHint::default(),
            )
            .await;
        assert_eq!(tiers.table_counts().browser, 1);

        tiers.sweep_run(live.browser.identity.id());
        assert!(
            tiers.table_counts().is_empty(),
            "sweep_run must reclaim ownerless replaced_body browser entries, got {:?}",
            tiers.table_counts()
        );
        live.finish().await;
    });
}

/// Behavioral proof for #5182: a `light_browser` page holding a non-document
/// response (ADR 0119) routes document-reading calls to `response_not_document`
/// without escalating, serves its stored bytes via `response.body`, and still
/// routes `page.request` over the Session HTTP transport under unified
/// `PageCall` dispatch.
#[test]
fn light_page_with_not_document_preserves_browser_precedence_and_light_dispatch() {
    use goodfetch_page::page_value::{DocumentReader as _, PooledSession, ReadDocument};
    use goodfetch_protocol::browser_cache::PinnedBy;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::foxhound::fetch::{FetchTier, RESPONSE_NOT_DOCUMENT};
    use goodfetch_protocol::foxhound::frontier::{CrawlRequest, HttpMethod};
    use goodfetch_protocol::page::request::PAGE_REQUEST;
    use goodfetch_protocol::page::{PAGE_CONTENT, PageResponse};

    goodfetch_test_support::runtime().block_on(async {
        let transport = scripted_transport([(
            "http://shop.test/api/ping",
            Some("application/json"),
            b"{\"ok\":true}".as_slice(),
        )]);
        let tiers = super::super::FetchTiers::serving(Arc::clone(&transport));
        let scripted = Arc::new(StubBrowserPages::scripted_light("<html></html>"));
        tiers.open_scripted_browser(
            Arc::clone(&scripted) as Arc<dyn goodfetch_page::page_value::BrowserPages>
        );
        let mut live = LiveRun::start_with_tiers(tiers.clone()).await;
        let http = test_http_tier_with_transport(transport);
        let (of_run, second_copies) = test_run_hand_over_no_preferences(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = hand_over_with(
            &test_hand_over(&of_run, &second_copies, "req-light-not-doc", 1, lease),
            |inputs| {
                inputs.content_types =
                    crate::content_types::ContentTypes::of(&serde_json::json!([
                        "text/html",
                        "text/plain"
                    ]))
                    .unwrap();
            },
        );
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));
        let pooled = PooledSession {
            id: session("pool-light-not-doc"),
            source: None,
            source_origin: None,
            address_ordinal: None,
            proxy_kind: None,
            place: goodfetch_page::page_value::HeldPlace::default(),
            local_cdp: None,
        };
        let pinned_by = PinnedBy {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
        };
        let home = live.context.engine().home();
        let auto_choice = crate::choice::TierChoice {
            tier: FetchTier::LightBrowser,
            forced: None,
        };
        let request = CrawlRequest {
            id: "req-light-not-doc".to_owned(),
            url: "https://shop.test/note.txt".to_owned(),
            label: "page".to_owned(),
            payload: None,
            depth: 0,
            method: HttpMethod::get(),
            headers: std::collections::BTreeMap::new(),
            body: None,
        };

        let (page_id, _) = tiers
            .open_light(
                super::super::LightOpen {
                    tier: &http,
                    run: &live.browser,
                    pooled: &pooled,
                    request: &request,
                    choice: &auto_choice,
                    hand_over: &hand_over,
                    home,
                    pinned_by: &pinned_by,
                    before_navigate: None,
                },
                &live.context,
            )
            .await
            .expect("scripted open_light succeeds");

        let reader = super::super::reading::BrowserReader::new(
            Arc::clone(&tiers.served),
            Arc::clone(&hand_over),
        );
        let headers = vec![(
            "Content-Type".to_owned(),
            "text/plain; charset=utf-8".to_owned(),
        )];
        let _ = reader.read(
            &ReadDocument {
                page_id: &page_id,
                request_id: "net-light-not-doc",
                own: true,
                url: "https://shop.test/note.txt",
                status: 200,
                headers: &headers,
            },
            Some(b"plain text payload"),
        );

        // Document-reading call fails with `response_not_document` and does NOT escalate.
        let content_reply = send_rpc_raw(
            &mut live.writer,
            &mut live.lines,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": 92,
                "method": PAGE_CONTENT.name,
                "params": { "page_id": page_id },
            }),
        )
        .await;
        assert_eq!(
            content_reply["error"]["data"]["code"],
            serde_json::json!(RESPONSE_NOT_DOCUMENT.name),
            "not_document on light_browser must return response_not_document: {content_reply}"
        );
        assert!(
            tiers.light_escalated(&page_id).is_none(),
            "response_not_document must never escalate light_browser"
        );

        // `response.body` serves the non-document payload.
        let handle = fetch_response_body_rpc(&mut live, &page_id, "net-light-not-doc").await;
        assert_eq!(decode_stored_body(&handle), "plain text payload");

        // `page.request` still dispatches through light_browser's Session HTTP transport.
        let req_json = live
            .call_rpc(
                PAGE_REQUEST.name,
                serde_json::json!({
                    "page_id": page_id.0,
                    "url": "http://shop.test/api/ping",
                }),
            )
            .await;
        let resp: PageResponse = serde_json::from_value(req_json).expect("PageResponse JSON");
        assert_eq!(resp.status, 200);
        let req_body = fetch_response_body_rpc(&mut live, &page_id, &resp.request_id).await;
        assert_eq!(decode_stored_body(&req_body), "{\"ok\":true}");

        tiers.close_light(&page_id).await;
        drop(attempt_pages);
        assert!(tiers.table_counts().is_empty());
        live.finish().await;
    });
}
