use std::cell::Cell;
use std::time::Duration;

use goodfetch_cdp::generated::page;
use goodfetch_cdp::{RawEvent, SessionId};
use goodfetch_engine::net_error::NetError;
use goodfetch_protocol::page::WaitUntil;
use goodfetch_test_support::runtime;
use serde_json::{Value, json};

use super::{Arrived, Ended, Expected, Followed, Navigation, RequestedEnd};
use crate::cdp::driver::page_reader::PageReader;
use crate::cdp::driver::replay::{self, SESSION};

/// The page's main frame.
const FRAME: &str = "main";

#[expect(
    clippy::needless_pass_by_value,
    reason = "each caller builds the params in place with `json!`"
)]
fn event(method: &str, params: Value) -> RawEvent {
    RawEvent::new(method, &params)
}

fn stopped() -> RawEvent {
    event("Page.frameStoppedLoading", json!({ "frameId": FRAME }))
}

fn requested() -> RawEvent {
    event(
        "Page.frameRequestedNavigation",
        json!({
            "frameId": FRAME,
            "reason": "anchorClick",
            "url": "https://site.test/b",
            "disposition": "currentTab",
        }),
    )
}

fn started() -> RawEvent {
    event(
        "Page.frameStartedNavigating",
        json!({
            "frameId": FRAME,
            "url": "https://site.test/b",
            "loaderId": "loader-b",
            "navigationType": "differentDocument",
        }),
    )
}

/// A `frameStoppedLoading` of the load before a gesture's navigation, read
/// once the watch started, never ends the wait for the navigation the
/// gesture requested, after any of the events: the wait reads them one at
/// a time, and the browser's start of the navigation can come after the
/// renderer's request, which can come before the stop or after it (#1766).
#[rstest::rstest]
#[case::before_the_request(vec![stopped(), requested(), started()])]
#[case::after_the_request(vec![requested(), stopped(), started()])]
fn a_stop_before_the_requested_navigation_started_does_not_end_it(#[case] events: Vec<RawEvent>) {
    let mut navigation = Navigation::of(FRAME.to_owned());

    let ended: Vec<bool> = events
        .iter()
        .map(|event| {
            navigation.feed(event);
            navigation.requested_end(false, false).is_some()
        })
        .collect();

    assert_eq!(ended, [false, false, false]);
}

/// The main frame stopping once the requested navigation started ends it.
#[test]
fn a_stop_after_the_requested_navigation_started_ends_it() {
    let mut navigation = Navigation::of(FRAME.to_owned());

    for event in [requested(), started(), stopped()] {
        navigation.feed(&event);
    }

    assert!(navigation.requested_end(false, false).is_some());
}

/// The main frame's `beforeunload` dialog, as the browser opens it before
/// it starts the requested navigation.
fn before_unload() -> RawEvent {
    event(
        "Page.javascriptDialogOpening",
        json!({
            "url": "https://site.test/",
            "frameId": FRAME,
            "message": "",
            "type": "beforeunload",
            "hasBrowserHandler": false,
            "defaultPrompt": "",
        }),
    )
}

/// The main frame's dialog closing, accepted or not.
fn dialog_closed(accepted: bool) -> RawEvent {
    event(
        "Page.javascriptDialogClosed",
        json!({ "frameId": FRAME, "result": accepted, "userInput": "" }),
    )
}

/// The page's `beforeunload` dialog dismissed cancels the navigation the
/// gesture requested, which ends the wait for it with the page left as it
/// was; accepted, the navigation goes on, and the wait with it.
#[rstest::rstest]
#[case::dismissed(false, true)]
#[case::accepted(true, false)]
fn a_before_unload_dialog_dismissed_ends_the_requested_navigation(
    #[case] accepted: bool,
    #[case] ended: bool,
) {
    let mut navigation = Navigation::of(FRAME.to_owned());

    for event in [requested(), before_unload(), dialog_closed(accepted)] {
        navigation.feed(&event);
    }

    assert_eq!(navigation.requested_end(false, false).is_some(), ended);
}

