//! `fetch.strict_http`, selected PDF / non-PDF / plugin documents, frame locator rejection, non-document RPC refusals, and HTTP field-extraction matrix tests.

use std::sync::Arc;

use super::fixtures::*;

/// `FetchTiers::check_without_context` rejects every browser-requiring Run
/// setting under `fetch.strict_http: true` before dispatch (Spec #4754 / #4850).
#[rstest::rstest]
#[case::default_consent_answer(
    &serde_json::json!({ "fetch": { "strict_http": true } }),
    "consent.handling", "default"
)]
#[case::consent_detect(
    &serde_json::json!({
        "fetch": { "strict_http": true },
        "consent": { "handling": "detect" }
    }),
    "consent.handling", "run"
)]
#[case::consent_on_wall_ask(
    &serde_json::json!({
        "fetch": { "strict_http": true },
        "consent": { "handling": "off", "on_wall": "ask" }
    }),
    "consent.on_wall", "run"
)]
#[case::tier_race(
    &serde_json::json!({
        "fetch": { "strict_http": true, "tier_race": true },
        "consent": { "handling": "off" }
    }),
    "fetch.tier_race", "run"
)]
#[case::light_browser(
    &serde_json::json!({
        "fetch": { "strict_http": true, "light_browser": true },
        "consent": { "handling": "off" }
    }),
    "fetch.light_browser", "run"
)]
#[case::run_tier_browser(
    &serde_json::json!({
        "fetch": { "strict_http": true, "tier": "browser" },
        "consent": { "handling": "off" }
    }),
    "fetch.tier", "run"
)]
#[case::run_tier_discovered_api(
    &serde_json::json!({
        "fetch": { "strict_http": true, "tier": "discovered_api" },
        "consent": { "handling": "off" }
    }),
    "fetch.tier", "run"
)]
#[case::run_http_from_browser(
    &serde_json::json!({
        "fetch": { "strict_http": true, "http_from": "browser" },
        "consent": { "handling": "off" }
    }),
    "fetch.http_from", "run"
)]
#[case::run_session_source_cdp(
    &serde_json::json!({
        "fetch": { "strict_http": true },
        "consent": { "handling": "off" },
        "session": {
            "source": {
                "kind": "cdp_url",
                "url": "ws://127.0.0.1:9222/devtools/browser/1"
            }
        }
    }),
    "session.source", "run"
)]
#[case::run_pool_sources_installed(
    &serde_json::json!({
        "fetch": { "strict_http": true },
        "consent": { "handling": "off" },
        "session": {
            "pool": {
                "sources": [{
                    "kind": "installed_browser",
                    "browser": "chromium",
                    "domains": ["shop.test"]
                }]
            }
        }
    }),
    "session.pool.sources", "run"
)]
fn strict_http_rejects_early_run_conflicts(
    #[case] run_json: &serde_json::Value,
    #[case] expected_key: &str,
    #[case] expected_layer: &str,
) {
    use std::collections::BTreeMap;

    let empty_labels = crate::choice::LabelSettings::of(&BTreeMap::new()).unwrap();
    let resolved = resolve_foxhound_run(run_json);
    let err = super::super::FetchTiers::check_without_context(&resolved, &empty_labels)
        .expect_err("strict_http conflict must be refused");
    assert_eq!(err.code(), "setting_not_applicable", "{err}");
    assert_eq!(
        err.details()
            .and_then(|d| d.get("key"))
            .and_then(|v| v.as_str()),
        Some(expected_key),
        "{err}"
    );
    assert_eq!(
        err.details().expect("conflict details")["layer"],
        expected_layer
    );
}

/// `FetchTiers::check` rejects browser-requiring Label settings under
/// `fetch.strict_http: true` and accepts non-browser `session.source`
/// (Spec #4754 / #4850).
#[test]
fn strict_http_rejects_label_conflicts_and_accepts_cookie_header_source() {
    use std::collections::BTreeMap;

    use goodfetch_protocol::foxhound::crawl::LabelDeclaration;
    use serde_json::json;

    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let live = LiveRun::start().await;
        let empty_labels = crate::choice::LabelSettings::of(&BTreeMap::new()).unwrap();
        let valid_strict = resolve_foxhound_run(&json!({
            "fetch": { "strict_http": true },
            "consent": { "handling": "off" }
        }));
        let bad_tier_labels = crate::choice::LabelSettings::of(&BTreeMap::from([(
            "browser_label".to_owned(),
            LabelDeclaration {
                payload: None,
                settings: json!({ "fetch": { "tier": "browser" } })
                    .as_object()
                    .unwrap()
                    .clone(),
            },
        )]))
        .unwrap();
        let err = super::super::FetchTiers::check(&valid_strict, &bad_tier_labels, &live.context)
            .expect_err("label forcing browser must be refused");
        assert_eq!(err.code(), "setting_not_applicable");
        assert_eq!(
            err.details(),
            json!({
                "key": "fetch.tier",
                "layer": "run",
                "fix": "`fetch.tier: http` or `fetch.strict_http: false`"
            })
            .as_object()
        );

        let bad_from_labels = crate::choice::LabelSettings::of(&BTreeMap::from([(
            "from_browser".to_owned(),
            LabelDeclaration {
                payload: None,
                settings: json!({ "fetch": { "http_from": "browser" } })
                    .as_object()
                    .unwrap()
                    .clone(),
            },
        )]))
        .unwrap();
        let err = super::super::FetchTiers::check(&valid_strict, &bad_from_labels, &live.context)
            .expect_err("label setting fetch.http_from: browser must be refused");
        assert_eq!(err.code(), "setting_not_applicable");
        assert_eq!(
            err.details(),
            json!({
                "key": "fetch.http_from",
                "layer": "run",
                "fix": "`fetch.http_from: learned` or `fetch.strict_http: false`"
            })
            .as_object()
        );

        let with_cookies = resolve_foxhound_run(&json!({
            "fetch": { "strict_http": true, "tier": "http" },
            "consent": { "handling": "off" },
            "session": {
                "source": {
                    "kind": "cookie_header",
                    "header": "sid=acct-a",
                    "domain": "shop.test"
                }
            }
        }));
        super::super::FetchTiers::check(&with_cookies, &empty_labels, &live.context)
            .expect("strict_http with consent.handling=off and cookie_header must succeed");

        live.finish().await;
    });
}

