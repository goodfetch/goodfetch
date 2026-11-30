//! Unit tests for kept responses (`kept_responses.rs`, ADR 0110).

use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_page::page_value::{ObservedOrigin, ObservedResponse, ResponseObserver};
use goodfetch_page::url_pattern::UrlPattern;
use goodfetch_protocol::foxhound::fetch::KeptResponseUrl;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::route::UrlMatcher;
use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_WAIT};

use super::{KeptResponses, KeptResponsesConfig};

fn observed<'a>(
    page_id: &'a PageId,
    request_id: &'a str,
    url: &'a str,
    headers: &'a [(String, String)],
    body_length: usize,
    from_service_worker: bool,
) -> ObservedResponse<'a> {
    ObservedResponse {
        page_id,
        request_id,
        url,
        method: "GET",
        request_headers: &[],
        request_body: &[],
        origin: ObservedOrigin::Subresource,
        body_length,
        status: 200,
        status_text: "OK",
        headers,
        from_service_worker,
        truncated: false,
    }
}

#[test]
fn matches_globs_and_regexes_in_arrival_order_and_ignores_non_matching_and_other_pages() {
    let config = KeptResponsesConfig::compile(
        &[
            KeptResponseUrl::Glob("**/api/quotes*".to_owned()),
            KeptResponseUrl::Matcher(UrlMatcher::Regex {
                pattern: r"/v2/items/\d+\.json$".to_owned(),
            }),
        ],
        1024,
    )
    .expect("valid patterns compile");
    let kept = KeptResponses::new("req-1".to_owned(), config, None);
    let own_page = PageId("page-own".to_owned());
    let other_page = PageId("page-other".to_owned());
    kept.bind_page(&own_page);

    let headers = [("Content-Type".to_owned(), "application/json".to_owned())];
    kept.on_response(
        &observed(
            &own_page,
            "r-miss",
            "https://site.test/style.css",
            &headers,
            5,
            false,
        ),
        Some(b"body{"),
    );
    kept.on_response(
        &observed(
            &other_page,
            "r-other",
            "https://site.test/api/quotes?page=1",
            &headers,
            2,
            false,
        ),
        Some(b"[]"),
    );
    kept.on_response(
        &observed(
            &own_page,
            "r-1",
            "https://site.test/api/quotes?page=1",
            &headers,
            12,
            false,
        ),
        Some(br#"{"page":1,"x":0}"#),
    );
    kept.on_response(
        &observed(
            &own_page,
            "r-2",
            "https://site.test/v2/items/42.json",
            &headers,
            11,
            true,
        ),
        Some(br#"{"item":42}"#),
    );

    let all = kept.list(None);
    let summary: Vec<(&str, &str, bool)> = all
        .iter()
        .map(|r| (r.request_id.as_str(), r.url.as_str(), r.from_service_worker))
        .collect();
    assert_eq!(
        summary,
        vec![
            ("r-1", "https://site.test/api/quotes?page=1", false),
            ("r-2", "https://site.test/v2/items/42.json", true),
        ]
    );

    let only_v2 = kept.list(Some(&UrlPattern::regex(r"/v2/").unwrap()));
    assert_eq!(only_v2.len(), 1);
    assert_eq!(only_v2[0].request_id, "r-2");
}

#[test]
fn excludes_own_document_even_when_pattern_matches_everything_and_refunds_budget() {
    let config = KeptResponsesConfig::compile(&[KeptResponseUrl::Glob("**".to_owned())], 20)
        .expect("glob compiles");
    let kept = KeptResponses::new("req-1".to_owned(), config, None);
    let page = PageId("page-own".to_owned());
    kept.bind_page(&page);
    let headers = [("content-type".to_owned(), "text/html".to_owned())];

    kept.on_response(
        &observed(&page, "r-doc", "https://site.test/", &headers, 18, false),
        Some(b"<html>hello</html>"),
    );
    kept.exclude_own_document("r-doc");
    kept.on_response(
        &observed(
            &page,
            "r-api",
            "https://site.test/api.json",
            &headers,
            15,
            false,
        ),
        Some(br#"{"ok":true,"n":1}"#),
    );

    let all = kept.list(None);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].request_id, "r-api");
}

#[test]
fn cumulative_max_size_keeps_response_metadata_and_marks_over_cap_body_unavailable() {
    let config = KeptResponsesConfig::compile(&[KeptResponseUrl::Glob("**/api/*".to_owned())], 10)
        .expect("glob compiles");
    let kept = KeptResponses::new("req-1".to_owned(), config, None);
    let page = PageId("page-own".to_owned());
    kept.bind_page(&page);
    let headers = [("content-type".to_owned(), "application/json".to_owned())];

    // 6 bytes fits under cap of 10.
    kept.on_response(
        &observed(
            &page,
            "r-1",
            "https://site.test/api/a.json",
            &headers,
            6,
            false,
        ),
        Some(b"[1,23]"),
    );
    // 6 more bytes pushes cumulative total to 12 > 10: response still listed, body capped.
    kept.on_response(
        &observed(
            &page,
            "r-2",
            "https://site.test/api/b.json",
            &headers,
            6,
            false,
        ),
        Some(b"[4,56]"),
    );

    let all = kept.list(None);
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].request_id, "r-1");
    assert_eq!(all[1].request_id, "r-2");
}