/// A cross-document navigation (`<a href="/b" onclick="history.pushState(...)">`)
/// that also triggered `navigatedWithinDocument` must wait for the cross-document
/// loader to commit instead of returning `EndedWithoutDocument` early, and an
/// already-committed loader must report `Committed` even if
/// `superseded_before_start` was flagged (#4783).
#[test]
fn requested_end_prioritizes_cross_document_and_committed_over_within_document_and_early_supersede()
{
    let mut navigation = Navigation::of(FRAME.to_owned());
    let within = event(
        "Page.navigatedWithinDocument",
        json!({ "frameId": FRAME, "url": "https://site.test/#x", "navigationType": "history" }),
    );
    let committed = event(
        "Page.frameNavigated",
        json!({
            "frame": {
                "id": FRAME,
                "loaderId": "loader-b",
                "url": "https://site.test/b",
                "domainAndRegistry": "site.test",
                "securityOrigin": "https://site.test",
                "mimeType": "text/html",
                "secureContextType": "Secure",
                "crossOriginIsolatedContextType": "NotIsolated",
                "gatedAPIFeatures": [],
            },
            "type": "Navigation",
        }),
    );

    navigation.feed(&requested());
    navigation.feed(&within);
    navigation.feed(&started());
    assert_eq!(
        navigation.requested_end(false, false),
        None,
        "uncommitted cross-document nav must not end early because of within_document"
    );

    navigation.feed(&committed);
    assert_eq!(
        navigation.requested_end(false, false),
        Some(RequestedEnd::Committed)
    );
    assert_eq!(
        navigation.requested_end(true, true),
        Some(RequestedEnd::Committed),
        "already-committed loader must never be misreported as Interrupted"
    );
}

/// A URL the URL Standard reads as `javascript:` runs a script in the
/// frame, in every spelling the engine's egress check accepts: tabs and
/// newlines anywhere and leading spaces dropped, its scheme in any case
/// (ADR 0067; ticket #631).
#[rstest::rstest]
#[case::plain("javascript:void(0)", true)]
#[case::its_scheme_in_capitals("JavaScript:void(0)", true)]
#[case::a_tab_in_its_scheme("java\tscript:void(0)", true)]
#[case::a_newline_in_its_scheme("java\nscript:void(0)", true)]
#[case::leading_spaces("  javascript:void(0)", true)]
#[case::a_network_url_naming_it("https://site.test/javascript:void(0)", false)]
fn a_javascript_url_is_told_apart_as_the_egress_check_reads_it(
    #[case] url: &str,
    #[case] runs: bool,
) {
    assert_eq!(super::runs_a_script(url), runs);
}

/// Where the replayed `page.goto` goes.
const URL: &str = "https://site.test/b";

/// The navigation `Page.navigate` named.
const LOADER: &str = "loader-b";

/// How many times the browser's order is replayed: the wait read the events
/// before the answer in each, never by chance.
const REPLAYS: usize = 64;

/// The main frame's stop of the load before the replayed navigation's.
fn stopped_message() -> Value {
    replay::event("Page.frameStoppedLoading", json!({ "frameId": FRAME }))
}

/// The browser's start of the navigation of `loader` in the main frame.
fn started_message(loader: &str) -> Value {
    replay::event(
        "Page.frameStartedNavigating",
        json!({
            "frameId": FRAME,
            "url": URL,
            "loaderId": loader,
            "navigationType": "differentDocument",
        }),
    )
}

/// The browser's error page for the navigation of `loader`, committed in
/// the main frame under its loader and loaded.
fn error_page_messages(loader: &str) -> Vec<Value> {
    vec![
        replay::event(
            "Page.frameNavigated",
            json!({
                "frame": {
                    "id": FRAME,
                    "loaderId": loader,
                    "url": "chrome-error://chromewebdata/",
                    "domainAndRegistry": "",
                    "securityOrigin": "://",
                    "mimeType": "text/html",
                    "secureContextType": "InsecureScheme",
                    "crossOriginIsolatedContextType": "NotIsolated",
                    "gatedAPIFeatures": [],
                },
                "type": "Navigation",
            }),
        ),
        replay::event(
            "Page.lifecycleEvent",
            json!({ "frameId": FRAME, "loaderId": loader, "name": "load", "timestamp": 1.0 }),
        ),
    ]
}