/// `HttpTier::build` skips `BrowserPages::document_request` (zero `--version`
/// discovery/probes) under `fetch.strict_http: true` while keeping ordinary
/// forced HTTP intact (Spec #4754 / #4850).
#[test]
fn strict_http_skips_browser_version_discovery_while_forced_http_keeps_it() {
    use serde_json::json;

    use crate::sync::{AtomicU64, Ordering};

    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let live = LiveRun::start().await;
        let valid_strict = resolve_foxhound_run(&json!({
            "fetch": { "strict_http": true },
            "consent": { "handling": "off" }
        }));

        let strict_calls = Arc::new(AtomicU64::new(0));
        let strict_pages: Arc<dyn goodfetch_page::page_value::BrowserPages> = Arc::new(
            StubBrowserPages::counting_document_requests(Arc::clone(&strict_calls), None),
        );
        let _strict_tier = super::super::HttpTier::build(
            Some(&strict_pages),
            None,
            &live.browser,
            &live.context,
            &valid_strict,
            None,
        )
        .await
        .expect("strict_http HttpTier must build without browser version discovery");
        assert_eq!(
            strict_calls.load(Ordering::SeqCst),
            0,
            "fetch.strict_http: true must never invoke BrowserPages::document_request"
        );

        let control_forced_http = resolve_foxhound_run(&json!({
            "fetch": { "tier": "http" },
            "consent": { "handling": "off" }
        }));
        let control_calls = Arc::new(AtomicU64::new(0));
        let control_pages: Arc<dyn goodfetch_page::page_value::BrowserPages> = Arc::new(
            StubBrowserPages::counting_document_requests(Arc::clone(&control_calls), None),
        );
        let _control_tier = super::super::HttpTier::build(
            Some(&control_pages),
            None,
            &live.browser,
            &live.context,
            &control_forced_http,
            None,
        )
        .await
        .expect("ordinary forced HTTP HttpTier must build");
        assert_eq!(
            control_calls.load(Ordering::SeqCst),
            1,
            "ordinary forced HTTP (strict_http=false) keeps browser document_request probe intact"
        );

        live.finish().await;
    });
}

/// `SelectedBuiltinDoc::formats_with_options` offloads the cold parse +
/// projection in one `owner().analysis` handoff (`F1.analysis_handoffs = 1`,
/// `F1.document_parses = 1`), keeps plain warm-cache reads zero-handoff without
/// cloning `ParsedDocument`, and offloads warm-cache CPU-heavy reads
/// (`passages`, `resolve`, `numbered_links`) onto `owner().handler_analysis`
/// (`#4865`, `#5152`).
#[test]
fn selected_pdf_formats_offloads_cpu_work_without_reparse_or_plain_handler_handoff() {
    use goodfetch_counted_work::Row;
    use goodfetch_protocol::page::{
        Asked, FormatsRequest, MarkdownContent, MarkdownFormat, MarkdownOptions,
    };

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let pdf_bytes =
            minimal_one_page_pdf("Audit summary [ref](https://example.test/ref) holds.");
        let selected = super::super::selected_doc::SelectedBuiltinDoc::new(
            "application/pdf".to_owned(),
            "https://docs.test/audit.pdf".to_owned(),
            None,
            None,
            pdf_bytes,
            Arc::clone(&live.browser),
        );
        let work = live.browser.identity.metrics().counted_work().clone();

        // 1. Cold-cache `passages` request: single `analysis` handoff parses AND projects.
        let first = selected
            .clone()
            .formats_with_options(
                FormatsRequest {
                    passages: Some(Asked),
                    ..FormatsRequest::default()
                },
                None,
                None,
            )
            .await
            .expect("cold passages succeeds");
        let cite = first.passages.as_ref().expect("passages present").passages[0]
            .citation
            .clone();
        assert_eq!(work.read(Row::PageDocumentParses), 1);
        assert_eq!(work.read(Row::PageAnalysisHandoffs), 1);
        assert_eq!(work.read(Row::HandlerAnalysisHandoffs), 0);

        // 2. Warm-cache plain read: borrows cached Arc<ParsedDocument> with zero extra handoff.
        let plain = selected
            .clone()
            .formats_with_options(
                FormatsRequest {
                    text: Some(Asked),
                    markdown: Some(MarkdownFormat::Asked(Asked)),
                    ..FormatsRequest::default()
                },
                None,
                None,
            )
            .await
            .expect("warm plain read succeeds");
        assert!(
            plain
                .text
                .as_deref()
                .unwrap_or_default()
                .contains("Audit summary")
        );
        assert_eq!(work.read(Row::PageDocumentParses), 1);
        assert_eq!(work.read(Row::PageAnalysisHandoffs), 1);
        assert_eq!(work.read(Row::HandlerAnalysisHandoffs), 0);

        // 3. Warm-cache `resolve` offloads onto `handler_analysis` without re-parsing.
        let resolved = selected
            .clone()
            .formats_with_options(FormatsRequest::default(), Some(cite), None)
            .await
            .expect("warm resolve succeeds");
        assert_eq!(resolved.resolved.as_ref().and_then(|r| r.page), Some(1));
        assert_eq!(work.read(Row::PageDocumentParses), 1);
        assert_eq!(work.read(Row::PageAnalysisHandoffs), 1);
        assert_eq!(work.read(Row::HandlerAnalysisHandoffs), 1);

        // 4. Warm-cache `numbered_links` markdown offloads onto `handler_analysis`.
        let numbered = selected
            .clone()
            .formats_with_options(
                FormatsRequest {
                    markdown: Some(MarkdownFormat::Options(MarkdownOptions {
                        content: MarkdownContent::Full,
                        numbered_links: true,
                    })),
                    ..FormatsRequest::default()
                },
                None,
                None,
            )
            .await
            .expect("warm numbered_links succeeds");
        assert!(
            numbered
                .markdown
                .as_deref()
                .unwrap_or_default()
                .contains("[1]: https://example.test/ref")
        );
        assert_eq!(work.read(Row::PageDocumentParses), 1);
        assert_eq!(work.read(Row::PageAnalysisHandoffs), 1);
        assert_eq!(work.read(Row::HandlerAnalysisHandoffs), 2);

        live.finish().await;
    });
}

