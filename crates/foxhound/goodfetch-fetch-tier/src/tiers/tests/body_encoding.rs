//! Body-handle encoding parity and caching across served documents, handler navigations, `page.request`, `light_browser`, and browser pages.

use std::sync::Arc;

use super::fixtures::*;

/// Every Foxhound Fetch tier `BodyHandle` path (`ServedPage` own body,
/// `BrowserReader` `NotDocument`, and `KeptResponses`) resolves canonical
/// WHATWG `BodyHandle.encoding` (ADR 0119).
/// Covers: `story:11-85`
#[test]
fn fetch_tier_body_handle_encoding_parity() {
    use goodfetch_page::page_value::{
        DocumentReader as _, ObservedResponse, ReadDocument, ResponseObserver as _,
    };
    use goodfetch_protocol::foxhound::crawl::CrawlRequest;
    use goodfetch_protocol::foxhound::fetch::KeptResponseUrl;
    use goodfetch_protocol::foxhound::frontier::HttpMethod;
    use goodfetch_protocol::page::events::RESPONSE_BODY;
    use goodfetch_protocol::page::{BodyHandle, PageId, SessionId};

    const SHIFT_JIS: [u8; 6] = [0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA];

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let tiers = super::super::FetchTiers::new();
        let (of_run, second_copies) = test_run_hand_over(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = hand_over_with(
            &test_hand_over(&of_run, &second_copies, "req-enc", 1, lease),
            |inputs| {
                inputs.content_types =
                    crate::content_types::ContentTypes::of(&serde_json::json!([
                        "text/html",
                        "text/plain"
                    ]))
                    .unwrap();
            },
        );
        let _attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));

        // 1. BrowserReader::record_not_document preserves raw Content-Type header.
        let reader = super::super::reading::BrowserReader::new(
            Arc::clone(&tiers.served),
            Arc::clone(&hand_over),
        );
        let not_doc_page = PageId("not-doc-enc-page".to_owned());
        let not_doc_headers = vec![(
            "Content-Type".to_owned(),
            "text/plain; charset=windows-1252".to_owned(),
        )];
        let not_doc_read = ReadDocument {
            page_id: &not_doc_page,
            request_id: "net-not-doc-1",
            own: true,
            url: "https://shop.test/note.txt",
            status: 200,
            headers: &not_doc_headers,
        };
        let _ = reader.read(&not_doc_read, Some(b"hello \xe9"));
        let Some(super::super::served::PageCall::Browser(not_doc_state)) =
            tiers.served.page_call(&not_doc_page, None)
        else {
            panic!("not_document browser state recorded");
        };
        let not_doc = (*not_doc_state)
            .into_call_parts()
            .not_document
            .expect("not_document recorded");
        assert_eq!(not_doc.content_type(), "text/plain");
        let not_doc_store = not_doc.into_store_parts();
        assert_eq!(
            not_doc_store.content_type_header.as_deref(),
            Some("text/plain; charset=windows-1252")
        );
        let not_doc_handle = not_doc_store
            .run
            .files
            .store_body(
                not_doc_store.body,
                goodfetch_engine::run_files::BodyEncodingHint::content_type(
                    not_doc_store.content_type_header.as_deref(),
                ),
            )
            .await
            .expect("store NotDocument body");
        assert_eq!(not_doc_handle.encoding, "windows-1252");

        // 2. KeptResponses preserves Content-Type header (case-insensitively) and resolves lazily.
        let kept_cfg = crate::kept_responses::KeptResponsesConfig::compile(
            &[KeptResponseUrl::Glob("**/api/*".to_owned())],
            1024,
        )
        .unwrap();
        let kept = crate::kept_responses::KeptResponses::new("req-enc".to_owned(), kept_cfg, None);
        let kept_page = PageId("kept-enc-page".to_owned());
        kept.bind_page(&kept_page);
        let kept_headers = [(
            "Content-Type".to_owned(),
            "text/plain; charset=sjis".to_owned(),
        )];
        kept.on_response(
            &ObservedResponse {
                page_id: &kept_page,
                request_id: "r-kept-sjis",
                url: "https://shop.test/api/label",
                method: "GET",
                request_headers: &[],
                request_body: None,
                resource_type: "fetch",
                is_main_frame_document: false,
                from_the_network: true,
                body_length: SHIFT_JIS.len(),
                status: 200,
                status_text: "OK",
                headers: &kept_headers,
                from_service_worker: false,
            },
            Some(&SHIFT_JIS),
        );
        let kept_handle = kept
            .body("r-kept-sjis", &live.browser)
            .expect("kept body future")
            .await
            .expect("store kept body");
        assert_eq!(kept_handle.encoding, "Shift_JIS");

        // 3. ServedPage own body (`calls::body`) resolves from response.encoding / Content-Type.
        let transport: Arc<dyn crate::driver::Transport> =
            Arc::new(struct_shift_jis_transport(&SHIFT_JIS));
        let resolved = goodfetch_engine::settings::resolve(
            &goodfetch_engine::settings::Layers::default(),
            goodfetch_protocol::catalog::Product::Foxhound,
            goodfetch_protocol::catalog::Product::Foxhound,
        )
        .unwrap();
        let (mut http, _) = loopback_browser_run_tier(&resolved);
        http.with_test_transport(transport);
        let choice = crate::choice::TierChoice {
            tier: goodfetch_protocol::foxhound::fetch::FetchTier::Http,
            forced: Some(crate::choice::Forced {
                label: Some("default".to_owned()),
                strict_http: false,
            }),
        };
        let crawl_req = CrawlRequest {
            id: "req-enc".to_owned(),
            url: "http://127.0.0.1/sjis".to_owned(),
            label: "default".to_owned(),
            method: HttpMethod::parse("GET").unwrap(),
            headers: std::collections::BTreeMap::new(),
            body: None,
            payload: None,
            depth: 0,
        };
        let session = SessionId("session-enc".to_owned());
        let requester = crate::redundant::Requester {
            request_id: "req-enc",
            session: &session,
            label: "default",
            domain_key: "127.0.0.1",
            second_copies: &second_copies,
            declares_effect: false,
            paid: false,
        };
        let own_page_id = tiers
            .serve(
                &http,
                &live.browser,
                super::super::ServeRequest {
                    request: &crawl_req,
                    parsed_url: None,
                },
                &requester,
                &choice,
                &hand_over,
            )
            .await
            .expect("serve sjis page");
        let own_page = tiers.served.served_page(&own_page_id).expect("served page");
        let own_req_id = own_page
            .own_response()
            .expect("own response")
            .request_id
            .clone();
        let raw_handle = super::super::calls::body(
            &tiers.served,
            &own_page_id,
            own_page,
            RESPONSE_BODY.name,
            &own_req_id,
        )
        .await
        .expect("calls::body succeeds");
        let own_handle: BodyHandle =
            serde_json::from_str(raw_handle.get()).expect("BodyHandle JSON");
        assert_eq!(own_handle.encoding, "Shift_JIS");

        live.finish().await;
    });
}