/// One replay of a `page.goto` whose `Page.navigate` the browser answers
/// with `navigated`, in one write after the events `before`, and after
/// which it sends the events `after` once a second of the paused clock
/// passed: how the wait ended, and whether the browser had sent `after`
/// by then. The page's reader hands the events on, as a page's driver
/// reads them.
async fn followed_once(
    before: &[Value],
    navigated: &Value,
    after: &[Value],
    wait_until: WaitUntil,
) -> (Followed, bool) {
    let ((connection, driver), mut browser) = replay::connected();
    let session = SessionId(SESSION.to_owned());
    let reader = PageReader::new(&connection, &session);
    let mut events = reader.events_on(&session);
    let mut navigation = Navigation::of(FRAME.to_owned());
    let after_sent = Cell::new(false);
    let (_, (), followed, ()) = tokio::join!(
        driver.run(),
        reader.reading(None),
        async {
            let command = reader.after_events(async {
                let answered = connection
                    .send(
                        Some(&session),
                        &page::NavigateParams {
                            url: URL.to_owned(),
                            referrer: None,
                            transition_type: None,
                            frame_id: None,
                            referrer_policy: None,
                        },
                        Duration::from_secs(30),
                    )
                    .await
                    .expect("invariant: the played browser answers");
                Ok(super::navigated(URL, answered, false))
            });
            let followed = navigation
                .follow(command, &mut events, wait_until, || false)
                .await
                .expect("invariant: the command answered");
            let read_after = after_sent.get();
            drop((events, connection));
            (followed, read_after)
        },
        async {
            let command = browser.command().await;
            let mut messages = before.to_vec();
            messages.push(replay::answer(&command, navigated.clone()));
            assert!(browser.send(&messages).await, "the client left");
            tokio::time::sleep(Duration::from_secs(1)).await;
            after_sent.set(true);
            // The client may be gone: the wait ended without these.
            let _ = browser.send(after).await;
            browser.hold().await;
        }
    );
    followed
}

/// A `page.goto` decides how its navigation ended only once it read every
/// event the browser sent before `Page.navigate`'s answer, as the browser's
/// pipe orders them, whichever of the two the wait could poll first
/// (#1770):
/// - a failure the browser answers with the navigation's loader waits for
///   the error page it then commits under that loader, though the main
///   frame's stop of the load before came first: the navigation's start,
///   which the browser sent next, makes that stop an earlier load's;
/// - an answer within the document, and a failure with no loader, end at
///   the answer, whatever the browser sent before it.
#[rstest::rstest]
#[case::a_failure_with_its_loader_after_a_stop_of_the_load_before(
    vec![stopped_message(), started_message(LOADER)],
    json!({ "frameId": FRAME, "loaderId": LOADER, "errorText": "net::ERR_CONNECTION_REFUSED" }),
    error_page_messages(LOADER),
    Followed::Ended {
        outcome: Err(Ended::Failed(NetError::of("net::ERR_CONNECTION_REFUSED"))),
        expected: Some(Expected::Failed(
            LOADER.to_owned(),
            NetError::of("net::ERR_CONNECTION_REFUSED"),
        )),
    },
    true
)]
#[case::within_the_document_after_the_page_started_another_navigation(
    vec![started_message("loader-c")],
    json!({ "frameId": FRAME }),
    vec![],
    Followed::Ended { outcome: Ok(Arrived::Document(None)), expected: None },
    false
)]
#[case::a_failure_with_no_loader_after_a_stop(
    vec![stopped_message(), started_message("loader-c")],
    json!({ "frameId": FRAME, "errorText": "net::ERR_ABORTED" }),
    vec![],
    Followed::Ended { outcome: Err(Ended::Failed(NetError::Aborted)), expected: None },
    false
)]
#[case::a_crash_before_an_answer_with_no_loader(
    vec![replay::event("Inspector.targetCrashed", json!({}))],
    json!({ "frameId": FRAME }),
    vec![],
    Followed::Ended { outcome: Err(Ended::Crashed), expected: None },
    false
)]
fn a_goto_reads_the_events_sent_before_its_answer_before_it_decides(
    #[case] before: Vec<Value>,
    #[case] navigated: Value,
    #[case] after: Vec<Value>,
    #[case] expected: Followed,
    #[case] read_after: bool,
) {
    runtime().block_on(async {
        let mut differing = Vec::new();
        for _ in 0..REPLAYS {
            let followed = followed_once(&before, &navigated, &after, WaitUntil::Load).await;
            if followed.0 != expected || followed.1 != read_after {
                differing.push(followed);
            }
        }

        assert_eq!(differing, [], "replays that ended otherwise, of {REPLAYS}");
    });
}