/// Frame-scoped locators must never silently drop `locator.frames` and read or
/// wait against the main HTML document:
/// - `FetchTiers::links` refuses frame locators with `invalid_params` on both
///   HTTP-served and browser pages without invoking `BrowserPages::read`;
/// - `FetchTiers::discover_links_by_clicking` refuses frame locators with
///   `invalid_params`;
/// - HTTP-tier `locator.wait_for` / `locator.wait_for_count` escalates/refuses
///   frame locators via `tiers.unserved` even when the inner selector matches
///   in the main HTML document.
#[test]
fn frame_locators_never_fall_back_to_main_document_in_links_or_http_waits() {
    use goodfetch_engine::ParsedUrl;
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_page::page_value::{HandlerPages as _, RemovedFieldsSlot, ServedDocument};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::foxhound::frontier::{
        CRAWL_REQUEST_ENQUEUE_LINKS, CRAWL_REQUEST_LINKS,
    };
    use goodfetch_protocol::page::waits::{
        Count, ElementState, LocatorWaitForParams, WaitForCountParams,
    };
    use goodfetch_protocol::page::{FrameLocator, Locator, PageId};

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let reads = Arc::new(crate::sync::Mutex::new(Vec::new()));
        let tiers = super::super::FetchTiers::new();
        tiers.opened(Arc::new(StubBrowserPages::recording_reads(Arc::clone(&reads))));

        let work = live.browser.identity.metrics().counted_work().clone();
        let browser_page = PageId("browser-frame-page".to_owned());
        let owner_loc = FrameLocator::new(browser_page.clone(), Some("#child")).locator("a.link");
        let any_loc = FrameLocator::new(browser_page.clone(), None).locator("a.link");

        // 1. Browser-tier `FetchTiers::links` refuses frame locators without touching `BrowserPages::read`.
        for loc in [&owner_loc, &any_loc] {
            let err = tiers
                .links(loc, CRAWL_REQUEST_LINKS.name, &work)
                .await
                .expect("browser tier is attached")
                .expect_err("frame locator must be refused on browser_links");
            match err {
                super::super::LinksUnread::Page(call_err) => {
                    assert_eq!(call_err.code(), "invalid_params");
                }
                super::super::LinksUnread::Selector(other) => {
                    panic!("expected invalid_params CallError, got Selector({other})");
                }
            }
        }
        assert!(
            reads.lock().is_empty(),
            "browser_links must not call BrowserPages::read for frame locators"
        );

        // 2. `discover_links_by_clicking` refuses frame locators directly.
        let click_err = tiers
            .discover_links_by_clicking(&owner_loc, &live.context)
            .await
            .expect_err("frame locator must be refused by discover_links_by_clicking");
        assert_eq!(click_err.code(), "invalid_params");

        // 3. HTTP-served page containing matching `<a class="link">` and `<button id="shared">`:
        //    - `FetchTiers::links` refuses frame locators with `invalid_params` instead of reading main HTML.
        //    - `calls::locator_wait_for` / `calls::locator_wait_for_count` refuse/escalate
        //      frame locators instead of returning `Reached {}` from the main HTML document.
        let (of_run, second_copies) = test_run_hand_over(&live);
        let hand_over = test_hand_over(
            &of_run,
            &second_copies,
            "req-served",
            1,
            Arc::new(ToggleLease {
                released: crate::sync::Mutex::new(false),
            }),
        );
        let hand_over_count = test_hand_over(
            &of_run,
            &second_copies,
            "req-served-count",
            1,
            Arc::new(ToggleLease {
                released: crate::sync::Mutex::new(false),
            }),
        );
        let http_page = PageId("served-frame-page".to_owned());
        let http_page_count = PageId("served-frame-page-count".to_owned());
        let doc_url = ParsedUrl::parse("https://site.test/").unwrap();
        let document = Arc::new(ServedDocument {
            run: Arc::clone(&live.browser),
            url: doc_url.clone(),
            base_url: doc_url,
            html: bytestring::ByteString::from_static(
                r#"<!doctype html><html><body><a class="link" href="/main">Main</a><button id="shared">Main</button></body></html>"#,
            ),
            extractor: None,
            tree: None,
            formats: None,
            removed_fields: Arc::new(RemovedFieldsSlot::default()),
        });
        let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
        let (http, _) = loopback_browser_run_tier(&resolved);
        tiers.served.insert_test_discovered_api_page(
            &http_page,
            Arc::clone(&document),
            http.clone(),
            hand_over,
        );
        tiers.served.insert_test_discovered_api_page(
            &http_page_count,
            document,
            http,
            hand_over_count,
        );

        let served_link_loc =
            FrameLocator::new(http_page.clone(), Some("#child")).locator("a.link");
        let served_err = tiers
            .links(&served_link_loc, CRAWL_REQUEST_ENQUEUE_LINKS.name, &work)
            .await
            .expect("served page is open")
            .expect_err("HTTP-tier links must refuse frame locators");
        match served_err {
            super::super::LinksUnread::Page(call_err) => {
                assert_eq!(call_err.code(), "invalid_params");
            }
            super::super::LinksUnread::Selector(other) => {
                panic!("expected invalid_params CallError, got Selector({other})");
            }
        }

        // Control: plain `#shared` matches in the main document on the HTTP tier.
        let plain_wait = LocatorWaitForParams {
            locator: Locator::new(http_page.clone(), "#shared"),
            state: Some(ElementState::Attached),
            timeout: None,
        };
        let served_page = tiers.served_page(&http_page).expect("served page open");
        super::super::calls::locator_wait_for(&tiers.served, &http_page, Arc::clone(&served_page), &plain_wait)
            .await
            .expect("plain #shared matches in the main HTML document");

        // Frame-scoped `#shared` must NOT match main HTML; it escalates/refuses via `tiers.unserved`.
        let wait_params = LocatorWaitForParams {
            locator: FrameLocator::new(http_page.clone(), Some("#child")).locator("#shared"),
            state: Some(ElementState::Attached),
            timeout: None,
        };
        let wait_err = super::super::calls::locator_wait_for(&tiers.served, &http_page, served_page, &wait_params)
            .await
            .expect_err("HTTP-tier locator.wait_for must not match main document for frame locator");
        assert_ne!(wait_err.code(), "invalid_params");

        let count_params = WaitForCountParams {
            locator: FrameLocator::new(http_page_count.clone(), Some("#child")).locator("#shared"),
            count: Count {
                min: Some(1),
                max: None,
            },
            timeout: None,
        };
        let served_page_count = tiers
            .served_page(&http_page_count)
            .expect("second served page open");
        let count_err = super::super::calls::locator_wait_for_count(
            &tiers.served,
            &http_page_count,
            served_page_count,
            &count_params,
        )
        .await
        .expect_err(
            "HTTP-tier locator.wait_for_count must not match main document for frame locator",
        );
        assert_ne!(count_err.code(), "invalid_params");

        live.finish().await;
    });
}