/// Served-tier handler navigations (`page.goto`) on untyped/sniffable HTML and
/// `.xhtml` documents pass `opened.encoding_name()` when storing `BodyHandle`
/// so `response.body` caches the real WHATWG encoding instead of `"UTF-8"`
/// (ADR 0119).
/// Covers: `story:11-85`
#[rstest::rstest]
#[case::untyped_html_meta_charset(
    "http://shop.test/doc",
    None,
    b"<!doctype html><html><head><meta charset=\"Shift_JIS\"></head><body><p>\x93\xFA\x96\x7B\x8C\xEA</p></body></html>",
    "Shift_JIS",
    "日本語"
)]
#[case::sniffable_wildcard_html_meta_charset(
    "http://shop.test/sniff",
    Some("*/*"),
    b"<!doctype html><html><head><meta charset=\"Shift_JIS\"></head><body><p>\x93\xFA\x96\x7B\x8C\xEA</p></body></html>",
    "Shift_JIS",
    "日本語"
)]
#[case::untyped_xhtml_xml_declaration(
    "http://shop.test/doc.xhtml",
    None,
    b"<?xml version=\"1.0\" encoding=\"windows-1252\"?><html xmlns=\"http://www.w3.org/1999/xhtml\"><body><p>hello \xe9</p></body></html>",
    "windows-1252",
    "hello é"
)]
fn served_handler_navigation_caches_resolved_document_encoding_for_response_body(
    #[case] target_url: &'static str,
    #[case] content_type: Option<&'static str>,
    #[case] target_body: &'static [u8],
    #[case] expected_encoding: &str,
    #[case] expected_text: &str,
) {
    use goodfetch_protocol::page::{Navigated, PAGE_GOTO};

    goodfetch_test_support::runtime().block_on(async {
        let tiers = super::super::FetchTiers::new();
        let mut live = LiveRun::start_with_tiers(tiers.clone()).await;
        let (of_run, second_copies) = test_run_hand_over_no_preferences(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = test_hand_over(&of_run, &second_copies, "req-enc", 1, lease);
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));

        let transport = scripted_transport([
            (
                "http://shop.test/start",
                Some("text/html; charset=utf-8"),
                b"<!doctype html><html><body>start</body></html>" as &[u8],
            ),
            (target_url, content_type, target_body),
        ]);
        let http = test_http_tier_with_transport(transport);
        let page_id = open_test_served_page(
            &tiers,
            &live,
            &http,
            &second_copies,
            &hand_over,
            "http://shop.test/start",
        )
        .await;

        let nav_json = live
            .call_rpc(
                PAGE_GOTO.name,
                serde_json::json!({
                    "page_id": page_id.0,
                    "url": target_url,
                }),
            )
            .await;
        let navigated: Navigated = serde_json::from_value(nav_json).expect("Navigated JSON");
        let response = navigated.response.expect("navigation returned response");
        assert_eq!(response.encoding.as_deref(), Some(expected_encoding));

        let handle = fetch_response_body_rpc(&mut live, &page_id, &response.request_id).await;
        assert_eq!(handle.encoding, expected_encoding);

        let decoded = decode_stored_body(&handle);
        assert!(
            decoded.contains(expected_text),
            "decoded response.text() `{decoded}` must contain `{expected_text}` without mojibake"
        );
        assert!(
            !decoded.contains('\u{FFFD}'),
            "decoded response.text() `{decoded}` must contain no replacement characters"
        );

        drop(attempt_pages);
        live.finish().await;
    });
}