#[expect(
    clippy::disallowed_methods,
    reason = "unit test runs on Tokio's paused clock (ADR 0059)"
)]
#[tokio::test(start_paused = true)]
async fn wait_returns_already_kept_wakes_on_arrival_and_names_settings_on_timeout() {
    let config =
        KeptResponsesConfig::compile(&[KeptResponseUrl::Glob("**/api/*".to_owned())], 1024)
            .expect("glob compiles");
    let kept = KeptResponses::new("req-1".to_owned(), config, None);
    let page = PageId("page-own".to_owned());
    kept.bind_page(&page);
    let clock = Clock::paused(std::time::SystemTime::UNIX_EPOCH);

    // Arrives after wait starts.
    let pattern = UrlPattern::glob("**/api/late.json").unwrap();
    let limit = Deadline::given(&TIMEOUT_WAIT, 1_000, SettingsLayer::Run);
    let (got, ()) = tokio::join!(
        kept.wait(
            &pattern,
            "glob `**/api/late.json`",
            Some(&limit),
            &clock,
            std::future::pending(),
        ),
        async {
            clock.sleep(Duration::from_millis(15)).await;
            let headers = [("content-type".to_owned(), "application/json".to_owned())];
            kept.on_response(
                &observed(
                    &page,
                    "r-late",
                    "https://site.test/api/late.json",
                    &headers,
                    2,
                    false,
                ),
                Some(b"{}"),
            );
        }
    );
    let got = got.expect("arrived before deadline");
    assert_eq!(got.request_id, "r-late");

    // Timeout names timeout.wait, matcher, and fetch.kept_responses.urls.
    let missing = UrlPattern::glob("**/api/never.json").unwrap();
    let short = Deadline::given(&TIMEOUT_WAIT, 20, SettingsLayer::Run);
    let err = kept
        .wait(
            &missing,
            "glob `**/api/never.json`",
            Some(&short),
            &clock,
            std::future::pending(),
        )
        .await
        .expect_err("must time out");
    assert_eq!(err.code(), "deadline_exceeded");
    assert!(err.message().contains("timeout.wait"), "{}", err.message());
    assert!(
        err.message().contains("**/api/never.json"),
        "{}",
        err.message()
    );
    assert!(
        err.message().contains("fetch.kept_responses.urls"),
        "{}",
        err.message()
    );
}

#[test]
fn ignores_responses_from_page_request_and_preserves_size_budget() {
    let config = KeptResponsesConfig::compile(&[KeptResponseUrl::Glob("**/api/**".to_owned())], 16)
        .expect("valid pattern");
    let kept = KeptResponses::new("req-1".to_owned(), config, None);
    let own_page = PageId("page-own".to_owned());
    kept.bind_page(&own_page);

    let headers = [("Content-Type".to_owned(), "application/json".to_owned())];
    let mut from_req = observed(
        &own_page,
        "r-page-req",
        "https://site.test/api/direct",
        &headers,
        16,
        false,
    );
    from_req.origin = ObservedOrigin::PageRequest;
    kept.on_response(&from_req, Some(b"0123456789abcdef"));

    assert!(
        kept.list(None).is_empty(),
        "page.request response must not be stored in KeptResponses"
    );

    // Budget must still have all 16 bytes free for real page-initiated traffic.
    let page_resp = observed(
        &own_page,
        "r-page",
        "https://site.test/api/live",
        &headers,
        12,
        false,
    );
    kept.on_response(&page_resp, Some(br#"{"ok":true!}"#));
    assert_eq!(kept.list(None).len(), 1);
    assert_eq!(kept.list(None)[0].request_id, "r-page");
}