/// Non-document responses on both the HTTP document tier and a browser-held
/// `NotDocument` page refuse `page.locate_text`, `page.suggest_related`, and
/// `page.read` immediately with `response_not_document` and zero escalation
/// (Spec #4756 / ADR 0119).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives in-memory FetchTiers + goodfetch-page RPC check"
)]
#[tokio::test]
async fn not_document_refuses_locate_text_suggest_related_and_read_with_zero_escalation() {
    use bytes::Bytes;
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::page::PageId;
    use serde_json::json;
    use url::Url;

    use crate::choice::TierChoice;
    use crate::content_types::ContentTypes;
    use crate::untouched::{UntouchedDemand, UntouchedReaders};

    let hits = Arc::new(crate::sync::Mutex::new(Vec::new()));
    let transport: Arc<dyn crate::driver::Transport> = Arc::new(RouteTransport {
        routes: scripted_fetch_routes(),
        hits,
    });
    let tiers = super::super::FetchTiers::serving(transport);
    let mut live = LiveRun::start_with_pages(tiers.clone()).await;

    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    let http = tiers
        .built(&live.browser, &live.context, &resolved, None)
        .await
        .expect("build HttpTier");
    let (of_run, second_copies) = test_run_hand_over(&live);
    let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
        released: crate::sync::Mutex::new(false),
    });
    let base = test_hand_over(&of_run, &second_copies, "req-json", 1, lease);
    let work = of_run.run.identity.metrics().counted_work();
    let ho = hand_over_with(&base, |inputs| {
        inputs.untouched = Arc::new(UntouchedReaders::of(UntouchedDemand::default(), work));
        inputs.content_types = ContentTypes::of(&json!(["application/json"])).unwrap();
    });
    let guard = tiers.attempt_pages(Arc::clone(&ho));

    // 1. Served non-document page (`application/json`, unforced `auto` tier).
    let choice_auto = TierChoice {
        tier: FetchTier::Http,
        forced: None,
    };
    let json_page = tiers
        .serve_saved(
            &http,
            &live.browser,
            &choice_auto,
            &ho,
            super::super::SavedResponse {
                url: Url::parse("http://shop.test/data.json").unwrap(),
                status: 200,
                headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
                body: Bytes::from_static(br#"{"price": 19.99}"#),
                origin: None,
            },
        )
        .await
        .expect("serve_saved json");

    let locate_err = send_rpc_raw(
        &mut live.writer,
        &mut live.lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "page.locate_text",
            "params": {
                "page_id": json_page.0,
                "query": { "kind": "literal", "needle": "19.99" }
            }
        }),
    )
    .await;
    assert_eq!(
        locate_err["error"]["data"]["code"], "response_not_document",
        "{locate_err}"
    );
    assert_eq!(
        locate_err["error"]["data"]["content_type"],
        "application/json"
    );
    assert_eq!(locate_err["error"]["data"]["call"], "page.locate_text");

    let suggest_err = send_rpc_raw(
        &mut live.writer,
        &mut live.lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "page.suggest_related",
            "params": {
                "page_id": json_page.0,
                "example": {
                    "revision": "rev-1",
                    "locator": { "kind": "selector", "selector": "span.price" }
                }
            }
        }),
    )
    .await;
    assert_eq!(
        suggest_err["error"]["data"]["code"], "response_not_document",
        "{suggest_err}"
    );
    assert_eq!(
        suggest_err["error"]["data"]["content_type"],
        "application/json"
    );
    assert_eq!(suggest_err["error"]["data"]["call"], "page.suggest_related");

    let read_err = send_rpc_raw(
        &mut live.writer,
        &mut live.lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "page.read",
            "params": {
                "page_id": json_page.0,
                "fields": {
                    "title": { "locator": { "kind": "css", "selector": "h1" } }
                }
            }
        }),
    )
    .await;
    assert_eq!(
        read_err["error"]["data"]["code"], "response_not_document",
        "{read_err}"
    );
    assert_eq!(read_err["error"]["data"]["call"], "page.read");
    assert_eq!(
        tiers
            .served
            .served_page(&json_page)
            .expect("served json page")
            .escalated(),
        None,
        "response_not_document must never escalate"
    );

    // 2. Browser-held `NotDocument` (`application/octet-stream`) refuses both too.
    let bin_page = PageId("browser-bin-4756".to_owned());
    tiers.served.learn_browser_not_document(
        &ho,
        &bin_page,
        super::super::served::NotDocument::new(
            "application/octet-stream".to_owned(),
            None,
            "req-bin-4756".to_owned(),
            Bytes::from_static(b"\x00\x01\x02"),
            None,
            Arc::clone(&live.browser),
            None,
        ),
    );
    let bin_locate = send_rpc_raw(
        &mut live.writer,
        &mut live.lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "page.locate_text",
            "params": {
                "page_id": bin_page.0,
                "query": { "kind": "literal", "needle": "x" }
            }
        }),
    )
    .await;
    assert_eq!(
        bin_locate["error"]["data"]["code"], "response_not_document",
        "{bin_locate}"
    );
    assert_eq!(
        bin_locate["error"]["data"]["content_type"],
        "application/octet-stream"
    );

    let bin_suggest = send_rpc_raw(
        &mut live.writer,
        &mut live.lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "page.suggest_related",
            "params": {
                "page_id": bin_page.0,
                "example": {
                    "revision": "rev-1",
                    "locator": { "kind": "element", "element_index": 0 }
                }
            }
        }),
    )
    .await;
    assert_eq!(
        bin_suggest["error"]["data"]["code"], "response_not_document",
        "{bin_suggest}"
    );
    assert_eq!(
        bin_suggest["error"]["data"]["content_type"],
        "application/octet-stream"
    );

    drop(guard);
    live.finish().await;
}