/// Served-page `page.request` (`calls::request::answered`) resolves and caches
/// canonical WHATWG `BodyHandle.encoding` for `response.body` (ADR 0119).
/// Covers: `story:11-85`
#[test]
fn served_page_request_caches_canonical_body_handle_encoding() {
    use goodfetch_protocol::page::PageResponse;
    use goodfetch_protocol::page::request::PAGE_REQUEST;

    const SHIFT_JIS: &[u8] = &[0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA];

    goodfetch_test_support::runtime().block_on(async {
        let tiers = super::super::FetchTiers::new();
        let mut live = LiveRun::start_with_tiers(tiers.clone()).await;
        let (of_run, second_copies) = test_run_hand_over_no_preferences(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = test_hand_over(&of_run, &second_copies, "req-served-pr", 1, lease);
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));

        let transport = scripted_transport([
            (
                "http://shop.test/start",
                Some("text/html; charset=utf-8"),
                b"<!doctype html><html><body>start</body></html>" as &[u8],
            ),
            (
                "http://shop.test/api/label",
                Some("text/plain; charset=sjis"),
                SHIFT_JIS,
            ),
        ]);
        let http = test_http_tier_with_transport(transport);
        let page_id = open_test_served_page(
            &tiers,
            &live,
            &http,
            &second_copies,
            &hand_over,
            "http://shop.test/start",
        )
        .await;

        let resp_json = live
            .call_rpc(
                PAGE_REQUEST.name,
                serde_json::json!({
                    "page_id": page_id.0,
                    "url": "http://shop.test/api/label",
                }),
            )
            .await;
        let response: PageResponse = serde_json::from_value(resp_json).expect("PageResponse JSON");
        let handle = fetch_response_body_rpc(&mut live, &page_id, &response.request_id).await;
        assert_eq!(handle.encoding, "Shift_JIS");
        assert_eq!(decode_stored_body(&handle), "日本語");

        drop(attempt_pages);
        live.finish().await;
    });
}