/// The request of the main frame's document under `LOADER`.
const DOCUMENT_REQUEST: &str = "request-b";

/// The main frame's events for a document of `URL` the browser loaded,
/// answered `from_disk_cache` or not, whose load it reported finished with
/// `encoded` bytes counted, then fired `load`: the network's failure of a
/// body that broke off is lost so when the interception, which read the
/// body at its response stage, went on before it arrived (#1732).
fn finished_document(from_disk_cache: bool, encoded: f64) -> Vec<RawEvent> {
    vec![
        event(
            "Network.requestWillBeSent",
            json!({
                "requestId": DOCUMENT_REQUEST,
                "loaderId": LOADER,
                "documentURL": URL,
                "request": {
                    "url": URL,
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "VeryHigh",
                    "referrerPolicy": "strict-origin-when-cross-origin",
                },
                "timestamp": 1.0,
                "wallTime": 1.0,
                "initiator": { "type": "other" },
                "redirectHasExtraInfo": false,
                "type": "Document",
                "frameId": FRAME,
            }),
        ),
        event(
            "Network.responseReceived",
            json!({
                "requestId": DOCUMENT_REQUEST,
                "loaderId": LOADER,
                "timestamp": 1.0,
                "type": "Document",
                "response": {
                    "url": URL,
                    "status": 200,
                    "statusText": "OK",
                    "headers": { "Transfer-Encoding": "chunked" },
                    "mimeType": "text/html",
                    "charset": "utf-8",
                    "connectionReused": false,
                    "connectionId": 1.0,
                    "encodedDataLength": 67.0,
                    "securityState": "neutral",
                    "fromDiskCache": from_disk_cache,
                },
                "hasExtraInfo": false,
                "frameId": FRAME,
            }),
        ),
        event(
            "Page.frameNavigated",
            json!({
                "frame": {
                    "id": FRAME,
                    "loaderId": LOADER,
                    "url": URL,
                    "domainAndRegistry": "site.test",
                    "securityOrigin": "https://site.test",
                    "mimeType": "text/html",
                    "secureContextType": "Secure",
                    "crossOriginIsolatedContextType": "NotIsolated",
                    "gatedAPIFeatures": [],
                },
                "type": "Navigation",
            }),
        ),
        event(
            "Network.dataReceived",
            json!({
                "requestId": DOCUMENT_REQUEST,
                "timestamp": 1.0,
                "dataLength": 205,
                "encodedDataLength": 0,
            }),
        ),
        event(
            "Network.loadingFinished",
            json!({
                "requestId": DOCUMENT_REQUEST,
                "timestamp": 1.0,
                "encodedDataLength": encoded,
            }),
        ),
        event(
            "Page.lifecycleEvent",
            json!({ "frameId": FRAME, "loaderId": LOADER, "name": "load", "timestamp": 1.0 }),
        ),
    ]
}

/// How the navigation of `LOADER` ended once the main frame's `events`
/// were read.
fn ended_after(events: &[RawEvent]) -> Option<Result<Arrived, Ended>> {
    let mut navigation = Navigation::of(FRAME.to_owned());
    for event in events {
        navigation.feed(event);
    }
    navigation.outcome(&Expected::Loader(LOADER.to_owned()), WaitUntil::Load, false)
}

/// A document from the network whose load the browser reported finished
/// with no bytes counted broke off, whatever its framing: the network
/// finishes a load it read whole only once it told the browser so, so its
/// failure was lost on the way (#1732). It raises `response_truncated`, as
/// the failure would have.
#[test]
fn a_document_from_the_network_finished_with_no_bytes_counted_is_truncated() {
    assert_eq!(
        ended_after(&finished_document(false, 0.0)),
        Some(Err(Ended::Truncated {
            received: 205,
            expected: None,
        }))
    );
}