/// HTTP document-tier matrix (`#2402` + Spec `#4756`): 1-field and 20-field
/// `page.read` (including repeated cards keeping a partial row intact, XPath,
/// attributes, regex captures, transforms, fallbacks, and an absent field),
/// `page.formats` (`tables.expand_grid` on a malformed table with both an
/// overlap and a hole), `page.locate_text`, and `page.suggest_related` all
/// execute on the HTTP tier with zero escalation and zero extra parses after
/// `KeptTree` creation.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives in-memory FetchTiers + goodfetch-page RPC matrix"
)]
#[tokio::test]
async fn http_tier_one_and_twenty_field_matrix_with_cards_malformed_table_and_selectors_zero_escalation()
 {
    use bytes::Bytes;
    use goodfetch_counted_work::Row;
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::page::PageFormats;
    use goodfetch_protocol::page::read::{PageRead, UnreadReason};
    use goodfetch_protocol::page::selectors::{
        LocateTextResult, MatchSelector, SuggestRelatedResult,
    };
    use goodfetch_protocol::page::tables::{TableAnomaly, TableGridOutcome, TableGridSlot};
    use serde_json::json;
    use url::Url;

    use crate::choice::TierChoice;
    use crate::content_types::ContentTypes;
    use crate::untouched::{UntouchedDemand, UntouchedReaders};

    const MATRIX_HTML: &str = r#"<!doctype html>
<html>
<head>
  <title>Catalog Matrix</title>
  <meta name="description" content="European hardware catalog">
  <link rel="canonical" href="/hardware/matrix">
</head>
<body>
  <header>
    <h1 class="page-title">European Hardware Matrix</h1>
    <span class="sku" data-sku="HW-9000">SKU: HW-9000</span>
    <span class="brand">NordicNet</span>
    <span class="category">Networking</span>
    <data class="unit-price" value="149.50">$149.50</data>
    <span class="currency">EUR</span>
    <time class="updated" datetime="2026-11-15">November 15, 2026</time>
    <span class="stock" data-qty="42">In stock (42)</span>
    <span class="rating">4.8 / 5</span>
    <span class="warranty">24 months</span>
    <span class="origin">Finland</span>
    <span class="weight">320 g</span>
    <a class="spec-sheet" href="/docs/hw-9000.pdf">Datasheet</a>
    <img class="hero" src="/img/hw-9000.png" alt="Hardware hero">
    <span class="fallback-only">Fallback Value</span>
    <ul class="tags"><li>fiber</li><li>poe</li><li>rack</li></ul>
  </header>
  <main>
    <section id="catalog">
      <article class="card" data-sku="sku-1">
        <h2 class="title">Alpha Router</h2>
        <span class="price">$19.99</span>
        <span class="badge">New</span>
      </article>
      <article class="card" data-sku="sku-2">
        <h2 class="title">Beta Switch</h2>
        <span class="price">$29.50</span>
      </article>
      <article class="card" data-sku="sku-3">
        <h2 class="title">Gamma Hub</h2>
        <span class="price">$42.00</span>
        <span class="badge">Sale</span>
      </article>
    </section>
    <table id="malformed">
      <thead><tr><th colspan="2">Spec</th><th>Value</th></tr></thead>
      <tbody>
        <tr><td>A</td><td rowspan="2">B</td><td>C</td></tr>
        <tr><td colspan="2">D</td></tr>
        <tr><td>E</td></tr>
      </tbody>
    </table>
  </main>
  <footer id="site-footer">
    <span class="price">$0.00 promo</span>
  </footer>
</body>
</html>"#;

    let hits = Arc::new(crate::sync::Mutex::new(Vec::new()));
    let transport: Arc<dyn crate::driver::Transport> = Arc::new(RouteTransport {
        routes: scripted_fetch_routes(),
        hits,
    });
    let tiers = super::super::FetchTiers::serving(transport);
    let mut live = LiveRun::start_with_pages(tiers.clone()).await;

    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    let http = tiers
        .built(&live.browser, &live.context, &resolved, None)
        .await
        .expect("build HttpTier");
    let (of_run, second_copies) = test_run_hand_over(&live);
    let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
        released: crate::sync::Mutex::new(false),
    });
    let base = test_hand_over(&of_run, &second_copies, "req-matrix", 1, lease);
    let work = of_run.run.identity.metrics().counted_work().clone();
    let ho = hand_over_with(&base, |inputs| {
        inputs.untouched = Arc::new(UntouchedReaders::of(
            UntouchedDemand {
                signs: true,
                keeps: true,
                ..UntouchedDemand::default()
            },
            &work,
        ));
        inputs.content_types = ContentTypes::default();
    });
    let guard = tiers.attempt_pages(Arc::clone(&ho));

    let choice_auto = TierChoice {
        tier: FetchTier::Http,
        forced: None,
    };
    let page = tiers
        .serve_saved(
            &http,
            &live.browser,
            &choice_auto,
            &ho,
            super::super::SavedResponse {
                url: Url::parse("http://shop.test/hardware/matrix").unwrap(),
                status: 200,
                headers: vec![(
                    "Content-Type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                )],
                body: Bytes::from_static(MATRIX_HTML.as_bytes()),
                origin: None,
            },
        )
        .await
        .expect("serve_saved matrix");

    let parses_after_serve = work.read(Row::PageParses);

    // 1. 1-field `page.read`
    let one_field_reply = send_rpc_raw(
        &mut live.writer,
        &mut live.lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "page.read",
            "params": {
                "page_id": page.0,
                "fields": {
                    "title": { "locator": { "kind": "css", "selector": "h1.page-title" } }
                }
            }
        }),
    )
    .await;
    assert!(one_field_reply.get("result").is_some(), "{one_field_reply}");
    let one_read: PageRead = serde_json::from_value(one_field_reply["result"].clone()).unwrap();
    assert_eq!(one_read.values["title"], json!("European Hardware Matrix"));
    assert_eq!(one_read.unread, []);

    // 2. 20-field `page.read` matrix including repeated cards with intact partial row
    let twenty_fields = json!({
        "f01_title": { "locator": { "kind": "css", "selector": "h1.page-title" } },
        "f02_meta_desc": { "locator": { "kind": "css", "selector": "meta[name='description']" }, "attribute": "content" },
        "f03_canonical": { "locator": { "kind": "css", "selector": "link[rel='canonical']" }, "attribute": "href" },
        "f04_sku_attr": { "locator": { "kind": "css", "selector": ".sku" }, "attribute": "data-sku" },
        "f05_sku_regex": { "locator": { "kind": "css", "selector": ".sku" }, "match": { "pattern": "HW-([0-9]+)", "group": 1 } },
        "f06_brand_xpath": { "locator": { "kind": "xpath", "selector": "//span[@class='brand']" } },
        "f07_category": { "locator": { "kind": "css", "selector": ".category" } },
        "f08_price_num": { "locator": { "kind": "css", "selector": "data.unit-price" }, "transform": { "kind": "number", "locale": "en-US" } },
        "f09_currency": { "locator": { "kind": "css", "selector": ".currency" } },
        "f10_updated_date": { "locator": { "kind": "css", "selector": "time.updated" }, "transform": { "kind": "date", "locale": "en-US" } },
        "f11_stock_qty": { "locator": { "kind": "css", "selector": ".stock" }, "attribute": "data-qty", "transform": { "kind": "number", "locale": "en-US" } },
        "f12_rating": { "locator": { "kind": "css", "selector": ".rating" }, "match": { "pattern": "([0-9]+\\.[0-9]+)", "group": 1 } },
        "f13_warranty": { "locator": { "kind": "css", "selector": ".warranty" } },
        "f14_origin": { "locator": { "kind": "css", "selector": ".origin" } },
        "f15_weight": { "locator": { "kind": "css", "selector": ".weight" } },
        "f16_datasheet": { "locator": { "kind": "css", "selector": "a.spec-sheet" }, "attribute": "href" },
        "f17_hero_img": { "locator": { "kind": "css", "selector": "img.hero" }, "attribute": "src" },
        "f18_fallback": {
            "locator": { "kind": "css", "selector": ".does-not-exist" },
            "fallbacks": [{ "kind": "css", "selector": ".fallback-only" }]
        },
        "f19_tags": { "list": { "locator": { "kind": "css", "selector": "ul.tags > li" } } },
        "f20_cards": {
            "rows": { "kind": "css", "selector": "#catalog > article.card" },
            "fields": {
                "title": { "locator": { "kind": "css", "selector": ".title" } },
                "price": { "locator": { "kind": "css", "selector": ".price" } },
                "badge": { "locator": { "kind": "css", "selector": ".badge" } }
            }
        }
    });
    assert_eq!(twenty_fields.as_object().unwrap().len(), 20);

    let twenty_reply = send_rpc_raw(
        &mut live.writer,
        &mut live.lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "page.read",
            "params": {
                "page_id": page.0,
                "fields": twenty_fields
            }
        }),
    )
    .await;
    assert!(twenty_reply.get("result").is_some(), "{twenty_reply}");
    let twenty_read: PageRead = serde_json::from_value(twenty_reply["result"].clone()).unwrap();
    assert_eq!(twenty_read.values.len(), 20);
    assert_eq!(
        twenty_read.values["f01_title"],
        json!("European Hardware Matrix")
    );
    assert_eq!(
        twenty_read.values["f02_meta_desc"],
        json!("European hardware catalog")
    );
    assert_eq!(
        twenty_read.values["f03_canonical"],
        json!("http://shop.test/hardware/matrix")
    );
    assert_eq!(twenty_read.values["f04_sku_attr"], json!("HW-9000"));
    assert_eq!(twenty_read.values["f05_sku_regex"], json!("9000"));
    assert_eq!(twenty_read.values["f06_brand_xpath"], json!("NordicNet"));
    assert_eq!(twenty_read.values["f08_price_num"], json!(149.5));
    assert_eq!(twenty_read.values["f10_updated_date"], json!("2026-11-15"));
    assert_eq!(twenty_read.values["f11_stock_qty"], json!(42));
    assert_eq!(twenty_read.values["f12_rating"], json!("4.8"));
    assert_eq!(
        twenty_read.values["f16_datasheet"],
        json!("http://shop.test/docs/hw-9000.pdf")
    );
    assert_eq!(
        twenty_read.values["f17_hero_img"],
        json!("http://shop.test/img/hw-9000.png")
    );
    assert_eq!(twenty_read.values["f18_fallback"], json!("Fallback Value"));
    assert_eq!(
        twenty_read.values["f19_tags"],
        json!(["fiber", "poe", "rack"])
    );
    // Partial row (card 2 lacking `.badge`) stays intact with its other fields read.
    assert_eq!(
        twenty_read.values["f20_cards"],
        json!([
            { "title": "Alpha Router", "price": "$19.99", "badge": "New" },
            { "title": "Beta Switch", "price": "$29.50", "badge": null },
            { "title": "Gamma Hub", "price": "$42.00", "badge": "Sale" }
        ])
    );
    assert!(
        twenty_read
            .unread
            .iter()
            .any(|u| u.field.contains("badge") && u.reason == UnreadReason::NoElement),
        "partial row missing badge must be recorded in unread: {:?}",
        twenty_read.unread
    );

    // 3. `page.formats` with `tables.expand_grid` on malformed table (0 escalation).
    let formats_reply = send_rpc_raw(
        &mut live.writer,
        &mut live.lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "page.formats",
            "params": {
                "page_id": page.0,
                "formats": { "tables": { "expand_grid": true } }
            }
        }),
    )
    .await;
    assert!(formats_reply.get("result").is_some(), "{formats_reply}");
    let formats: PageFormats = serde_json::from_value(formats_reply["result"].clone()).unwrap();
    let tables = formats.tables.expect("tables present");
    assert_eq!(tables.len(), 1);
    let Some(TableGridOutcome::Expanded { grid }) = &tables[0].grid else {
        panic!("expected expanded malformed table grid");
    };
    assert!(
        grid.anomalies
            .iter()
            .any(|a| matches!(a, TableAnomaly::Overlap { .. })),
        "malformed table must surface overlap anomaly: {:?}",
        grid.anomalies
    );
    assert!(
        grid.rows.iter().flatten().any(|slot| matches!(
            slot,
            TableGridSlot::Occupied { overlapping_cells, .. } if !overlapping_cells.is_empty()
        )),
        "malformed table grid slot must record overlapping_cells: {:?}",
        grid.rows
    );
    assert!(
        grid.anomalies
            .iter()
            .any(|a| matches!(a, TableAnomaly::Hole { .. })),
        "malformed table must surface hole anomaly: {:?}",
        grid.anomalies
    );

    // 4. `page.locate_text` + `page.suggest_related` on HTTP tier (0 escalation, 0 extra parses).
    let locate_reply = send_rpc_raw(
        &mut live.writer,
        &mut live.lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 23,
            "method": "page.locate_text",
            "params": {
                "page_id": page.0,
                "query": { "kind": "literal", "needle": "$19.99" },
                "scope": "#catalog"
            }
        }),
    )
    .await;
    assert!(locate_reply.get("result").is_some(), "{locate_reply}");
    let located: LocateTextResult = serde_json::from_value(locate_reply["result"].clone()).unwrap();
    let MatchSelector::Unique { selector } = &located.matches[0].selector else {
        panic!("expected unique selector");
    };

    let suggest_reply = send_rpc_raw(
        &mut live.writer,
        &mut live.lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 24,
            "method": "page.suggest_related",
            "params": {
                "page_id": page.0,
                "example": {
                    "revision": located.revision,
                    "locator": { "kind": "selector", "selector": selector }
                },
                "subtree_scope": "#catalog"
            }
        }),
    )
    .await;
    assert!(suggest_reply.get("result").is_some(), "{suggest_reply}");
    let suggested: SuggestRelatedResult =
        serde_json::from_value(suggest_reply["result"].clone()).unwrap();
    assert_ne!(suggested.suggestions.len(), 0);
    let member_texts: Vec<&str> = suggested.suggestions[0]
        .members
        .iter()
        .map(|m| m.text.as_str())
        .collect();
    assert_eq!(member_texts, vec!["$19.99", "$29.50", "$42.00"]);

    // Verify zero escalation and zero extra HTML parses across all 5 HTTP-tier reads!
    assert_eq!(
        tiers
            .served
            .served_page(&page)
            .expect("served page")
            .escalated(),
        None,
        "HTTP-tier page.read + expanded grid + locate_text + suggest_related must cause 0 escalation"
    );
    assert_eq!(
        work.read(Row::PageParses),
        parses_after_serve,
        "KeptTree must serve all 5 reads with 0 extra HTML parses"
    );

    drop(guard);
    live.finish().await;
}