/// Live `light_browser` `page.request` (`calls::answer_light`) resolves and
/// caches canonical WHATWG `BodyHandle.encoding` for `response.body` (ADR 0119).
/// Covers: `story:11-85`
#[test]
fn light_browser_page_request_caches_canonical_body_handle_encoding() {
    use goodfetch_protocol::page::request::PAGE_REQUEST;
    use goodfetch_protocol::page::{PageId, PageResponse};

    const SHIFT_JIS: &[u8] = &[0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA];

    goodfetch_test_support::runtime().block_on(async {
        let tiers = super::super::FetchTiers::new();
        let mut live = LiveRun::start_with_tiers(tiers.clone()).await;
        let (of_run, second_copies) = test_run_hand_over_no_preferences(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = test_hand_over(&of_run, &second_copies, "req-light-pr", 1, lease);
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));

        let transport = scripted_transport([(
            "http://shop.test/api/label",
            Some("text/plain; charset=sjis"),
            SHIFT_JIS,
        )]);
        let http = test_http_tier_with_transport(transport);
        let page_id = PageId("light-page-pr".to_owned());
        register_test_light_page(&tiers, &live, &page_id, http, &hand_over).await;

        let resp_json = live
            .call_rpc(
                PAGE_REQUEST.name,
                serde_json::json!({
                    "page_id": page_id.0,
                    "url": "http://shop.test/api/label",
                }),
            )
            .await;
        let response: PageResponse = serde_json::from_value(resp_json).expect("PageResponse JSON");
        let handle = fetch_response_body_rpc(&mut live, &page_id, &response.request_id).await;
        assert_eq!(handle.encoding, "Shift_JIS");
        assert_eq!(decode_stored_body(&handle), "日本語");

        drop(attempt_pages);
        live.finish().await;
    });
}

/// Live `light_browser` `FetchTiers::replace_body` stores canonical WHATWG
/// `BodyHandle.encoding` from its `BodyEncodingHint` and serves it via
/// `response.body` (ADR 0119).
/// Covers: `story:11-85`
#[test]
fn light_browser_replace_body_stores_canonical_body_handle_encoding() {
    use goodfetch_page::page_value::HandlerPages as _;
    use goodfetch_protocol::page::PageId;

    goodfetch_test_support::runtime().block_on(async {
        let reads = Arc::new(crate::sync::Mutex::new(Vec::new()));
        let tiers = super::super::FetchTiers::new();
        tiers.opened(Arc::new(StubBrowserPages::recording_reads(Arc::clone(
            &reads,
        ))));
        let mut live = LiveRun::start_with_tiers(tiers.clone()).await;
        let (of_run, second_copies) = test_run_hand_over_no_preferences(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = test_hand_over(&of_run, &second_copies, "req-light-rb", 1, lease);
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));

        let http = test_http_tier_with_transport(scripted_transport([]));
        let page_id = PageId("light-page-rb".to_owned());
        register_test_light_page(&tiers, &live, &page_id, http, &hand_over).await;

        tiers
            .replace_body(
                &live.browser,
                &page_id,
                Some("req-light-doc"),
                b"<html><body>hello \xe9</body></html>".to_vec(),
                goodfetch_engine::run_files::BodyEncodingHint::new(
                    Some("latin1"),
                    Some("text/html; charset=utf-8"),
                ),
            )
            .await;

        assert_eq!(reads.lock().len(), 1);
        let handle = fetch_response_body_rpc(&mut live, &page_id, "req-light-doc").await;
        assert_eq!(handle.encoding, "windows-1252");
        assert_eq!(
            decode_stored_body(&handle),
            "<html><body>hello é</body></html>"
        );

        drop(attempt_pages);
        live.finish().await;
    });
}