/// A document the network counted, or the disk cache answered (which
/// counts no bytes, and never holds a cut body), arrived whole.
#[rstest::rstest]
#[case::counted_by_the_network(false, 494.0)]
#[case::from_the_disk_cache(true, 0.0)]
fn a_document_counted_or_from_the_cache_arrives_whole(
    #[case] from_disk_cache: bool,
    #[case] encoded: f64,
) {
    assert!(matches!(
        ended_after(&finished_document(from_disk_cache, encoded)),
        Some(Ok(Arrived::Document(Some(_))))
    ));
}

/// A document request the browser reports sent twice with no redirect
/// between is still the hop the page's events name it by: its response's
/// request ID is the browser's own, as `response.body` looks it up, never
/// a redirect's hop.
#[test]
fn a_document_sent_again_without_a_redirect_keeps_its_request_id() {
    let mut events = finished_document(false, 494.0);
    events.insert(1, events[0].clone());

    let arrived = ended_after(&events);

    assert!(
        matches!(
            &arrived,
            Some(Ok(Arrived::Document(Some(doc))))
                if doc.response.request_id == DOCUMENT_REQUEST
                    && doc.loader.as_deref() == Some(LOADER)
        ),
        "{arrived:?}"
    );
}

fn finished_document_with(
    method: &str,
    status: u16,
    headers: &Value,
    source_flag: Option<&str>,
    data_length: Option<i64>,
    encoded: f64,
) -> Vec<RawEvent> {
    let mut response = json!({
        "url": URL,
        "status": status,
        "statusText": "OK",
        "headers": headers,
        "mimeType": "text/html",
        "charset": "utf-8",
        "connectionReused": false,
        "connectionId": 1.0,
        "encodedDataLength": 67.0,
        "securityState": "neutral",
    });
    if let Some(flag) = source_flag {
        response[flag] = json!(true);
    }
    let mut events = vec![
        event(
            "Network.requestWillBeSent",
            json!({
                "requestId": DOCUMENT_REQUEST,
                "loaderId": LOADER,
                "documentURL": URL,
                "request": {
                    "url": URL,
                    "method": method,
                    "headers": {},
                    "initialPriority": "VeryHigh",
                    "referrerPolicy": "strict-origin-when-cross-origin",
                },
                "timestamp": 1.0,
                "wallTime": 1.0,
                "initiator": { "type": "other" },
                "redirectHasExtraInfo": false,
                "type": "Document",
                "frameId": FRAME,
            }),
        ),
        event(
            "Network.responseReceived",
            json!({
                "requestId": DOCUMENT_REQUEST,
                "loaderId": LOADER,
                "timestamp": 1.0,
                "type": "Document",
                "response": response,
                "hasExtraInfo": false,
                "frameId": FRAME,
            }),
        ),
        event(
            "Page.frameNavigated",
            json!({
                "frame": {
                    "id": FRAME,
                    "loaderId": LOADER,
                    "url": URL,
                    "domainAndRegistry": "site.test",
                    "securityOrigin": "https://site.test",
                    "mimeType": "text/html",
                    "secureContextType": "Secure",
                    "crossOriginIsolatedContextType": "NotIsolated",
                    "gatedAPIFeatures": [],
                },
                "type": "Navigation",
            }),
        ),
    ];
    if let Some(length) = data_length {
        events.push(event(
            "Network.dataReceived",
            json!({
                "requestId": DOCUMENT_REQUEST,
                "timestamp": 1.0,
                "dataLength": length,
                "encodedDataLength": 0,
            }),
        ));
    }
    events.push(event(
        "Network.loadingFinished",
        json!({
            "requestId": DOCUMENT_REQUEST,
            "timestamp": 1.0,
            "encodedDataLength": encoded,
        }),
    ));
    events.push(event(
        "Page.lifecycleEvent",
        json!({ "frameId": FRAME, "loaderId": LOADER, "name": "DOMContentLoaded", "timestamp": 1.0 }),
    ));
    events.push(event(
        "Page.lifecycleEvent",
        json!({ "frameId": FRAME, "loaderId": LOADER, "name": "load", "timestamp": 1.0 }),
    ));
    events
}