#[derive(Clone, Copy)]
enum NonPdfPreParseRefusal {
    Passages,
    Resolve,
    Selection,
}

/// Non-PDF built-in documents on `SelectedBuiltinDoc` refuse `passages`,
/// `resolve`, and `selection` before parsing (zero `PageDocumentParses` and
/// zero `PageAnalysisHandoffs`) (`#5152`, `#5160`).
#[rstest::rstest]
#[case::passages(NonPdfPreParseRefusal::Passages)]
#[case::resolve(NonPdfPreParseRefusal::Resolve)]
#[case::selection(NonPdfPreParseRefusal::Selection)]
fn selected_non_pdf_builtin_doc_refuses_passages_resolve_and_selection_pre_parse(
    #[case] refusal: NonPdfPreParseRefusal,
) {
    use goodfetch_counted_work::Row;
    use goodfetch_protocol::page::passages::{PassageRef, PassageSelection, RangeUnit};
    use goodfetch_protocol::page::{Asked, FormatsRequest};

    let (req, resolve, selection) = match refusal {
        NonPdfPreParseRefusal::Passages => (
            FormatsRequest {
                passages: Some(Asked),
                ..FormatsRequest::default()
            },
            None,
            None,
        ),
        NonPdfPreParseRefusal::Resolve => (
            FormatsRequest::default(),
            Some(PassageRef {
                source_sha256: "0".repeat(64),
                extraction: "pdf_reader@1|full|full|rules:1|clean:none".to_owned(),
                start: 0,
                end: 5,
                unit: RangeUnit::Utf8Bytes,
                page: None,
                excerpt: None,
            }),
            None,
        ),
        NonPdfPreParseRefusal::Selection => (
            FormatsRequest::default(),
            None,
            Some(PassageSelection {
                query: Some("guide".to_owned()),
                rank: None,
                max_tokens: Some(32),
                token_count: None,
                numbered_links: false,
            }),
        ),
    };

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let md_bytes = bytes::Bytes::from_static(
            b"# Notes\n\nRead [Guide](https://example.test/guide) and [API](https://example.test/api).\n",
        );
        let selected = super::super::selected_doc::SelectedBuiltinDoc::new(
            "text/markdown".to_owned(),
            "https://docs.test/notes.md".to_owned(),
            Some("utf-8".to_owned()),
            None,
            md_bytes,
            Arc::clone(&live.browser),
        );
        let work = live.browser.identity.metrics().counted_work().clone();

        let err = selected
            .formats_with_options(req, resolve, selection)
            .await
            .expect_err("passages/resolve/selection must be refused on non-PDF");
        assert_eq!(err.code(), "convert_format_unsupported");
        assert_eq!(
            err.details()
                .and_then(|d| d.get("reason"))
                .and_then(|v| v.as_str()),
            Some("incompatible_formats")
        );
        assert_eq!(work.read(Row::PageDocumentParses), 0);
        assert_eq!(work.read(Row::PageAnalysisHandoffs), 0);
        assert_eq!(work.read(Row::HandlerAnalysisHandoffs), 0);

        live.finish().await;
    });
}