/// `calls::on_browser` `RESPONSE_BODY` dispatch for `NotDocument` browser
/// responses resolves canonical WHATWG `BodyHandle.encoding` from the raw
/// `Content-Type` header (ADR 0119).
/// Covers: `story:11-85`
#[test]
fn browser_not_document_response_body_dispatched_through_on_browser_resolves_encoding() {
    use goodfetch_page::page_value::{DocumentReader as _, ReadDocument};
    use goodfetch_protocol::page::PageId;

    goodfetch_test_support::runtime().block_on(async {
        let tiers = super::super::FetchTiers::new();
        let mut live = LiveRun::start_with_tiers(tiers.clone()).await;
        let (of_run, second_copies) = test_run_hand_over(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = hand_over_with(
            &test_hand_over(&of_run, &second_copies, "req-not-doc-rpc", 1, lease),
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

        let reader = super::super::reading::BrowserReader::new(
            Arc::clone(&tiers.served),
            Arc::clone(&hand_over),
        );
        let page_id = PageId("not-doc-on-browser-page".to_owned());
        let headers = vec![(
            "Content-Type".to_owned(),
            "text/plain; charset=windows-1252".to_owned(),
        )];
        let doc = ReadDocument {
            page_id: &page_id,
            request_id: "net-not-doc-rpc",
            own: true,
            url: "https://shop.test/note.txt",
            status: 200,
            headers: &headers,
        };
        let _ = reader.read(&doc, Some(b"hello \xe9"));

        let handle = fetch_response_body_rpc(&mut live, &page_id, "net-not-doc-rpc").await;
        assert_eq!(handle.encoding, "windows-1252");
        assert_eq!(decode_stored_body(&handle), "hello é");

        drop(attempt_pages);
        live.finish().await;
    });
}

/// `calls::on_browser` `RESPONSE_BODY` dispatch for `ReplacedBody` live
/// browser responses resolves canonical WHATWG `BodyHandle.encoding` from
/// `BodyEncodingHint` (ADR 0119).
/// Covers: `story:11-85`
#[test]
fn browser_replaced_body_dispatched_through_on_browser_resolves_encoding() {
    use goodfetch_page::page_value::HandlerPages as _;
    use goodfetch_protocol::page::PageId;

    goodfetch_test_support::runtime().block_on(async {
        let reads = Arc::new(crate::sync::Mutex::new(Vec::new()));
        let tiers = super::super::FetchTiers::new();
        tiers.opened(Arc::new(StubBrowserPages::recording_reads(Arc::clone(
            &reads,
        ))));
        let mut live = LiveRun::start_with_tiers(tiers.clone()).await;

        let page_id = PageId("replaced-on-browser-page".to_owned());
        tiers
            .replace_body(
                &live.browser,
                &page_id,
                Some("req-replaced-rpc"),
                b"<html><body>\x93\xFA\x96\x7B\x8C\xEA</body></html>".to_vec(),
                goodfetch_engine::run_files::BodyEncodingHint::new(
                    Some("sjis"),
                    Some("text/html; charset=utf-8"),
                ),
            )
            .await;

        assert_eq!(reads.lock().len(), 1);
        let handle = fetch_response_body_rpc(&mut live, &page_id, "req-replaced-rpc").await;
        assert_eq!(handle.encoding, "Shift_JIS");
        assert_eq!(
            decode_stored_body(&handle),
            "<html><body>日本語</body></html>"
        );

        live.finish().await;
    });
}