/// Exempt responses (HEAD, 1xx, 204, 304, prefetch cache, service worker) with
/// zero encoded bytes and legitimate empty/close-delimited responses with
/// counted headers must never be misclassified as cut (#4912).
#[rstest::rstest]
#[case::head_zero_bytes("HEAD", 200, json!({ "Content-Length": "500" }), None, None, 0.0)]
#[case::status_103_zero_bytes("GET", 103, json!({}), None, None, 0.0)]
#[case::status_204_zero_bytes("GET", 204, json!({}), None, None, 0.0)]
#[case::status_304_zero_bytes("GET", 304, json!({}), None, None, 0.0)]
#[case::prefetch_cache_zero_bytes("GET", 200, json!({}), Some("fromPrefetchCache"), None, 0.0)]
#[case::service_worker_zero_bytes("GET", 200, json!({}), Some("fromServiceWorker"), None, 0.0)]
#[case::empty_payload_counted_headers("GET", 200, json!({ "Content-Length": "0" }), None, None, 67.0)]
#[case::close_delimited_completion("GET", 200, json!({}), None, Some(12), 80.0)]
fn exempt_and_valid_empty_or_close_delimited_documents_arrive_whole(
    #[case] method: &str,
    #[case] status: u16,
    #[case] headers: Value,
    #[case] source_flag: Option<&str>,
    #[case] data_length: Option<i64>,
    #[case] encoded: f64,
) {
    let events =
        finished_document_with(method, status, &headers, source_flag, data_length, encoded);
    let outcome = ended_after(&events);
    assert!(
        matches!(outcome, Some(Ok(Arrived::Document(Some(_))))),
        "expected whole document, got {outcome:?}"
    );
}

/// `WaitUntil::Commit` returns the committed response status even when the
/// document body is cut after commit, whereas `DomContentLoaded` and `Load`
/// report `Ended::Truncated` with observed `received` and declared `expected`
/// (#4912).
#[test]
fn commit_returns_status_while_domcontentloaded_and_load_report_cut() {
    let mut events = finished_document_with(
        "GET",
        200,
        &json!({ "Content-Length": "100" }),
        None,
        Some(42),
        0.0,
    );
    // Drop load/DOMContentLoaded and replace LoadingFinished with LoadingFailed
    // after commit to exercise post-commit body failure too.
    events.truncate(4);
    events.push(event(
        "Network.loadingFailed",
        json!({
            "requestId": DOCUMENT_REQUEST,
            "timestamp": 1.1,
            "type": "Document",
            "errorText": "net::ERR_CONTENT_LENGTH_MISMATCH",
            "canceled": false,
        }),
    ));
    let mut navigation = Navigation::of(FRAME.to_owned());
    for ev in &events {
        navigation.feed(ev);
    }

    let commit = navigation.outcome(
        &Expected::Loader(LOADER.to_owned()),
        WaitUntil::Commit,
        false,
    );
    assert!(
        matches!(&commit, Some(Ok(Arrived::Document(Some(doc)))) if doc.response.status == 200),
        "commit must return status: {commit:?}"
    );
    let expected_cut = Some(Err(Ended::Truncated {
        received: 42,
        expected: Some(100),
    }));
    assert_eq!(
        navigation.outcome(
            &Expected::Loader(LOADER.to_owned()),
            WaitUntil::DomContentLoaded,
            false
        ),
        expected_cut,
    );
    assert_eq!(
        navigation.outcome(&Expected::Loader(LOADER.to_owned()), WaitUntil::Load, false),
        expected_cut,
    );
}