/// Non-PDF built-in documents on `SelectedBuiltinDoc` offload cold parse +
/// projection in one `owner().analysis` handoff, serve warm plain reads
/// synchronously with zero extra handoff, and offload warm
/// `numbered_links: true` reads onto `owner().handler_analysis` (`#5152`,
/// `#5160`).
#[test]
fn selected_non_pdf_builtin_doc_offloads_analysis_and_numbered_links() {
    use goodfetch_counted_work::Row;
    use goodfetch_protocol::page::{
        Asked, FormatsRequest, MarkdownContent, MarkdownFormat, MarkdownOptions,
    };

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let md_bytes = bytes::Bytes::from_static(
            b"# Notes\n\nRead [Guide](https://example.test/guide) and [API](https://example.test/api).\n",
        );
        let selected = super::super::selected_doc::SelectedBuiltinDoc::new(
            "text/markdown".to_owned(),
            "https://docs.test/notes.md".to_owned(),
            Some("utf-8".to_owned()),
            None,
            md_bytes,
            Arc::clone(&live.browser),
        );
        let work = live.browser.identity.metrics().counted_work().clone();

        // 1. Cold-cache plain read: single `analysis` handoff parses AND projects unnumbered Markdown.
        let cold = selected
            .clone()
            .formats_with_options(
                FormatsRequest {
                    markdown: Some(MarkdownFormat::Asked(Asked)),
                    ..FormatsRequest::default()
                },
                None,
                None,
            )
            .await
            .expect("cold plain read succeeds");
        let cold_md = cold.markdown.as_deref().unwrap_or_default();
        assert!(cold_md.contains("[Guide](https://example.test/guide)"), "{cold_md}");
        assert!(!cold_md.contains("[1]: https://example.test/guide"), "{cold_md}");
        assert_eq!(work.read(Row::PageDocumentParses), 1);
        assert_eq!(work.read(Row::PageAnalysisHandoffs), 1);
        assert_eq!(work.read(Row::HandlerAnalysisHandoffs), 0);

        // 2. Warm-cache plain read stays synchronous with zero extra handoff.
        let warm_plain = selected
            .clone()
            .formats_with_options(
                FormatsRequest {
                    text: Some(Asked),
                    markdown: Some(MarkdownFormat::Asked(Asked)),
                    ..FormatsRequest::default()
                },
                None,
                None,
            )
            .await
            .expect("warm plain read succeeds");
        assert!(warm_plain.text.as_deref().unwrap_or_default().contains("Guide"));
        assert_eq!(work.read(Row::PageDocumentParses), 1);
        assert_eq!(work.read(Row::PageAnalysisHandoffs), 1);
        assert_eq!(work.read(Row::HandlerAnalysisHandoffs), 0);

        // 3. Warm-cache `numbered_links: true` offloads onto `handler_analysis` without re-parsing.
        let numbered = selected
            .clone()
            .formats_with_options(
                FormatsRequest {
                    markdown: Some(MarkdownFormat::Options(MarkdownOptions {
                        content: MarkdownContent::Full,
                        numbered_links: true,
                    })),
                    ..FormatsRequest::default()
                },
                None,
                None,
            )
            .await
            .expect("warm numbered_links succeeds");
        let numbered_md = numbered.markdown.as_deref().unwrap_or_default();
        assert!(
            numbered_md.contains("[1]: https://example.test/guide"),
            "{numbered_md}"
        );
        assert!(
            numbered_md.contains("[2]: https://example.test/api"),
            "{numbered_md}"
        );
        assert_eq!(work.read(Row::PageDocumentParses), 1);
        assert_eq!(work.read(Row::PageAnalysisHandoffs), 1);
        assert_eq!(work.read(Row::HandlerAnalysisHandoffs), 1);

        live.finish().await;
    });
}

/// `SelectedPluginDoc` preserves zero `PageDocumentParses` and zero
/// `PageFileOpens` on the crawl Plugin path: built-in content types with no
/// configured Plugins skip Plugin resolution completely, and an unmatched
/// custom content type resolves without parsing or counting page file opens
/// (`#4860`, `#5160`).
#[test]
fn selected_plugin_doc_counts_zero_document_parses_and_zero_file_opens() {
    use goodfetch_counted_work::Row;
    use goodfetch_protocol::page::{Asked, FormatsRequest, MarkdownFormat};

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let work = live.browser.identity.metrics().counted_work().clone();
        let body = bytes::Bytes::from_static(b"CUSTOM-BYTES-5160");

        // Built-in document type with no configured Plugins skips SelectedPluginDoc completely.
        let pdf_types = crate::content_types::ContentTypes::of(&serde_json::json!([
            "application/pdf",
            "application/x-custom"
        ]))
        .unwrap();
        assert!(
            super::super::plugin_doc::SelectedPluginDoc::maybe_new(
                "application/pdf",
                &pdf_types,
                "https://docs.test/report.pdf",
                &body,
                &live.browser,
            )
            .is_none(),
            "built-in content type with no configured Plugins must skip SelectedPluginDoc"
        );

        // Selected custom type exercises SelectedPluginDoc::try_formats with zero parses & zero F1 file opens.
        let plugin_doc = super::super::plugin_doc::SelectedPluginDoc::maybe_new(
            "application/x-custom",
            &pdf_types,
            "https://docs.test/item.custom",
            &body,
            &live.browser,
        )
        .expect("explicitly selected custom MIME type constructs SelectedPluginDoc");
        let result = plugin_doc
            .try_formats(
                &FormatsRequest {
                    markdown: Some(MarkdownFormat::Asked(Asked)),
                    ..FormatsRequest::default()
                },
                None,
                None,
            )
            .await
            .expect("unmatched custom type returns Ok(None)");
        assert!(result.is_none());
        assert_eq!(work.read(Row::PageDocumentParses), 0);
        assert_eq!(work.read(Row::PageParses), 0);
        assert_eq!(work.read(Row::PageFileOpens), 0);

        live.finish().await;
    });
}