/// Chromium 156 can report `LoadingFinished.encodedDataLength = 0` on a
/// complete uncompressed response whose full declared `Content-Length` arrived
/// via `Network.dataReceived`; that must arrive whole, while short bodies and
/// content-coded responses with `encodedDataLength = 0` still report
/// `Ended::Truncated` (#412).
#[test]
fn uncompressed_response_meeting_declared_length_with_zero_encoded_length_arrives_whole() {
    let whole = ended_after(&finished_document_with(
        "GET",
        200,
        &json!({ "Content-Length": "42" }),
        None,
        Some(42),
        0.0,
    ));
    assert!(
        matches!(whole, Some(Ok(Arrived::Document(Some(_))))),
        "expected whole document when uncompressed dataReceived satisfies Content-Length, got {whole:?}"
    );

    let short = ended_after(&finished_document_with(
        "GET",
        200,
        &json!({ "Content-Length": "100" }),
        None,
        Some(42),
        0.0,
    ));
    assert_eq!(
        short,
        Some(Err(Ended::Truncated {
            received: 42,
            expected: Some(100),
        })),
    );

    let compressed = ended_after(&finished_document_with(
        "GET",
        200,
        &json!({ "Content-Length": "42", "Content-Encoding": "gzip" }),
        None,
        Some(42),
        0.0,
    ));
    assert_eq!(
        compressed,
        Some(Err(Ended::Truncated {
            received: 42,
            expected: Some(42),
        })),
    );
}

/// If `Inspector.targetCrashed` arrives before `Page.navigate` answers —
/// whether `Page.navigate` stalls forever on the dead renderer or later
/// answers without a loader — `Navigation::follow` must end at once with
/// `Ended::Crashed` rather than waiting until the navigation deadline (#412).
#[test]
fn a_renderer_crash_before_navigate_answers_ends_follow_with_crashed() {
    runtime().block_on(async {
        let ((connection, driver), mut browser) = replay::connected();
        let session = SessionId(SESSION.to_owned());
        let reader = PageReader::new(&connection, &session);
        let mut events = reader.events_on(&session);
        let mut navigation = Navigation::of(FRAME.to_owned());

        let (_, (), followed, ()) = tokio::join!(
            driver.run(),
            reader.reading(None),
            async {
                let command = reader.after_events(async {
                    let answered = connection
                        .send(
                            Some(&session),
                            &page::NavigateParams {
                                url: "chrome://crash".to_owned(),
                                referrer: None,
                                transition_type: None,
                                frame_id: None,
                                referrer_policy: None,
                            },
                            Duration::from_secs(30),
                        )
                        .await
                        .expect("invariant: cancelled by crash before timing out");
                    Ok(super::navigated("chrome://crash", answered, false))
                });
                let followed = tokio::time::timeout(
                    Duration::from_secs(5),
                    navigation.follow(command, &mut events, WaitUntil::Load, || false),
                )
                .await
                .expect(
                    "follow must not wait for stalled Page.navigate after Inspector.targetCrashed",
                )
                .expect("follow must succeed with Ended::Crashed");
                drop((events, connection));
                followed
            },
            async {
                let _command = browser.command().await;
                let crashed = replay::event("Inspector.targetCrashed", json!({}));
                assert!(browser.send(&[crashed]).await, "the client left");
                browser.hold().await;
            }
        );

        assert_eq!(
            followed,
            Followed::Ended {
                outcome: Err(Ended::Crashed),
                expected: None,
            }
        );
    });
}

/// Under `finish_on_stopped()` (Wall refetch), a suppressed mid-`<head>`
/// `location.reload()` (`later_aborted`) must NOT settle the navigation before
/// `DOMContentLoaded` fires (while remaining response chunks containing `<body>`
/// are still in flight); once `DOMContentLoaded` fires, `later_aborted` settles
/// immediately with `settled_early == true`, whereas reaching `WaitUntil::Load`
/// reports `settled_early == false` (ADR 0052; #1071).
#[test]
fn finish_on_stopped_does_not_settle_on_later_aborted_before_dom_content_loaded() {
    let url = "https://chunked-head.test/article";
    let mut navigation = Navigation::of(FRAME.to_owned()).finish_on_stopped();
    let initial_events = [
        event(
            "Page.frameStartedNavigating",
            json!({
                "frameId": FRAME,
                "url": url,
                "loaderId": "loader-1",
                "navigationType": "differentDocument",
            }),
        ),
        event(
            "Network.requestWillBeSent",
            json!({
                "requestId": "loader-1",
                "loaderId": "loader-1",
                "documentURL": url,
                "request": {
                    "url": url,
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "VeryHigh",
                    "referrerPolicy": "strict-origin-when-cross-origin",
                },
                "timestamp": 1.0,
                "wallTime": 1.0,
                "initiator": { "type": "other" },
                "redirectHasExtraInfo": false,
                "type": "Document",
                "frameId": FRAME,
            }),
        ),
        event(
            "Network.responseReceived",
            json!({
                "requestId": "loader-1",
                "loaderId": "loader-1",
                "timestamp": 1.1,
                "type": "Document",
                "response": {
                    "url": url,
                    "status": 200,
                    "statusText": "OK",
                    "headers": { "content-type": "text/html" },
                    "mimeType": "text/html",
                    "charset": "utf-8",
                    "connectionReused": false,
                    "connectionId": 1.0,
                    "encodedDataLength": 64.0,
                    "securityState": "neutral",
                    "fromDiskCache": false,
                    "fromServiceWorker": false,
                },
                "hasExtraInfo": false,
                "frameId": FRAME,
            }),
        ),
        event(
            "Page.frameNavigated",
            json!({
                "frame": {
                    "id": FRAME,
                    "loaderId": "loader-1",
                    "url": url,
                    "domainAndRegistry": "chunked-head.test",
                    "securityOrigin": "https://chunked-head.test",
                    "mimeType": "text/html",
                    "secureContextType": "Secure",
                    "crossOriginIsolatedContextType": "NotIsolated",
                    "gatedAPIFeatures": [],
                },
                "type": "Navigation",
            }),
        ),
        // Chunk 1 `<head><script>location.reload()</script></head>` starts
        // `loader-2`, which Wall refetch suppresses with `ERR_ABORTED`.
        event(
            "Page.frameStartedNavigating",
            json!({
                "frameId": FRAME,
                "url": url,
                "loaderId": "loader-2",
                "navigationType": "differentDocument",
            }),
        ),
        event(
            "Network.requestWillBeSent",
            json!({
                "requestId": "loader-2",
                "loaderId": "loader-2",
                "documentURL": url,
                "request": {
                    "url": url,
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "VeryHigh",
                    "referrerPolicy": "strict-origin-when-cross-origin",
                },
                "timestamp": 1.2,
                "wallTime": 1.2,
                "initiator": { "type": "other" },
                "redirectHasExtraInfo": false,
                "type": "Document",
                "frameId": FRAME,
            }),
        ),
        event(
            "Network.loadingFailed",
            json!({
                "requestId": "loader-2",
                "timestamp": 1.25,
                "type": "Document",
                "errorText": "net::ERR_ABORTED",
                "canceled": true,
            }),
        ),
    ];
    for ev in &initial_events {
        navigation.feed(ev);
    }

    assert_eq!(
        navigation.outcome(&Expected::FirstStarted, WaitUntil::Load, false),
        None,
        "aborted mid-<head> reload must not settle before DOMContentLoaded"
    );

    navigation.feed(&event(
        "Page.lifecycleEvent",
        json!({
            "frameId": FRAME,
            "loaderId": "loader-1",
            "name": "DOMContentLoaded",
            "timestamp": 1.5,
        }),
    ));
    let settled = navigation.outcome(&Expected::FirstStarted, WaitUntil::Load, false);
    assert!(
        matches!(
            &settled,
            Some(Ok(Arrived::Document(Some(doc))))
                if doc.loader.as_deref() == Some("loader-1") && doc.settled_early
        ),
        "once DOMContentLoaded fires, later_aborted must settle early: {settled:?}"
    );

    navigation.feed(&event(
        "Page.lifecycleEvent",
        json!({
            "frameId": FRAME,
            "loaderId": "loader-1",
            "name": "load",
            "timestamp": 1.6,
        }),
    ));
    let loaded = navigation.outcome(&Expected::FirstStarted, WaitUntil::Load, false);
    assert!(
        matches!(
            &loaded,
            Some(Ok(Arrived::Document(Some(doc)))) if !doc.settled_early
        ),
        "once WaitUntil::Load is reached, settled_early must be false: {loaded:?}"
    );
}
