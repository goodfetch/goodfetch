use bytes::Bytes;
use goodfetch_engine::CallError;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::events::EventData;
use goodfetch_engine::response_limits::Limits;
use goodfetch_engine::settings::RunSettings;
use goodfetch_protocol::connection::Form;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::events::PageEventName;
use goodfetch_protocol::page::waits::LoadState;
use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_WAIT};
use goodfetch_test_support::{TestEnv, runtime};
use rstest::rstest;
use serde_json::{Value, json};
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::{
    Listening, PageEvents, PageEventsOptions, Refusals, Requested, StagedBody,
    listener_fell_behind, lock,
};
use crate::access_mode::runtime_under_stealth;
use crate::cdp::TargetSession;
use crate::cdp::driver::PageDriver;
use crate::cdp::driver::replay::{self, answer, event};
use crate::live_run::{LiveRun, played_page};
use crate::page_children::{Child, ChildKind};
use crate::page_value::{Kept, ObservedResponse, Observer, ResponseObserver};
use crate::url_pattern::UrlPattern;

/// The session of the page's out-of-process iframe.
const IFRAME: &str = "iframe";

/// Reads the stored body file that `handle` points to through `live`'s
/// blocking policy.
pub(crate) async fn read_body_handle(
    live: &LiveRun,
    handle: &goodfetch_protocol::page::BodyHandle,
) -> Vec<u8> {
    let path = std::path::PathBuf::from(&handle.path);
    live.run
        .identity
        .owner()
        .blocking(move || {
            use std::io::Read as _;
            let mut options = std::fs::OpenOptions::new();
            options.read(true);
            let mut file = goodfetch_counted_work::CountedWork::default()
                .open_file(
                    goodfetch_counted_work::Row::InterceptedFileOpens,
                    &options,
                    &path,
                )
                .expect("stored body file");
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).expect("read stored body file");
            bytes
        })
        .await
}

/// The events of the page whose request's Page ID `page_id` holds, which
/// `driver` drives for the test's Run, read as its Session reads them.
pub(crate) fn started(
    page_id: watch::Receiver<PageId>,
    driver: &PageDriver,
    live: &LiveRun,
) -> PageEvents {
    PageEvents::start(
        page_id,
        driver.clone(),
        crate::sessions::events_run(&live.run),
        live.events.clone(),
        Refusals::default(),
        Deadline::of_resolved(
            live.run.identity.settings().map(RunSettings::resolved),
            &TIMEOUT_WAIT,
        ),
        PageEventsOptions::default(),
    )
}

/// An event's data, decoded.
fn decoded(data: &EventData) -> Value {
    serde_json::from_str(data.json()).expect("invariant: an event's data is JSON")
}

impl Listening {
    /// The events published to this listener so far, each its data, and
    /// whether its listening ended.
    pub(crate) fn taken(&mut self) -> (Vec<Value>, bool) {
        let mut taken = Vec::new();
        loop {
            match self.events.try_recv() {
                Ok((_, data)) => taken.push(decoded(&data)),
                Err(TryRecvError::Empty) => return (taken, false),
                Err(TryRecvError::Disconnected) => return (taken, true),
            }
        }
    }

    /// The data of the next event published to this listener, once it is;
    /// none once its listening ended.
    pub(crate) async fn heard(&mut self) -> Option<Value> {
        self.events.recv().await.map(|(_, data)| decoded(&data))
    }
}

/// A listener that fell behind names its event as its Client listens to
/// it, and its details stay canonical.
#[rstest]
#[case::typescript(
    Form::Typescript,
    PageEventName::RequestFinished,
    "`requestfinished` events"
)]
#[case::python(
    Form::Python,
    PageEventName::RequestFinished,
    "`requestfinished` events"
)]
#[case::rust(
    Form::Rust,
    PageEventName::RequestFinished,
    "`events::RequestFinished` events"
)]
#[case::rust_error(Form::Rust, PageEventName::PageError, "`events::WebError` events")]
#[case::catalog(Form::Catalog, PageEventName::WebSocket, "`web_socket` events")]
fn a_listener_that_fell_behind_names_its_event_in_the_form(
    #[case] form: Form,
    #[case] event: PageEventName,
    #[case] expected: &str,
) {
    let error = listener_fell_behind(&PageId("p1".to_owned()), event);

    let object = error.to_error_object_in(form);

    assert!(
        object
            .message
            .starts_with(&format!("1024 {expected} of the page `p1`")),
        "{}",
        object.message
    );
    assert_eq!(
        serde_json::Value::Object(object.data.details),
        json!({"page_id": "p1"})
    );
}

/// Each event `page.on` takes is one of the catalog's, which a failure's
/// message names.
#[rstest]
fn each_listened_event_is_the_catalogs(
    #[values(
        PageEventName::Console,
        PageEventName::PageError,
        PageEventName::Request,
        PageEventName::RequestFinished,
        PageEventName::RequestFailed,
        PageEventName::Response,
        PageEventName::WebSocket,
        PageEventName::Load,
        PageEventName::DomContentLoaded,
        PageEventName::Crash,
        PageEventName::Close,
        PageEventName::Popup,
        PageEventName::FileChooser
    )]
    event: PageEventName,
) {
    let listened = super::listened(event);

    assert_eq!(
        listened.name.strip_prefix("page."),
        Some(goodfetch_protocol::wire_name::of(&event))
    );
}

/// The mark that `Runtime` was asked for belongs to the request (ADR
/// 0146): once the page's request part was replaced, the earlier request's
/// listener has ended, and the next request's first `page.on("console")`
/// asks for `Runtime` again; its listener hears the console calls made
/// since, each naming the next request's Page ID.
#[test]
fn a_replaced_request_asks_for_runtime_again_and_its_events_name_its_page_id() {
    let (first, next) = (PageId("page-1".to_owned()), PageId("page-2".to_owned()));

    let (earlier_ended, asked_again, heard) = runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(first.clone());
        let events = started(cell.subscribe(), &driver, &live);
        let replaced = async {
            let mut earlier = events.listen(PageEventName::Console, false);
            let enable = played.command().await;
            assert_eq!(enable["method"], "Runtime.enable", "{enable}");
            assert!(played.send(&[answer(&enable, json!({}))]).await);
            events.replace_request(&cell, next.clone());
            let (_, earlier_ended) = earlier.taken();
            let mut listening = events.listen(PageEventName::Console, false);
            let again = played.command().await;
            assert!(played.send(&[answer(&again, json!({}))]).await);
            let called = event(
                "Runtime.consoleAPICalled",
                json!({
                    "type": "log",
                    "args": [{ "type": "string", "value": "the next request's" }],
                    "executionContextId": 1,
                    // Past any clock the Run reads, so after the ask.
                    "timestamp": 1.0e15,
                }),
            );
            assert!(played.send(&[called]).await);
            let heard = listening
                .heard()
                .await
                .expect("the next request's listener ended");
            (earlier_ended, again["method"].clone(), heard)
        };
        let ran = tokio::select! {
            biased;
            ran = replaced => ran,
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        };
        drop((events, live));
        // The Run ends once the page's reads did, at the connection's end.
        drop((driver, played));
        tokio::join!(engine, connection);
        ran
    });

    assert!(
        earlier_ended,
        "the earlier request's listener still listens"
    );
    assert_eq!(asked_again, "Runtime.enable");
    assert_eq!(heard["page_id"], "page-2", "{heard}");
}

/// A `stealth` Session's page refuses each `page.on` that needs `Runtime`
/// with its refusal, and never asks for `Runtime`; its other events are
/// listened to (#599's Q2).
#[rstest]
#[case::console(PageEventName::Console, Some("capability_unavailable"))]
#[case::page_error(PageEventName::PageError, Some("capability_unavailable"))]
#[case::request(PageEventName::Request, None)]
fn a_page_that_refuses_runtime_refuses_what_needs_it(
    #[case] event: PageEventName,
    #[case] expected: Option<&str>,
) {
    let (refused, asked) = runtime().block_on(async {
        let env = TestEnv::new();
        let (live, engine) = LiveRun::start(&env).await;
        let (driver, played, connection) = played_page();
        let cell = watch::Sender::new(PageId("page-1".to_owned()));
        let events = started(cell.subscribe(), &driver, &live);
        events.refuse_runtime(runtime_under_stealth(SettingsLayer::Run));
        let mut listening = events.listen(event, false);
        let refused = match listening.armed.take() {
            Some(armed) => armed
                .await
                .expect("an answer")
                .err()
                .map(|error| error.code()),
            None => None,
        };
        let asked = *events.shared.arming.borrow();
        drop((listening, events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
        (refused, asked)
    });

    assert_eq!((refused, asked), (expected, false));
}

/// The browser's answer to `command`, on the session it was sent on.
fn answered_on_its_session(command: &Value) -> Value {
    json!({ "id": command["id"], "sessionId": command["sessionId"], "result": {} })
}

/// The page's out-of-process frames belong to its browser page, not to its
/// request (ADR 0146): once its request part was replaced, the next
/// request's first `page.on("console")` asks for `Runtime` again on the
/// page and on the frame it followed before.
#[test]
fn a_replaced_request_asks_for_runtime_again_on_the_frames_it_followed() {
    let (first, next) = (PageId("page-1".to_owned()), PageId("page-2".to_owned()));

    let asked_again = runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(first.clone());
        let events = started(cell.subscribe(), &driver, &live);
        let replaced = async {
            let mut asked = async |count: usize| {
                let mut asked = Vec::new();
                for _ in 0..count {
                    let command = played.command().await;
                    assert!(played.send(&[answered_on_its_session(&command)]).await);
                    asked.push((command["sessionId"].clone(), command["method"].clone()));
                }
                asked
            };
            let child = Child {
                kind: ChildKind::Frame,
                parent: TargetSession(replay::SESSION.to_owned()),
                session: TargetSession(IFRAME.to_owned()),
                target: "iframe-target".to_owned(),
                url: "https://frame.test/".to_owned(),
                gone: CancellationToken::new(),
            };
            let (held, followed) = tokio::join!((events.frames())(&child), asked(1));
            assert!(held);
            assert_eq!(
                followed,
                [(json!(IFRAME), json!("Network.enable"))],
                "the frame's network is read"
            );
            let _earlier = events.listen(PageEventName::Console, false);
            asked(2).await;
            if let Some(arming) = events.arming() {
                arming.await;
            }
            events.replace_request(&cell, next.clone());
            let _listening = events.listen(PageEventName::Console, false);
            asked(2).await
        };
        let ran = tokio::select! {
            biased;
            ran = replaced => ran,
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        };
        drop((events, live));
        // The Run ends once the page's reads did, at the connection's end.
        drop((driver, played));
        tokio::join!(engine, connection);
        ran
    });

    let enable = json!("Runtime.enable");
    assert_eq!(
        asked_again,
        [
            (json!(replay::SESSION), enable.clone()),
            (json!(IFRAME), enable),
        ]
    );
}

/// What a request armed or kept belongs to it (ADR 0146): once the page's
/// request part was replaced, each wait the earlier request armed raises
/// `closed` at once, never answered by the next request's traffic, and the
/// bodies it kept are gone.
#[test]
fn a_replaced_request_answers_its_waits_closed_and_keeps_none_of_its_bodies() {
    let first = PageId("page-1".to_owned());

    let (codes, kept) = runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let (driver, played, mut connection) = played_page();
        let cell = watch::Sender::new(first.clone());
        let events = started(cell.subscribe(), &driver, &live);
        let deadline = || {
            events
                .wait_deadline(Some(Some(30_000)))
                .expect("invariant: thirty seconds is a valid wait")
        };
        events.keep_requested(
            "request-1".to_owned(),
            Requested::Cut {
                url: "https://first.test/".to_owned(),
                received: 1,
                expected: Some(2),
            },
        );
        let pattern = || UrlPattern::glob("https://next.test/**").expect("invariant: a valid glob");
        let request = events.wait_for_request(Some(pattern()), deadline(), false);
        let response = events.wait_for_response(Some(pattern()), deadline(), false);
        let finished =
            events.wait_for_request_finished(Some(pattern()), Form::Typescript, deadline(), false);
        let url = events.wait_for_url(pattern(), LoadState::Load, deadline());
        events.replace_request(&cell, PageId("page-2".to_owned()));
        let replaced = async {
            let (request, response, finished, url) = tokio::join!(request, response, finished, url);
            let code = |error: Option<CallError>| error.map(|error| error.code().to_owned());
            (
                [
                    code(request.err()),
                    code(response.err()),
                    code(finished.err()),
                    code(url.err()),
                ],
                events.kept("request-1").is_some(),
            )
        };
        let ran = tokio::select! {
            biased;
            ran = replaced => ran,
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        };
        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
        ran
    });

    let closed = Some(goodfetch_protocol::connection::CLOSED.name.to_owned());
    assert_eq!(
        codes,
        [closed.clone(), closed.clone(), closed.clone(), closed]
    );
    assert!(!kept, "the earlier request's body is still kept");
}

#[derive(Debug)]
struct RecordingObserver {
    kept: Kept,
    seen: mpsc::UnboundedSender<(String, Option<Vec<u8>>)>,
}

impl ResponseObserver for RecordingObserver {
    fn kept(&self) -> Kept {
        self.kept.clone()
    }

    fn on_response(&self, response: &ObservedResponse<'_>, body: Option<&[u8]>) {
        let _ = self
            .seen
            .send((response.url.to_owned(), body.map(<[u8]>::to_vec)));
    }
}

fn started_with_observer(
    page_id: watch::Receiver<PageId>,
    driver: &PageDriver,
    live: &LiveRun,
    observer: Option<Observer>,
) -> PageEvents {
    PageEvents::start(
        page_id,
        driver.clone(),
        crate::sessions::events_run(&live.run),
        live.events.clone(),
        Refusals::default(),
        Deadline::of_resolved(
            live.run.identity.settings().map(RunSettings::resolved),
            &TIMEOUT_WAIT,
        ),
        PageEventsOptions {
            observer,
            trace_capture: None,
        },
    )
}

fn network_events(request_id: &str, url: &str, headers: &Value, encoded_length: f64) -> [Value; 3] {
    [
        event(
            "Network.requestWillBeSent",
            json!({
                "requestId": request_id,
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
                "frameId": replay::FRAME,
            }),
        ),
        event(
            "Network.responseReceived",
            json!({
                "requestId": request_id,
                "loaderId": "loader-1",
                "timestamp": 1.0,
                "type": "Document",
                "response": {
                    "url": url,
                    "status": 200,
                    "statusText": "OK",
                    "headers": headers,
                    "mimeType": "text/html",
                    "charset": "utf-8",
                    "connectionReused": false,
                    "connectionId": 1.0,
                    "encodedDataLength": 67.0,
                    "securityState": "neutral",
                },
                "hasExtraInfo": false,
                "frameId": replay::FRAME,
            }),
        ),
        event(
            "Network.loadingFinished",
            json!({
                "requestId": request_id,
                "timestamp": 1.0,
                "encodedDataLength": encoded_length,
            }),
        ),
    ]
}

fn main_frame_navigated(loader_id: &str, url: &str) -> Value {
    frame_navigated_event(replay::FRAME, loader_id, url)
}

/// Replacing the page's request clears staged response-stage wire bodies so
/// pooled-page reuse never leaks bodies across requests (F1 / ADR 0146).
#[test]
fn replace_request_clears_staged_bodies() {
    let first = PageId("page-1".to_owned());

    let still_staged = runtime().block_on(async {
        let env = TestEnv::new();
        let (live, engine) = LiveRun::start(&env).await;
        let (driver, played, connection) = played_page();
        let cell = watch::Sender::new(first);
        let events = started(cell.subscribe(), &driver, &live);
        events.bodies().stage(
            "req-1".to_owned(),
            StagedBody::Whole(Bytes::from_static(b"ok")),
        );
        assert!(lock(&events.shared.state).staged.get("req-1").is_some());

        events.replace_request(&cell, PageId("page-2".to_owned()));
        let still_staged = lock(&events.shared.state).staged.get("req-1").is_some();

        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
        still_staged
    });

    assert!(!still_staged, "staged body leaked across replace_request");
}

/// `LoadingFinished` marks a response `Ended::Cut` -> `response_truncated` on
/// zero-byte network finishes even when unstaged (`#1732`), on `StagedBody::Cut`,
/// and when staged bytes are shorter than declared `Content-Length` (F2).
#[test]
fn loading_finished_marks_cut_on_zero_encoded_or_cut_or_short_staged_body() {
    let codes = runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-1".to_owned()));
        let events = started(cell.subscribe(), &driver, &live);
        let deadline = || {
            events
                .wait_deadline(Some(Some(5_000)))
                .expect("invariant: five seconds is a valid wait")
        };
        let bodies = events.bodies();
        // req-2: explicitly marked Cut (e.g. cached.rs short body).
        bodies.stage("req-2".to_owned(), StagedBody::Cut(0));
        // req-3: staged bytes shorter than declared Content-Length.
        bodies.stage(
            "req-3".to_owned(),
            StagedBody::Whole(Bytes::from_static(b"short")),
        );

        let check = async {
            let mut loaded = events.listen(PageEventName::Load, false);
            let mut batch = Vec::new();
            batch.extend(network_events(
                "req-1",
                "https://site.test/unstaged-zero",
                &json!({}),
                0.0,
            ));
            batch.extend(network_events(
                "req-2",
                "https://site.test/staged-cut",
                &json!({ "content-length": "100" }),
                120.0,
            ));
            batch.extend(network_events(
                "req-3",
                "https://site.test/staged-short",
                &json!({ "content-length": "100" }),
                120.0,
            ));
            batch.push(event("Page.loadEventFired", json!({ "timestamp": 2.0 })));
            assert!(played.send(&batch).await);
            assert!(loaded.heard().await.is_some());

            let mut codes = Vec::new();
            for id in ["req-1", "req-2", "req-3"] {
                let error = events
                    .body(id, Form::Catalog, deadline())
                    .await
                    .expect_err("cut response must not return whole body");
                codes.push(error.code().to_owned());
            }
            codes
        };
        let codes = tokio::select! {
            biased;
            codes = check => codes,
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        };
        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
        codes
    });

    assert_eq!(
        codes,
        [
            "response_truncated",
            "response_truncated",
            "response_truncated"
        ]
    );
}

/// A cut response detected from a short staged body reports the observed
/// `received` and declared `expected` counts on `response.body()`, delivers
/// zero partial bodies to observers or `requestfinished` listeners, while a
/// subsequent valid empty response with counted headers is delivered whole
/// (#4912).
#[test]
fn cut_staged_body_reports_received_expected_and_withholds_observer_and_finished_events() {
    let (error, observed, finished_urls, empty_bytes) = runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-1".to_owned()));
        #[expect(
            clippy::disallowed_methods,
            reason = "test harness channel collecting finite observations"
        )]
        let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
        let observer = Observer::new(RecordingObserver {
            kept: Kept {
                urls: vec![UrlPattern::glob("https://site.test/**").unwrap()],
                byte_cap: 1024,
            },
            seen: seen_tx,
        });
        let events = started_with_observer(cell.subscribe(), &driver, &live, Some(observer));
        let deadline = || {
            events
                .wait_deadline(Some(Some(5_000)))
                .expect("invariant: five seconds is a valid wait")
        };
        let bodies = events.bodies();
        bodies.stage(
            "req-short".to_owned(),
            StagedBody::Whole(Bytes::from_static(b"short")),
        );
        bodies.stage("req-empty".to_owned(), StagedBody::Whole(Bytes::new()));

        let check = async {
            let mut loaded = events.listen(PageEventName::Load, false);
            let mut finished_listener = events.listen(PageEventName::RequestFinished, false);
            let mut batch = Vec::new();
            batch.extend(network_events(
                "req-short",
                "https://site.test/short",
                &json!({ "content-length": "100" }),
                120.0,
            ));
            batch.extend(network_events(
                "req-empty",
                "https://site.test/empty",
                &json!({ "content-length": "0" }),
                67.0,
            ));
            batch.push(event("Page.loadEventFired", json!({ "timestamp": 2.0 })));
            assert!(played.send(&batch).await);
            assert!(loaded.heard().await.is_some());

            let error = events
                .body("req-short", Form::Catalog, deadline())
                .await
                .expect_err("short staged response must fail with response_truncated");
            let empty_handle = events
                .body("req-empty", Form::Catalog, deadline())
                .await
                .expect("valid empty response with counted headers must stay readable");
            let empty_bytes = read_body_handle(&live, &empty_handle).await;

            // Drain the single RequestFinished event (only /empty, never /short).
            let first_finished = finished_listener
                .heard()
                .await
                .expect("empty request must emit requestfinished");
            let finished_urls = vec![
                first_finished["url"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            ];
            let first_observed = seen_rx.recv().await.expect("observer receives /empty");
            let mut seen_list = vec![first_observed];
            while let Ok(item) = seen_rx.try_recv() {
                seen_list.push(item);
            }
            (error, seen_list, finished_urls, empty_bytes)
        };
        let result = tokio::select! {
            biased;
            result = check => result,
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        };
        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
        result
    });

    assert_eq!(error.code(), "response_truncated");
    let details: goodfetch_protocol::page::ResponseTruncatedDetails = serde_json::from_value(
        Value::Object(error.details().expect("response_truncated details").clone()),
    )
    .expect("typed ResponseTruncatedDetails");
    assert_eq!(details.url, "https://site.test/short");
    assert_eq!(details.received, 5);
    assert_eq!(details.expected, Some(100));
    assert_eq!(finished_urls, vec!["https://site.test/empty".to_owned()]);
    assert_eq!(
        observed,
        vec![("https://site.test/empty".to_owned(), Some(Vec::new()))]
    );
    assert_eq!(empty_bytes, [] as [u8; 0]);
}

/// A `StagedBody::PastLimit` sentinel surfaces `response_limit_exceeded`
/// without pinning body bytes or issuing a second CDP `Network.getResponseBody`
/// call (F1 / F2).
#[test]
fn staged_past_limit_raises_response_limit_exceeded_without_cdp_read() {
    let code = runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-1".to_owned()));
        let events = started(cell.subscribe(), &driver, &live);
        let deadline = events
            .wait_deadline(Some(Some(5_000)))
            .expect("invariant: five seconds is a valid wait");
        let url = "https://site.test/huge";
        events.bodies().stage(
            "req-huge".to_owned(),
            StagedBody::PastLimit(Limits::default().past_the_size(url).error()),
        );

        let check = async {
            let mut loaded = events.listen(PageEventName::Load, false);
            let mut batch = Vec::from(network_events("req-huge", url, &json!({}), 120.0));
            batch.push(event("Page.loadEventFired", json!({ "timestamp": 2.0 })));
            assert!(played.send(&batch).await);
            assert!(loaded.heard().await.is_some());
            events
                .body("req-huge", Form::Catalog, deadline)
                .await
                .expect_err("oversize body must fail")
                .code()
                .to_owned()
        };
        let code = tokio::select! {
            biased;
            code = check => code,
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        };
        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
        code
    });

    assert_eq!(code, "response_limit_exceeded");
}

/// `LoadingFinished` snapshots staged wire bytes synchronously so a
/// `FrameNavigated` arriving immediately after cannot evict them before
/// spawned `answer_waiters` and `observe` tasks run (F4); once
/// `answer_waiters` persists a body to `state.kept`, it evicts the RAM copy
/// from `state.staged` (F1).
#[test]
fn frame_navigated_does_not_race_waiter_or_observer_and_waiter_evicts_staged() {
    const SHIFT_JIS: [u8; 6] = [0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA];

    let (waited_bytes, observed_bytes, second_still_staged, second_kept) =
        runtime().block_on(async {
            let env = TestEnv::new();
            let (live, mut engine) = LiveRun::start(&env).await;
            let (driver, mut played, mut connection) = played_page();
            let cell = watch::Sender::new(PageId("page-1".to_owned()));
            #[expect(
                clippy::disallowed_methods,
                reason = "test harness channel collecting finite observations"
            )]
            let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
            let observer = Observer::new(RecordingObserver {
                kept: Kept {
                    urls: vec![UrlPattern::glob("https://site.test/**").expect("valid glob")],
                    byte_cap: 1024,
                },
                seen: seen_tx,
            });
            let events = started_with_observer(cell.subscribe(), &driver, &live, Some(observer));
            let deadline = || {
                events
                    .wait_deadline(Some(Some(5_000)))
                    .expect("invariant: five seconds is a valid wait")
            };
            let bodies = events.bodies();

            let check = async {
                let first_url = "https://site.test/shift-jis";
                let first_waiter = events.wait_for_request_finished(
                    Some(UrlPattern::glob("**/shift-jis").expect("valid glob")),
                    Form::Catalog,
                    deadline(),
                    false,
                );
                bodies.stage(
                    "req-1".to_owned(),
                    StagedBody::Whole(Bytes::from_static(&SHIFT_JIS)),
                );
                // Send LoadingFinished and an immediate main-frame FrameNavigated
                // for a new loader in the same batch so FrameNavigated evicts
                // `state.staged` before the spawned tasks acquire the state lock.
                let mut batch = Vec::new();
                batch.extend(network_events("req-1", first_url, &json!({}), 64.0));
                batch.push(main_frame_navigated("loader-2", "https://site.test/next"));
                assert!(played.send(&batch).await);

                let exchange = first_waiter.await.expect("waiter must receive wire bytes");
                let handle = events
                    .body(&exchange.response.request_id, Form::Catalog, deadline())
                    .await
                    .expect("kept body handle");
                let waited_bytes = read_body_handle(&live, &handle).await;
                let (observed_url, observed_bytes) = seen_rx
                    .recv()
                    .await
                    .expect("observer must receive response");
                assert_eq!(observed_url, first_url);

                // Second request without navigation: persisting into `state.kept`
                // must evict the in-RAM copy from `state.staged`.
                let second_url = "https://site.test/second";
                let second_waiter = events.wait_for_request_finished(
                    Some(UrlPattern::glob("**/second").expect("valid glob")),
                    Form::Catalog,
                    deadline(),
                    false,
                );
                bodies.stage(
                    "req-2".to_owned(),
                    StagedBody::Whole(Bytes::from_static(&SHIFT_JIS)),
                );
                assert!(
                    played
                        .send(&network_events("req-2", second_url, &json!({}), 64.0))
                        .await
                );
                let _ = second_waiter.await.expect("second waiter must resolve");
                let second_still_staged = lock(&events.shared.state).staged.get("req-2").is_some();
                let second_kept = events.kept("req-2").is_some();
                (
                    waited_bytes,
                    observed_bytes,
                    second_still_staged,
                    second_kept,
                )
            };
            let ran = tokio::select! {
                biased;
                ran = check => ran,
                () = &mut engine => panic!("the engine ended before the test"),
                () = &mut connection => panic!("the page's connection ended before the test"),
            };
            drop((events, live));
            drop((driver, played));
            tokio::join!(engine, connection);
            ran
        });

    assert_eq!(waited_bytes, SHIFT_JIS);
    assert_eq!(observed_bytes, Some(SHIFT_JIS.to_vec()));
    assert!(
        !second_still_staged,
        "staged RAM copy should be evicted once persisted to state.kept"
    );
    assert!(second_kept, "persisted handle should remain in state.kept");
}

/// `PageBodies::wants_response_body` reflects response observers, `response`
/// and `request_finished` listeners, and open vs dropped waiters.
#[test]
fn wants_response_body_tracks_observers_listeners_and_open_waiters() {
    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, engine) = LiveRun::start(&env).await;
        let (driver, played, connection) = played_page();
        let cell = watch::Sender::new(PageId("page-1".to_owned()));
        #[expect(
            clippy::disallowed_methods,
            reason = "test harness channel collecting finite observations"
        )]
        let (seen_tx, _seen_rx) = mpsc::unbounded_channel();
        let observer = Observer::new(RecordingObserver {
            kept: Kept {
                urls: vec![UrlPattern::glob("**/observed/*").expect("valid glob")],
                byte_cap: 128,
            },
            seen: seen_tx,
        });
        let events = started_with_observer(cell.subscribe(), &driver, &live, Some(observer));
        let bodies = events.bodies();
        let deadline = || {
            events
                .wait_deadline(Some(Some(5_000)))
                .expect("invariant: five seconds is a valid wait")
        };

        assert!(bodies.wants_response_body("https://site.test/observed/a"));
        assert!(!bodies.wants_response_body("https://site.test/plain"));

        let response_listener = events.listen(PageEventName::Response, false);
        assert!(bodies.wants_response_body("https://site.test/plain"));
        drop(response_listener);
        assert!(!bodies.wants_response_body("https://site.test/plain"));

        let finished_listener = events.listen(PageEventName::RequestFinished, false);
        assert!(bodies.wants_response_body("https://site.test/plain"));
        drop(finished_listener);
        assert!(!bodies.wants_response_body("https://site.test/plain"));

        let waiter = events.wait_for_request_finished(
            Some(UrlPattern::glob("**/api/*").expect("valid glob")),
            Form::Catalog,
            deadline(),
            false,
        );
        assert!(bodies.wants_response_body("https://site.test/api/x"));
        assert!(!bodies.wants_response_body("https://site.test/plain"));
        drop(waiter);
        assert!(!bodies.wants_response_body("https://site.test/api/x"));

        let response_waiter = events.wait_for_response(
            Some(UrlPattern::glob("**/resp/*").expect("valid glob")),
            deadline(),
            false,
        );
        assert!(bodies.wants_response_body("https://site.test/resp/x"));
        drop(response_waiter);
        assert!(!bodies.wants_response_body("https://site.test/resp/x"));

        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}

/// While a Human pause holds a page, `emit` withholds events from `for_model`
/// listeners without encoding when no program listener is armed (`E1.encodes`),
/// delivers them to program listeners, counts withheld events, and resumes
/// delivery to model listeners once the pause ends (ADR 0092).
#[test]
fn human_pause_withholds_page_events_from_model_listeners_without_encoding() {
    use goodfetch_counted_work::Row;
    use goodfetch_protocol::page::events::{PAGE_REQUEST, PageRequest};

    let sample_request = |url: &str| PageRequest {
        page_id: PageId("page-1".to_owned()),
        request_id: "req-1".to_owned(),
        url: url.to_owned(),
        method: "POST".to_owned(),
        headers: std::collections::BTreeMap::new(),
        post_data: Some("typed=secret".to_owned()),
        resource_type: "xhr".to_owned(),
        is_navigation_request: false,
        redirect_chain: Vec::new(),
        redirected_from: None,
        failure: None,
    };

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, engine) = LiveRun::start(&env).await;
        let (driver, played, connection) = played_page();
        let cell = watch::Sender::new(PageId("page-1".to_owned()));
        let events = started(cell.subscribe(), &driver, &live);
        let work = live.run.identity.metrics().counted_work().clone();

        // 1. Only a model listener armed during a Human pause: withheld with
        // ZERO `Row::MessageEncodes` (ADR 0140's E1).
        let mut model = events.listen(PageEventName::Request, true);
        let encodes_before = work.read(Row::MessageEncodes);
        let hold = events.hold_for_human_pause();
        events.publish(PageEventName::Request, &PAGE_REQUEST, || {
            sample_request("https://login.test/during-model-only")
        });
        assert_eq!(
            work.read(Row::MessageEncodes),
            encodes_before,
            "withheld event with only model listeners must never be encoded"
        );
        let (seen, ended) = model.taken();
        assert!(seen.is_empty() && !ended);
        assert_eq!(hold.finish(), 1);

        // 2. Both a program listener and a model listener armed during a Human
        // pause: program receives it (1 encode), model receives nothing.
        let mut program = events.listen(PageEventName::Request, false);
        let encodes_before = work.read(Row::MessageEncodes);
        let hold = events.hold_for_human_pause();
        events.publish(PageEventName::Request, &PAGE_REQUEST, || {
            sample_request("https://login.test/during-both")
        });
        assert_eq!(work.read(Row::MessageEncodes), encodes_before + 1);
        let (prog_seen, _) = program.taken();
        let (model_seen, _) = model.taken();
        assert_eq!(prog_seen.len(), 1);
        assert_eq!(model_seen, Vec::<Value>::new());
        assert_eq!(hold.finish(), 1);

        // 3. After pause ends, model listener receives subsequent events.
        events.publish(PageEventName::Request, &PAGE_REQUEST, || {
            sample_request("https://login.test/after-pause")
        });
        let (model_after, _) = model.taken();
        assert_eq!(model_after.len(), 1);
        assert_eq!(
            model_after[0]["url"],
            json!("https://login.test/after-pause")
        );

        drop((model, program, events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}

fn frame_navigated_event(frame_id: &str, loader_id: &str, url: &str) -> Value {
    event(
        "Page.frameNavigated",
        json!({
            "frame": {
                "id": frame_id,
                "loaderId": loader_id,
                "url": url,
                "domainAndRegistry": "login.test",
                "securityOrigin": "https://login.test",
                "mimeType": "text/html",
                "secureContextType": "Secure",
                "crossOriginIsolatedContextType": "NotIsolated",
                "gatedAPIFeatures": [],
            },
            "type": "Navigation",
        }),
    )
}

fn lifecycle_event(frame_id: &str, loader_id: &str, name: &str, timestamp: f64) -> Value {
    event(
        "Page.lifecycleEvent",
        json!({
            "frameId": frame_id,
            "loaderId": loader_id,
            "name": name,
            "timestamp": timestamp,
        }),
    )
}

async fn commit_in_progress_navigation(
    played: &mut replay::Played,
    events: &PageEvents,
    frame_id: &str,
) {
    assert!(
        played
            .send(&[
                frame_navigated_event(frame_id, "loader-before-pause", "https://login.test/start"),
                lifecycle_event(frame_id, "loader-before-pause", "DOMContentLoaded", 0.5),
            ])
            .await
    );
    let start_pattern =
        UrlPattern::glob("https://login.test/start").expect("invariant: a valid glob");
    let deadline = events
        .wait_deadline(Some(Some(30_000)))
        .expect("invariant: thirty seconds is a valid wait");
    events
        .wait_for_url_for(start_pattern, LoadState::DomContentLoaded, deadline, false)
        .await
        .expect("initial in-progress navigation commits before pause");
}

/// While a Human pause holds a page, `wait_for_load_state_for` (whether armed
/// before or during the pause) and `wait_for_url_for` stay withheld from model
/// callers (`for_model = true`), resolve normally for program callers
/// (`for_model = false`), and resolve for model callers as soon as the pause
/// ends without needing another navigation or lifecycle event (ADR 0092).
#[test]
fn human_pause_withholds_model_load_state_and_url_waits_until_release() {
    use std::future::Future as _;
    use std::task::{Context, Waker};

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-1".to_owned()));
        let events = started(cell.subscribe(), &driver, &live);
        let deadline = || {
            events
                .wait_deadline(Some(Some(30_000)))
                .expect("invariant: thirty seconds is a valid wait")
        };
        let pattern =
            || UrlPattern::glob("https://login.test/done*").expect("invariant: a valid glob");

        let ran = async {
            let frame_id = driver.main_frame().as_str().to_owned();
            // Commit an in-progress non-blank navigation first (without `load`)
            // so `Document::blank()`'s initial `load = true` is cleared before
            // arming `model_load_before`.
            commit_in_progress_navigation(&mut played, &events, &frame_id).await;

            // Arm model waits BEFORE the Human pause starts (S2 & S3).
            let model_load_before =
                events.wait_for_load_state_for(LoadState::Load, deadline(), true);
            let model_url =
                events.wait_for_url_for(pattern(), LoadState::DomContentLoaded, deadline(), true);
            let program_load = events.wait_for_load_state_for(LoadState::Load, deadline(), false);
            let program_url =
                events.wait_for_url_for(pattern(), LoadState::DomContentLoaded, deadline(), false);
            tokio::pin!(model_load_before, model_url);

            let mut cx = Context::from_waker(Waker::noop());
            assert!(
                model_load_before.as_mut().poll(&mut cx).is_pending(),
                "model wait_for_load_state must be pending before the pause begins"
            );

            let hold = events.hold_for_human_pause();
            assert!(
                played
                    .send(&[
                        frame_navigated_event(
                            &frame_id,
                            "loader-pause-1",
                            "https://login.test/done"
                        ),
                        lifecycle_event(&frame_id, "loader-pause-1", "DOMContentLoaded", 1.0),
                        lifecycle_event(&frame_id, "loader-pause-1", "load", 2.0),
                    ])
                    .await
            );

            // Program waits resolve during the pause once the events arrive.
            program_url
                .await
                .expect("program URL wait resolves during pause");
            program_load
                .await
                .expect("program load-state wait resolves during pause");

            // A model load-state wait armed DURING the pause (when `load` is
            // already reached) must also stay pending until release.
            let model_load_during =
                events.wait_for_load_state_for(LoadState::Load, deadline(), true);
            tokio::pin!(model_load_during);

            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            assert!(
                model_load_before.as_mut().poll(&mut cx).is_pending(),
                "model wait_for_load_state armed before pause must stay pending while paused"
            );
            assert!(
                model_load_during.as_mut().poll(&mut cx).is_pending(),
                "model wait_for_load_state armed during pause must stay pending while paused"
            );
            assert!(
                model_url.as_mut().poll(&mut cx).is_pending(),
                "model wait_for_url must stay pending while paused"
            );

            // Ending the pause releases all withheld model waits with no
            // further navigation or lifecycle event.
            let _ = hold.finish();
            model_load_before
                .await
                .expect("model wait_for_load_state armed before pause resolves on release");
            model_load_during
                .await
                .expect("model wait_for_load_state armed during pause resolves on release");
            model_url
                .await
                .expect("model wait_for_url resolves on pause release");
        };

        tokio::select! {
            biased;
            () = ran => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }
        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}

/// Two `Network.requestWillBeSent` events for a single redirected request: the
/// initial hop to `from_url` and the redirected hop to `to_url` carrying its
/// 302 `redirectResponse`.
fn redirect_events(frame_id: &str, request_id: &str, from_url: &str, to_url: &str) -> [Value; 2] {
    [
        event(
            "Network.requestWillBeSent",
            json!({
                "requestId": request_id,
                "loaderId": request_id,
                "documentURL": from_url,
                "request": {
                    "url": from_url,
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "High",
                    "referrerPolicy": "strict-origin-when-cross-origin",
                },
                "timestamp": 1.15,
                "wallTime": 1.15,
                "initiator": { "type": "other" },
                "redirectHasExtraInfo": false,
                "type": "Fetch",
                "frameId": frame_id,
            }),
        ),
        event(
            "Network.requestWillBeSent",
            json!({
                "requestId": request_id,
                "loaderId": request_id,
                "documentURL": from_url,
                "request": {
                    "url": to_url,
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "High",
                    "referrerPolicy": "strict-origin-when-cross-origin",
                },
                "timestamp": 1.16,
                "wallTime": 1.16,
                "initiator": { "type": "other" },
                "redirectHasExtraInfo": false,
                "redirectResponse": {
                    "url": from_url,
                    "status": 302,
                    "statusText": "Found",
                    "headers": { "location": to_url },
                    "mimeType": "text/html",
                    "charset": "utf-8",
                    "connectionReused": false,
                    "connectionId": 1.0,
                    "encodedDataLength": 0.0,
                    "securityState": "neutral",
                },
                "type": "Fetch",
                "frameId": frame_id,
            }),
        ),
    ]
}

/// WebSocket lifecycle and frame CDP events for one socket.
fn websocket_cdp_events(request_id: &str) -> [Value; 4] {
    let socket_id = format!("{request_id}-ws");
    [
        event(
            "Network.webSocketCreated",
            json!({
                "requestId": socket_id,
                "url": "wss://example.test/socket",
            }),
        ),
        event(
            "Network.webSocketFrameSent",
            json!({
                "requestId": socket_id,
                "timestamp": 1.3,
                "response": { "opcode": 1.0, "mask": true, "payloadData": "ping" },
            }),
        ),
        event(
            "Network.webSocketFrameReceived",
            json!({
                "requestId": socket_id,
                "timestamp": 1.4,
                "response": { "opcode": 1.0, "mask": false, "payloadData": "pong" },
            }),
        ),
        event(
            "Network.webSocketClosed",
            json!({
                "requestId": socket_id,
                "timestamp": 1.5,
            }),
        ),
    ]
}

/// Every network, WebSocket, lifecycle, console, and uncaught-exception CDP
/// event a page can fire (including a redirect hop).
fn all_page_cdp_events(frame_id: &str, request_id: &str, url: &str) -> Vec<Value> {
    let [sent, response, finished] = network_events(request_id, url, &json!({}), 100.0);
    let [redirect_from, redirect_to] = redirect_events(
        frame_id,
        &format!("{request_id}-redirect"),
        &format!("{url}/old"),
        &format!("{url}/new"),
    );
    let [ws_created, ws_sent, ws_received, ws_closed] = websocket_cdp_events(request_id);
    vec![
        sent,
        response,
        event(
            "Network.dataReceived",
            json!({
                "requestId": request_id,
                "timestamp": 0.5,
                "dataLength": 100,
                "encodedDataLength": 100,
            }),
        ),
        finished,
        redirect_from,
        redirect_to,
        event(
            "Network.requestWillBeSent",
            json!({
                "requestId": format!("{request_id}-failed"),
                "loaderId": request_id,
                "documentURL": url,
                "request": {
                    "url": format!("{url}/blocked.png"),
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "Low",
                    "referrerPolicy": "strict-origin-when-cross-origin",
                },
                "timestamp": 1.1,
                "wallTime": 1.1,
                "initiator": { "type": "parser" },
                "redirectHasExtraInfo": false,
                "type": "Image",
                "frameId": frame_id,
            }),
        ),
        event(
            "Network.loadingFailed",
            json!({
                "requestId": format!("{request_id}-failed"),
                "timestamp": 1.2,
                "type": "Image",
                "errorText": "net::ERR_BLOCKED_BY_CLIENT",
            }),
        ),
        ws_created,
        ws_sent,
        ws_received,
        ws_closed,
        event("Page.domContentEventFired", json!({ "timestamp": 1.6 })),
        event("Page.loadEventFired", json!({ "timestamp": 1.7 })),
        event(
            "Runtime.consoleAPICalled",
            json!({
                "type": "log",
                "args": [{ "type": "string", "value": "unheard console line" }],
                "executionContextId": 1,
                "timestamp": 1.0e15,
            }),
        ),
        event(
            "Runtime.exceptionThrown",
            json!({
                "timestamp": 1.0e15,
                "exceptionDetails": {
                    "exceptionId": 1,
                    "text": "Uncaught Error: unheard",
                    "lineNumber": 1,
                    "columnNumber": 1,
                },
            }),
        ),
    ]
}

/// A page with no `page.on` listener formats and encodes no page event across
/// every network (including redirects), WebSocket, lifecycle, console,
/// exception, close, and popup event (ADR 0140's `C1.page_events_no_listener`,
/// #2374).
/// Covers: story:5-48
#[test]
fn a_page_with_no_listener_formats_and_encodes_no_page_event() {
    use goodfetch_counted_work::Row;
    use goodfetch_protocol::page::events::PAGE_CLOSE;
    use goodfetch_protocol::page::session_pages::{PAGE_POPUP, PagePopup};
    use goodfetch_protocol::page::{PageOpened, SessionId};

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-unheard".to_owned()));
        let events = started(cell.subscribe(), &driver, &live);
        let work = live.run.identity.metrics().counted_work().clone();
        let encodes_before = work.read(Row::MessageEncodes);
        let formatted_before = work.read(Row::PageEventsNoListener);

        let ran = async {
            let mut batch = all_page_cdp_events(replay::FRAME, "req-1", "https://example.test/");
            batch.push(main_frame_navigated("req-1", "https://example.test/"));
            batch.push(lifecycle_event(
                replay::FRAME,
                "req-1",
                "DOMContentLoaded",
                1.8,
            ));
            assert!(played.send(&batch).await);
            // Wait until the trailing main-frame navigation reaches
            // DOMContentLoaded so every event before it has passed through
            // `take_in`.
            let deadline = events
                .wait_deadline(Some(Some(30_000)))
                .expect("invariant: thirty seconds is a valid wait");
            events
                .wait_for_url(
                    UrlPattern::glob("https://example.test/").expect("invariant: valid glob"),
                    LoadState::DomContentLoaded,
                    deadline,
                )
                .await
                .expect("document advances");

            events.publish_end(PageEventName::Close, &PAGE_CLOSE);
            let mut popup_built = false;
            events.publish(PageEventName::Popup, &PAGE_POPUP, || {
                popup_built = true;
                PagePopup {
                    page_id: PageId("page-unheard".to_owned()),
                    popup: PageOpened {
                        page_id: PageId("popup-1".to_owned()),
                        session_id: SessionId("session-1".to_owned()),
                    },
                }
            });
            assert!(
                !popup_built,
                "publish must not build a payload when no listener is armed"
            );
        };

        tokio::select! {
            biased;
            () = ran => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }
        assert_eq!(work.read(Row::PageEventsNoListener), formatted_before);
        assert_eq!(work.read(Row::MessageEncodes), encodes_before);

        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}

/// Arming one `page.on` listener counts and encodes only events of that kind,
/// leaving un-listened events (including `page_error` while `Runtime` is on
/// and `console` once the listener drops) unformatted and uncounted (#2374).
/// Covers: story:5-48
#[test]
fn a_page_with_one_listener_formats_and_counts_only_its_listened_events() {
    use goodfetch_counted_work::Row;

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-console".to_owned()));
        let events = started(cell.subscribe(), &driver, &live);
        let work = live.run.identity.metrics().counted_work().clone();
        let encodes_before = work.read(Row::MessageEncodes);
        let formatted_before = work.read(Row::PageEventsNoListener);

        let ran = async {
            let mut console = events.listen(PageEventName::Console, false);
            let enable = played.command().await;
            assert_eq!(enable["method"], "Runtime.enable", "{enable}");
            assert!(played.send(&[answer(&enable, json!({}))]).await);

            let mut first = all_page_cdp_events(replay::FRAME, "req-1", "https://example.test/1");
            first.push(main_frame_navigated("req-1", "https://example.test/1"));
            first.push(lifecycle_event(
                replay::FRAME,
                "req-1",
                "DOMContentLoaded",
                1.8,
            ));
            assert!(played.send(&first).await);

            let heard = console
                .heard()
                .await
                .expect("console listener receives log");
            assert_eq!(heard["text"], "unheard console line");
            let deadline = events
                .wait_deadline(Some(Some(30_000)))
                .expect("invariant: thirty seconds is a valid wait");
            events
                .wait_for_url(
                    UrlPattern::glob("https://example.test/1").expect("invariant: valid glob"),
                    LoadState::DomContentLoaded,
                    deadline,
                )
                .await
                .expect("first document advances");

            assert_eq!(work.read(Row::PageEventsNoListener), formatted_before + 1);
            assert_eq!(work.read(Row::MessageEncodes), encodes_before + 1);

            // Drop the console listener while `Runtime` stays enabled: later
            // console and exception events must not be formatted or encoded.
            drop(console);
            let mut second = all_page_cdp_events(replay::FRAME, "req-2", "https://example.test/2");
            second.push(main_frame_navigated("req-2", "https://example.test/2"));
            second.push(lifecycle_event(
                replay::FRAME,
                "req-2",
                "DOMContentLoaded",
                1.8,
            ));
            assert!(played.send(&second).await);
            let deadline = events
                .wait_deadline(Some(Some(30_000)))
                .expect("invariant: thirty seconds is a valid wait");
            events
                .wait_for_url(
                    UrlPattern::glob("https://example.test/2").expect("invariant: valid glob"),
                    LoadState::DomContentLoaded,
                    deadline,
                )
                .await
                .expect("second document advances");

            assert_eq!(work.read(Row::PageEventsNoListener), formatted_before + 1);
            assert_eq!(work.read(Row::MessageEncodes), encodes_before + 1);
        };

        tokio::select! {
            biased;
            () = ran => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }
        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}

/// On a redirect hop with only a `request_finished` listener armed (no
/// `response` listener, observer, or waiter), only the prior hop's
/// `request_finished` event is formatted and encoded (#2374).
/// Covers: story:5-48
#[test]
fn redirect_hop_with_request_finished_listener_only_emits_prior_hop() {
    use goodfetch_counted_work::Row;

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-redirect".to_owned()));
        let events = started(cell.subscribe(), &driver, &live);
        let work = live.run.identity.metrics().counted_work().clone();
        let encodes_before = work.read(Row::MessageEncodes);
        let formatted_before = work.read(Row::PageEventsNoListener);

        let ran = async {
            let mut finished = events.listen(PageEventName::RequestFinished, false);
            let [first_hop, second_hop] = redirect_events(
                replay::FRAME,
                "req-redir",
                "https://example.test/from",
                "https://example.test/to",
            );
            assert!(
                played
                    .send(&[
                        first_hop,
                        second_hop,
                        main_frame_navigated("loader-redir", "https://example.test/done"),
                        lifecycle_event(replay::FRAME, "loader-redir", "DOMContentLoaded", 1.8),
                    ])
                    .await
            );

            let heard = finished
                .heard()
                .await
                .expect("request_finished listener receives prior hop");
            assert_eq!(heard["url"], "https://example.test/from");
            assert_eq!(heard["request_id"], "req-redir");

            let deadline = events
                .wait_deadline(Some(Some(30_000)))
                .expect("invariant: thirty seconds is a valid wait");
            events
                .wait_for_url(
                    UrlPattern::glob("https://example.test/done").expect("invariant: valid glob"),
                    LoadState::DomContentLoaded,
                    deadline,
                )
                .await
                .expect("document advances");

            assert_eq!(work.read(Row::PageEventsNoListener), formatted_before + 1);
            assert_eq!(work.read(Row::MessageEncodes), encodes_before + 1);
            let (extra, ended) = finished.taken();
            assert!(extra.is_empty(), "no extra event emitted: {extra:?}");
            assert!(!ended);
        };

        tokio::select! {
            biased;
            () = ran => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }
        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}

/// Reading bodies for a registered response observer counts once per observed
/// response on `C5.observed_body_reads` (both via `Network.getResponseBody` and
/// from staged wire bytes), while unmatched responses and waiter-driven body
/// reads count zero (ADR 0140, #2381).
#[test]
fn response_observer_counts_each_observed_body_read_and_ignores_unmatched() {
    use goodfetch_counted_work::Row;

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-observed".to_owned()));
        #[expect(
            clippy::disallowed_methods,
            reason = "test harness channel collecting finite observations"
        )]
        let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
        let observer = Observer::new(RecordingObserver {
            kept: Kept {
                urls: vec![UrlPattern::glob("https://site.test/observed/*").expect("valid glob")],
                byte_cap: 1024,
            },
            seen: seen_tx,
        });
        let events = started_with_observer(cell.subscribe(), &driver, &live, Some(observer));
        let work = live.run.identity.metrics().counted_work().clone();
        assert_eq!(work.read(Row::ObservedBodyReads), 0);

        let check = async {
            let empty = json!({});
            // 1. Unstaged matching response -> reads via Network.getResponseBody (count = 1).
            let cdp = network_events("req-cdp", "https://site.test/observed/cdp", &empty, 12.0);
            assert!(played.send(&cdp).await);
            let command = played.command().await;
            assert_eq!(command["method"], "Network.getResponseBody");
            let reply = [answer(
                &command,
                json!({ "body": "from-cdp", "base64Encoded": false }),
            )];
            assert!(played.send(&reply).await);
            let (url, body) = seen_rx.recv().await.expect("observer sees cdp response");
            assert_eq!(url, "https://site.test/observed/cdp");
            assert_eq!(body, Some(b"from-cdp".to_vec()));
            assert_eq!(work.read(Row::ObservedBodyReads), 1);

            // 2. Staged matching response -> reads staged bytes without CDP command (count = 2).
            events.bodies().stage(
                "req-staged".to_owned(),
                StagedBody::Whole(Bytes::from_static(b"from-staged")),
            );
            let staged = network_events(
                "req-staged",
                "https://site.test/observed/staged",
                &empty,
                11.0,
            );
            assert!(played.send(&staged).await);
            let (url, body) = seen_rx.recv().await.expect("observer sees staged response");
            assert_eq!(url, "https://site.test/observed/staged");
            assert_eq!(body, Some(b"from-staged".to_vec()));
            assert_eq!(work.read(Row::ObservedBodyReads), 2);

            // 3. Unmatched response -> not observed, and a waiter-driven body
            //    read on it still counts zero on `C5.observed_body_reads`.
            let mut loaded = events.listen(PageEventName::Load, false);
            let mut batch = Vec::from(network_events(
                "req-ignored",
                "https://site.test/other",
                &empty,
                10.0,
            ));
            batch.push(event("Page.loadEventFired", json!({ "timestamp": 2.0 })));
            assert!(played.send(&batch).await);
            assert!(loaded.heard().await.is_some());
            assert_eq!(work.read(Row::ObservedBodyReads), 2);

            let deadline = events
                .wait_deadline(Some(Some(5_000)))
                .expect("invariant: five seconds is a valid wait");
            let (handle, ()) =
                tokio::join!(events.body("req-ignored", Form::Catalog, deadline), async {
                    let command = played.command().await;
                    assert_eq!(command["method"], "Network.getResponseBody");
                    let reply = [answer(
                        &command,
                        json!({ "body": "from-waiter", "base64Encoded": false }),
                    )];
                    assert!(played.send(&reply).await);
                });
            assert!(handle.is_ok(), "waiter body read succeeds: {handle:?}");
            assert_eq!(work.read(Row::ObservedBodyReads), 2);
        };

        tokio::select! {
            biased;
            () = check => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }
        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}

#[derive(Debug)]
struct DetailedObservation {
    url: String,
    method: String,
    request_headers: Vec<(String, String)>,
    request_body: Option<Vec<u8>>,
    resource_type: String,
    is_main_frame_document: bool,
    from_the_network: bool,
    body: Option<Vec<u8>>,
}

#[derive(Debug)]
struct DocumentsOnlyObserver {
    documents: Vec<UrlPattern>,
    seen: mpsc::UnboundedSender<DetailedObservation>,
}

impl ResponseObserver for DocumentsOnlyObserver {
    fn kept(&self) -> Kept {
        Kept {
            urls: Vec::new(),
            byte_cap: 1024,
        }
    }

    fn kept_documents(&self) -> Vec<UrlPattern> {
        self.documents.clone()
    }

    fn on_response(&self, response: &ObservedResponse<'_>, body: Option<&[u8]>) {
        let _ = self.seen.send(DetailedObservation {
            url: response.url.to_owned(),
            method: response.method.to_owned(),
            request_headers: response.request_headers.to_vec(),
            request_body: response.request_body.map(<[u8]>::to_vec),
            resource_type: response.resource_type.to_owned(),
            is_main_frame_document: response.is_main_frame_document,
            from_the_network: response.from_the_network,
            body: body.map(<[u8]>::to_vec),
        });
    }
}

fn typed_network_events(
    request_id: &str,
    url: &str,
    method: &str,
    resource_type: &str,
    frame_id: &str,
    post_data: Option<&str>,
) -> [Value; 3] {
    let mut request = json!({
        "url": url,
        "method": method,
        "headers": { "Accept": "text/html" },
        "initialPriority": "VeryHigh",
        "referrerPolicy": "strict-origin-when-cross-origin",
    });
    if let Some(data) = post_data {
        request["hasPostData"] = json!(true);
        request["postData"] = json!(data);
    }
    [
        event(
            "Network.requestWillBeSent",
            json!({
                "requestId": request_id,
                "loaderId": "loader-1",
                "documentURL": url,
                "request": request,
                "timestamp": 1.0,
                "wallTime": 1.0,
                "initiator": { "type": "other" },
                "redirectHasExtraInfo": false,
                "type": resource_type,
                "frameId": frame_id,
            }),
        ),
        event(
            "Network.responseReceived",
            json!({
                "requestId": request_id,
                "loaderId": "loader-1",
                "timestamp": 1.0,
                "type": resource_type,
                "response": {
                    "url": url,
                    "status": 200,
                    "statusText": "OK",
                    "headers": {},
                    "mimeType": "text/html",
                    "charset": "utf-8",
                    "connectionReused": false,
                    "connectionId": 1.0,
                    "encodedDataLength": 16.0,
                    "securityState": "neutral",
                },
                "hasExtraInfo": false,
                "frameId": frame_id,
            }),
        ),
        event(
            "Network.loadingFinished",
            json!({
                "requestId": request_id,
                "timestamp": 1.0,
                "encodedDataLength": 16.0,
            }),
        ),
    ]
}

/// An observer that keeps only main-frame documents via `kept_documents`
/// leaves `PageBodies::wants_response_body` false for subresources, skips
/// images and iframe documents with zero `C5.observed_body_reads`, delivers
/// request metadata (`method`, `request_headers`, `request_body`,
/// `is_main_frame_document`) for the main document, and drains on
/// `flush_observer` (spec #582, #1037).
#[test]
fn documents_only_observer_skips_subresources_carries_request_fields_and_flushes() {
    use goodfetch_counted_work::Row;

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-docs-only".to_owned()));
        #[expect(
            clippy::disallowed_methods,
            reason = "test harness channel collecting finite observations"
        )]
        let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
        let observer = Observer::new(DocumentsOnlyObserver {
            documents: vec![UrlPattern::glob("").expect("valid glob")],
            seen: seen_tx,
        });
        let events = started_with_observer(cell.subscribe(), &driver, &live, Some(observer));
        let work = live.run.identity.metrics().counted_work().clone();
        assert!(events.bodies().has_response_observers());
        assert!(
            !events
                .bodies()
                .wants_response_body("https://site.test/img.png")
        );

        let check = async {
            // 1. Main-frame document (POST with body) -> observed with full request fields.
            events.bodies().stage(
                "req-doc".to_owned(),
                StagedBody::Whole(Bytes::from_static(b"<html>ok</html>")),
            );
            let doc = typed_network_events(
                "req-doc",
                "https://site.test/page",
                "POST",
                "Document",
                replay::FRAME,
                Some("hello=world"),
            );
            assert!(played.send(&doc).await);

            // 2. Image subresource on main frame -> NOT observed (0 body reads).
            let img = typed_network_events(
                "req-img",
                "https://site.test/img.png",
                "GET",
                "Image",
                replay::FRAME,
                None,
            );
            assert!(played.send(&img).await);

            // 3. Iframe document -> NOT observed (0 body reads).
            let mut batch = Vec::from(typed_network_events(
                "req-iframe",
                "https://site.test/embed",
                "GET",
                "Document",
                "subframe-1",
                None,
            ));
            batch.push(event("Page.loadEventFired", json!({ "timestamp": 2.0 })));
            let mut loaded = events.listen(PageEventName::Load, false);
            assert!(played.send(&batch).await);
            assert!(loaded.heard().await.is_some());

            // Flushing waits until the observer finishes every queued response.
            events.flush_observer().await;

            let got = seen_rx
                .try_recv()
                .expect("observer must receive main document");
            assert_eq!(got.url, "https://site.test/page");
            assert_eq!(got.method, "POST");
            assert_eq!(
                got.request_headers,
                vec![("accept".to_owned(), "text/html".to_owned())]
            );
            assert_eq!(got.request_body, Some(b"hello=world".to_vec()));
            assert_eq!(got.resource_type, "document");
            assert!(got.is_main_frame_document);
            assert!(got.from_the_network);
            assert_eq!(got.body, Some(b"<html>ok</html>".to_vec()));
            assert!(
                seen_rx.try_recv().is_err(),
                "subresources and iframes must not be observed"
            );
            assert_eq!(work.read(Row::ObservedBodyReads), 1);
        };

        tokio::select! {
            biased;
            () = check => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }
        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}

fn redirected_document_events(loader: &str, first_url: &str, final_url: &str) -> Vec<Value> {
    vec![
        event(
            "Network.requestWillBeSent",
            json!({
                "requestId": loader,
                "loaderId": loader,
                "documentURL": first_url,
                "request": {
                    "url": first_url,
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
                "frameId": replay::FRAME,
            }),
        ),
        event(
            "Network.requestWillBeSent",
            json!({
                "requestId": loader,
                "loaderId": loader,
                "documentURL": final_url,
                "request": {
                    "url": final_url,
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "VeryHigh",
                    "referrerPolicy": "strict-origin-when-cross-origin",
                },
                "timestamp": 1.1,
                "wallTime": 1.1,
                "initiator": { "type": "other" },
                "redirectHasExtraInfo": false,
                "redirectResponse": {
                    "url": first_url,
                    "status": 302,
                    "statusText": "Found",
                    "headers": { "Location": final_url },
                    "mimeType": "text/plain",
                    "charset": "",
                    "connectionReused": false,
                    "connectionId": 1.0,
                    "encodedDataLength": 0.0,
                    "securityState": "neutral",
                },
                "type": "Document",
                "frameId": replay::FRAME,
            }),
        ),
        event(
            "Network.responseReceived",
            json!({
                "requestId": loader,
                "loaderId": loader,
                "timestamp": 1.2,
                "type": "Document",
                "response": {
                    "url": final_url,
                    "status": 200,
                    "statusText": "OK",
                    "headers": { "Content-Type": "text/html" },
                    "mimeType": "text/html",
                    "charset": "utf-8",
                    "connectionReused": false,
                    "connectionId": 2.0,
                    "encodedDataLength": 32.0,
                    "securityState": "neutral",
                },
                "hasExtraInfo": false,
                "frameId": replay::FRAME,
            }),
        ),
        frame_navigated_event(replay::FRAME, loader, final_url),
        lifecycle_event(replay::FRAME, loader, "load", 1.3),
    ]
}

/// An unjudged main-frame document that arrived after an HTTP 302 redirect
/// carries its `ResponseRedirect` hops on `PageResponse::redirect_chain` so
/// `BlockClassifier` classifies paywall redirects on click-driven and waited
/// navigations identically to `page.goto` (ADRs 0045 and 0088; #712).
#[test]
fn unjudged_redirected_document_carries_its_redirect_chain() {
    use goodfetch_protocol::page::ResponseRedirect;

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-1".to_owned()));
        let events = started(cell.subscribe(), &driver, &live);

        let check = async {
            let loader = "loader-paywall";
            let first_url = "https://publisher.test/article";
            let final_url = "https://tollbit.publisher.test/article";
            let batch = redirected_document_events(loader, first_url, final_url);
            let deadline = events
                .wait_deadline(Some(Some(30_000)))
                .expect("invariant: thirty seconds is a valid wait");
            let waited = events.wait_for_url_for(
                UrlPattern::glob("https://tollbit.publisher.test/*")
                    .expect("invariant: valid glob"),
                LoadState::Load,
                deadline,
                false,
            );
            assert!(played.send(&batch).await);
            waited.await.expect("redirected document commits and loads");

            let (response, _received, requested) = events
                .take_unjudged()
                .expect("redirected document is available for judgement");
            assert_eq!(requested, first_url);
            assert_eq!(response.url, final_url);
            assert_eq!(response.status, 200);
            assert_eq!(
                response.redirect_chain,
                vec![ResponseRedirect {
                    url: first_url.to_owned(),
                    status: 302,
                    refresh: false,
                }]
            );
        };

        tokio::select! {
            biased;
            () = check => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }
        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}

fn oopif_file_chooser_child() -> Child {
    Child {
        kind: ChildKind::Frame,
        parent: TargetSession(replay::SESSION.to_owned()),
        session: TargetSession(IFRAME.to_owned()),
        target: "iframe-fc".to_owned(),
        url: "https://cross-origin.test/".to_owned(),
        gone: CancellationToken::new(),
    }
}

fn main_file_chooser_opened(backend_node_id: i64) -> Value {
    event(
        "Page.fileChooserOpened",
        json!({
            "frameId": replay::FRAME,
            "mode": "selectSingle",
            "backendNodeId": backend_node_id,
        }),
    )
}

/// An arm failure resets file-chooser interception state so a retry succeeds,
/// out-of-process iframe `Page.fileChooserOpened` events reach `page.file_chooser`
/// listeners with the OOPIF session attached, and `take_file_chooser` consumes a
/// handle once.
#[test]
fn file_chooser_oopif_arm_failure_recovers_and_handle_is_single_use() {
    use goodfetch_protocol::page::files::FileChooserId;

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-fc".to_owned()));
        let events = started(cell.subscribe(), &driver, &live);

        let scenario = async {
            let child = oopif_file_chooser_child();
            let (held, ()) = tokio::join!((events.frames())(&child), async {
                let cmd = played.command().await;
                assert_eq!(cmd["method"], "Network.enable");
                assert!(played.send(&[answered_on_its_session(&cmd)]).await);
            });
            assert!(held);

            // 1. Arm failure resets `file_chooser_intercepting` so a subsequent listener retries.
            let failed_listener = events.listen(PageEventName::FileChooser, false);
            let fail_cmd = played.command().await;
            assert_eq!(fail_cmd["method"], "Page.setInterceptFileChooserDialog");
            assert_eq!(fail_cmd["params"]["enabled"], json!(true));
            assert!(
                played
                    .send(&[json!({
                        "id": fail_cmd["id"],
                        "sessionId": fail_cmd["sessionId"],
                        "error": { "code": -32000, "message": "temporary refusal" },
                    })])
                    .await
            );
            if let Some(arming) = events.arming() {
                arming.await;
            }
            drop(failed_listener);

            // 2. Second listener retries arming on both main session and OOPIF.
            let mut listener = events.listen(PageEventName::FileChooser, false);
            let mut armed_commands = Vec::new();
            for _ in 0..2 {
                let cmd = played.command().await;
                assert_eq!(cmd["method"], "Page.setInterceptFileChooserDialog");
                assert_eq!(cmd["params"]["enabled"], json!(true));
                armed_commands.push(cmd["sessionId"].clone());
                assert!(played.send(&[answered_on_its_session(&cmd)]).await);
            }
            assert_eq!(armed_commands, vec![json!(replay::SESSION), json!(IFRAME)]);
            if let Some(arming) = events.arming() {
                arming.await;
            }

            // 3. OOPIF `Page.fileChooserOpened` reaches `page.file_chooser` with OOPIF session.
            assert!(
                played
                    .send(&[json!({
                        "method": "Page.fileChooserOpened",
                        "sessionId": IFRAME,
                        "params": {
                            "frameId": "iframe-frame",
                            "mode": "selectMultiple",
                            "backendNodeId": 42,
                        },
                    })])
                    .await
            );
            let heard = listener
                .heard()
                .await
                .expect("OOPIF file_chooser event must be emitted");
            assert_eq!(heard["is_multiple"], json!(true));
            let oopif_id = FileChooserId(heard["file_chooser_id"].as_str().unwrap().to_owned());
            let taken = events
                .take_file_chooser(&oopif_id)
                .expect("OOPIF chooser must be registered");
            assert_eq!(taken.session, Some(TargetSession(IFRAME.to_owned())));
            assert_eq!(taken.backend_node_id, Some(42));
            assert!(taken.is_multiple);
            assert!(events.take_file_chooser(&oopif_id).is_none());
        };

        tokio::select! {
            biased;
            () = scenario => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }
        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}

/// Main-frame navigation clears pending file choosers, and dropping the last
/// `file_chooser` listener disarms interception on page and OOPIF and stops
/// recording new choosers.
#[test]
fn file_chooser_oopif_clears_on_navigation_and_disarms_on_drop() {
    use goodfetch_protocol::page::files::FileChooserId;

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-fc".to_owned()));
        let events = started(cell.subscribe(), &driver, &live);

        let scenario = async {
            let child = oopif_file_chooser_child();
            let (held, ()) = tokio::join!((events.frames())(&child), async {
                let cmd = played.command().await;
                assert_eq!(cmd["method"], "Network.enable");
                assert!(played.send(&[answered_on_its_session(&cmd)]).await);
            });
            assert!(held);

            let mut listener = events.listen(PageEventName::FileChooser, false);
            for _ in 0..2 {
                let cmd = played.command().await;
                assert_eq!(cmd["method"], "Page.setInterceptFileChooserDialog");
                assert_eq!(cmd["params"]["enabled"], json!(true));
                assert!(played.send(&[answered_on_its_session(&cmd)]).await);
            }
            if let Some(arming) = events.arming() {
                arming.await;
            }

            // 1. Main-frame navigation invalidates pending file choosers.
            assert!(played.send(&[main_file_chooser_opened(99)]).await);
            let before_nav = listener.heard().await.expect("main-frame file_chooser");
            let stale_id =
                FileChooserId(before_nav["file_chooser_id"].as_str().unwrap().to_owned());
            assert!(events.file_chooser(&stale_id).is_some());

            let mut loaded = events.listen(PageEventName::Load, false);
            let nav_events = [
                frame_navigated_event(replay::FRAME, "loader-2", "https://login.test/next"),
                event("Page.loadEventFired", json!({ "timestamp": 3.0 })),
            ];
            assert!(played.send(&nav_events).await);
            assert!(loaded.heard().await.is_some());
            assert!(events.file_chooser(&stale_id).is_none());

            // 2. Dropping the last listener disarms main + OOPIF and stops recording.
            drop(listener);
            let mut disarmed = Vec::new();
            for _ in 0..2 {
                let cmd = played.command().await;
                assert_eq!(cmd["method"], "Page.setInterceptFileChooserDialog");
                assert_eq!(cmd["params"]["enabled"], json!(false));
                disarmed.push(cmd["sessionId"].clone());
                assert!(played.send(&[answered_on_its_session(&cmd)]).await);
            }
            assert_eq!(disarmed, vec![json!(replay::SESSION), json!(IFRAME)]);
            if let Some(arming) = events.arming() {
                arming.await;
            }
            let after_disarm = [
                main_file_chooser_opened(101),
                event("Page.loadEventFired", json!({ "timestamp": 4.0 })),
            ];
            assert!(played.send(&after_disarm).await);
            assert!(loaded.heard().await.is_some());
            let ignored = FileChooserId("page-fc.file-chooser-2".to_owned());
            assert!(events.file_chooser(&ignored).is_none());
        };

        tokio::select! {
            biased;
            () = scenario => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }
        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}

/// `record_document_encoding` updates both the tracked request's response
/// encoding and any already-kept `BodyHandle` in place without re-reading disk,
/// while ignoring unrecognized labels (ADR 0119).
/// Covers: `story:11-85`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test removes the stored body file to prove record_document_encoding never re-reads disk"
)]
fn record_document_encoding_updates_tracked_request_and_kept_handle_without_rereading_disk() {
    const SHIFT_JIS: [u8; 6] = [0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA];

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-1".to_owned()));
        let events = started(cell.subscribe(), &driver, &live);
        let deadline = || {
            events
                .wait_deadline(Some(Some(5_000)))
                .expect("invariant: five seconds is a valid wait")
        };

        let check = async {
            let url = "https://site.test/unlabelled-sjis";
            let waiter = events.wait_for_request_finished(
                Some(UrlPattern::glob("**/unlabelled-sjis").expect("valid glob")),
                Form::Catalog,
                deadline(),
                false,
            );
            events.bodies().stage(
                "req-doc".to_owned(),
                StagedBody::Whole(Bytes::from_static(&SHIFT_JIS)),
            );
            assert!(
                played
                    .send(&network_events(
                        "req-doc",
                        url,
                        &json!({ "Content-Type": "text/html" }),
                        64.0,
                    ))
                    .await
            );

            let exchange = waiter.await.expect("waiter resolves");
            let initial = events
                .kept(&exchange.response.request_id)
                .expect("waiter kept body")
                .expect("body stored");
            assert_eq!(initial.encoding, "UTF-8");

            // Remove the body file from disk: reconciling the kept handle must
            // update `encoding` in memory without re-reading or rewriting disk.
            std::fs::remove_file(&initial.path).expect("remove stored body file");

            // An unrecognized label must not overwrite the kept handle's encoding.
            events.record_document_encoding(&exchange.response.request_id, "no-such-encoding");
            let after_unknown = events
                .kept(&exchange.response.request_id)
                .expect("handle stays kept")
                .expect("handle stays Ok");
            assert_eq!(after_unknown.encoding, "UTF-8");

            // A recognized alias normalizes to canonical WHATWG encoding in place.
            events.record_document_encoding(&exchange.response.request_id, "sjis");
            let reconciled = events
                .body(&exchange.response.request_id, Form::Catalog, deadline())
                .await
                .expect("reconciled handle returned from state.kept");
            assert_eq!(reconciled.encoding, "Shift_JIS");
            assert_eq!(reconciled.path, initial.path);
            assert_eq!(reconciled.body, initial.body);

            let tracked_encoding = lock(&events.shared.state)
                .requests
                .get("req-doc")
                .and_then(|tracked| tracked.response.as_ref())
                .and_then(|response| response.encoding.clone());
            assert_eq!(tracked_encoding.as_deref(), Some("sjis"));
        };

        tokio::select! {
            biased;
            () = check => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }
        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}

/// When `record_document_encoding` runs while `wait_for_request_finished`'s
/// `read_body` is still in flight awaiting `Network.getResponseBody`,
/// `answer_waiters` reconciles `handle.encoding` against the tracked
/// `document.characterSet` under the page state lock before storing into
/// `state.kept` (ADR 0119).
/// Covers: `story:11-85`
#[test]
fn wait_for_request_finished_reconciles_in_flight_body_with_concurrent_document_encoding() {
    use data_encoding::BASE64;

    const SHIFT_JIS: [u8; 6] = [0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA];

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-1".to_owned()));
        let events = started(cell.subscribe(), &driver, &live);
        let deadline = || {
            events
                .wait_deadline(Some(Some(5_000)))
                .expect("invariant: five seconds is a valid wait")
        };

        let check = async {
            let url = "https://site.test/in-flight-sjis";
            let waiter = events.wait_for_request_finished(
                Some(UrlPattern::glob("**/in-flight-sjis").expect("valid glob")),
                Form::Catalog,
                deadline(),
                false,
            );
            assert!(
                played
                    .send(&network_events(
                        "req-race",
                        url,
                        &json!({ "Content-Type": "text/html" }),
                        64.0,
                    ))
                    .await
            );

            // Wait until `answer_waiters` has entered `read_body` and sent
            // `Network.getResponseBody` to CDP, then record `document.characterSet`
            // before answering CDP.
            let command = played.command().await;
            assert_eq!(command["method"], json!("Network.getResponseBody"));
            events.record_document_encoding("req-race", "Shift_JIS");

            assert!(
                played
                    .send(&[answer(
                        &command,
                        json!({
                            "body": BASE64.encode(&SHIFT_JIS),
                            "base64Encoded": true,
                        }),
                    )])
                    .await
            );

            let exchange = waiter.await.expect("waiter resolves");
            let handle = events
                .body(&exchange.response.request_id, Form::Catalog, deadline())
                .await
                .expect("reconciled kept body handle");
            assert_eq!(handle.encoding, "Shift_JIS");
            assert_eq!(read_body_handle(&live, &handle).await, SHIFT_JIS);
        };

        tokio::select! {
            biased;
            () = check => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }
        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}

/// `PageEvents::body` (`ended_body`) resolves canonical `BodyHandle.encoding`
/// from `Content-Type` charsets, HTML `<meta>` prescans, and recorded
/// `document.characterSet` (ADR 0119).
/// Covers: `story:11-85`
#[test]
fn ended_body_resolves_canonical_encoding_from_headers_meta_and_document_encoding() {
    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-1".to_owned()));
        let events = started(cell.subscribe(), &driver, &live);
        let deadline = || {
            events
                .wait_deadline(Some(Some(5_000)))
                .expect("invariant: five seconds is a valid wait")
        };

        let check = async {
            let mut loaded = events.listen(PageEventName::Load, false);
            events.bodies().stage(
                "req-header".to_owned(),
                StagedBody::Whole(Bytes::from_static(&[0x93, 0xFA])),
            );
            events.bodies().stage(
                "req-meta".to_owned(),
                StagedBody::Whole(Bytes::from_static(
                    b"<!doctype html><meta charset=\"windows-1252\"><p>\xe9</p>",
                )),
            );
            events.bodies().stage(
                "req-ced".to_owned(),
                StagedBody::Whole(Bytes::from_static(&[0x93, 0xFA])),
            );
            let mut batch = Vec::new();
            batch.extend(network_events(
                "req-header",
                "https://site.test/header",
                &json!({ "Content-Type": "text/plain; charset=sjis" }),
                2.0,
            ));
            batch.extend(network_events(
                "req-meta",
                "https://site.test/meta",
                &json!({ "Content-Type": "text/html" }),
                53.0,
            ));
            batch.extend(network_events(
                "req-ced",
                "https://site.test/ced",
                &json!({ "Content-Type": "text/html; charset=utf-8" }),
                2.0,
            ));
            batch.push(event("Page.loadEventFired", json!({ "timestamp": 2.0 })));
            assert!(played.send(&batch).await);
            assert!(loaded.heard().await.is_some());

            events.record_document_encoding("req-ced", "Shift_JIS");

            let header_handle = events
                .body("req-header", Form::Catalog, deadline())
                .await
                .expect("header body");
            assert_eq!(header_handle.encoding, "Shift_JIS");

            let meta_handle = events
                .body("req-meta", Form::Catalog, deadline())
                .await
                .expect("meta body");
            assert_eq!(meta_handle.encoding, "windows-1252");

            let ced_handle = events
                .body("req-ced", Form::Catalog, deadline())
                .await
                .expect("ced body");
            assert_eq!(ced_handle.encoding, "Shift_JIS");
        };

        tokio::select! {
            biased;
            () = check => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }
        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}

/// `Refusals::expect_fetch_guard` refcounts overlapping external attachments
/// (`page.lend` / `page.new_cdp_session`) and clears `is_fetch_expected()` when
/// all guards drop without affecting permanent `expect_fetch()`.
#[test]
fn refusals_expect_fetch_guard_refcounts_and_clears_on_drop() {
    let refusals = Refusals::default();
    assert!(!refusals.is_fetch_expected());

    let guard_a = refusals.expect_fetch_guard();
    assert!(refusals.is_fetch_expected());
    let guard_b = refusals.expect_fetch_guard();
    assert!(refusals.is_fetch_expected());

    drop(guard_a);
    assert!(
        refusals.is_fetch_expected(),
        "second attachment still open must keep fetch_expected active"
    );
    drop(guard_b);
    assert!(
        !refusals.is_fetch_expected(),
        "dropping all external attachment guards must clear fetch_expected"
    );

    // Permanent Fetch interception remains active after external guards drop.
    refusals.expect_fetch();
    let guard_c = refusals.expect_fetch_guard();
    drop(guard_c);
    assert!(refusals.is_fetch_expected());
}

/// Ungated requests are flagged on `finish_redirected_hop` and `failed_request`
/// while an external attachment guard is held, and subsequent requests after
/// detach do NOT leak `ungated: true`.
#[test]
fn ungated_flag_recorded_on_failed_request_and_redirect_hop_and_cleared_after_detach() {
    use goodfetch_engine::run_trace::{TimelineRead, read_timeline};
    use goodfetch_protocol::run_trace::TimelineKind;

    let env = TestEnv::new();
    let run_folder = runtime().block_on(async {
        let mut settings = serde_json::Map::new();
        settings.insert(
            "trace".to_owned(),
            json!({ "keep": "always", "frame_interval": 0 }),
        );
        let (live, mut engine) = LiveRun::start_with_settings(&env, settings).await;
        let folder = live.run.identity.folder().to_path_buf();
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-ungated".to_owned()));
        let refusals = Refusals::default();
        let events = PageEvents::start(
            cell.subscribe(),
            driver.clone(),
            crate::sessions::events_run(&live.run),
            live.events.clone(),
            refusals.clone(),
            Deadline::of_resolved(
                live.run.identity.settings().map(RunSettings::resolved),
                &TIMEOUT_WAIT,
            ),
            PageEventsOptions::default(),
        );

        let check = async {
            let mut loaded = events.listen(PageEventName::Load, false);
            let guard = refusals.expect_fetch_guard();

            // 1. Ungated redirect hop (`req-redir`) + final response.
            let redir_batch = vec![
                event(
                    "Network.requestWillBeSent",
                    json!({
                        "requestId": "req-redir",
                        "loaderId": "loader-r",
                        "documentURL": "https://site.test/start-redir",
                        "request": {
                            "url": "https://site.test/start-redir",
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
                        "frameId": replay::FRAME,
                    }),
                ),
                event(
                    "Network.requestWillBeSent",
                    json!({
                        "requestId": "req-redir",
                        "loaderId": "loader-r",
                        "documentURL": "https://site.test/end-redir",
                        "request": {
                            "url": "https://site.test/end-redir",
                            "method": "GET",
                            "headers": {},
                            "initialPriority": "VeryHigh",
                            "referrerPolicy": "strict-origin-when-cross-origin",
                        },
                        "redirectResponse": {
                            "url": "https://site.test/start-redir",
                            "status": 302,
                            "statusText": "Found",
                            "headers": { "Location": "https://site.test/end-redir" },
                            "mimeType": "text/plain",
                            "charset": "",
                            "connectionReused": false,
                            "connectionId": 1,
                            "encodedDataLength": 0.0,
                            "securityState": "secure",
                        },
                        "timestamp": 1.1,
                        "wallTime": 1.1,
                        "initiator": { "type": "other" },
                        "redirectHasExtraInfo": false,
                        "type": "Document",
                        "frameId": replay::FRAME,
                    }),
                ),
                event(
                    "Network.responseReceived",
                    json!({
                        "requestId": "req-redir",
                        "loaderId": "loader-r",
                        "timestamp": 1.2,
                        "type": "Document",
                        "response": {
                            "url": "https://site.test/end-redir",
                            "status": 200,
                            "statusText": "OK",
                            "headers": { "Content-Type": "text/html" },
                            "mimeType": "text/html",
                            "charset": "utf-8",
                            "connectionReused": false,
                            "connectionId": 1,
                            "encodedDataLength": 10.0,
                            "securityState": "secure",
                        },
                        "frameId": replay::FRAME,
                        "hasExtraInfo": false,
                    }),
                ),
                event(
                    "Network.loadingFinished",
                    json!({
                        "requestId": "req-redir",
                        "timestamp": 1.3,
                        "encodedDataLength": 10.0,
                    }),
                ),
                // 2. Ungated failed request (`req-fail-ungated`).
                event(
                    "Network.requestWillBeSent",
                    json!({
                        "requestId": "req-fail-ungated",
                        "loaderId": "loader-r",
                        "documentURL": "https://site.test/end-redir",
                        "request": {
                            "url": "https://site.test/fail-ungated",
                            "method": "GET",
                            "headers": {},
                            "initialPriority": "High",
                            "referrerPolicy": "strict-origin-when-cross-origin",
                        },
                        "timestamp": 1.4,
                        "wallTime": 1.4,
                        "initiator": { "type": "other" },
                        "redirectHasExtraInfo": false,
                        "type": "Fetch",
                        "frameId": replay::FRAME,
                    }),
                ),
                event(
                    "Network.loadingFailed",
                    json!({
                        "requestId": "req-fail-ungated",
                        "timestamp": 1.5,
                        "type": "Fetch",
                        "errorText": "net::ERR_CONNECTION_REFUSED",
                    }),
                ),
                // 3. Gated failed request (`req-fail-gated`).
                event(
                    "Network.requestWillBeSent",
                    json!({
                        "requestId": "req-fail-gated",
                        "loaderId": "loader-r",
                        "documentURL": "https://site.test/end-redir",
                        "request": {
                            "url": "https://site.test/fail-gated",
                            "method": "GET",
                            "headers": {},
                            "initialPriority": "High",
                            "referrerPolicy": "strict-origin-when-cross-origin",
                        },
                        "timestamp": 1.6,
                        "wallTime": 1.6,
                        "initiator": { "type": "other" },
                        "redirectHasExtraInfo": false,
                        "type": "Fetch",
                        "frameId": replay::FRAME,
                    }),
                ),
                event(
                    "Network.loadingFailed",
                    json!({
                        "requestId": "req-fail-gated",
                        "timestamp": 1.7,
                        "type": "Fetch",
                        "errorText": "net::ERR_ABORTED",
                    }),
                ),
                event("Page.loadEventFired", json!({ "timestamp": 1.8 })),
            ];
            refusals.mark_gated("req-fail-gated");
            assert!(played.send(&redir_batch).await);
            assert!(loaded.heard().await.is_some());

            // Detach external session guard, then send normal + failed requests.
            drop(guard);
            let mut after_batch = Vec::new();
            after_batch.extend(network_events(
                "req-after-detach",
                "https://site.test/after-detach",
                &json!({ "Content-Type": "text/html" }),
                12.0,
            ));
            after_batch.push(event(
                "Network.requestWillBeSent",
                json!({
                    "requestId": "req-fail-after-detach",
                    "loaderId": "loader-2",
                    "documentURL": "https://site.test/after-detach",
                    "request": {
                        "url": "https://site.test/fail-after-detach",
                        "method": "GET",
                        "headers": {},
                        "initialPriority": "High",
                        "referrerPolicy": "strict-origin-when-cross-origin",
                    },
                    "timestamp": 2.1,
                    "wallTime": 2.1,
                    "initiator": { "type": "other" },
                    "redirectHasExtraInfo": false,
                    "type": "Fetch",
                    "frameId": replay::FRAME,
                }),
            ));
            after_batch.push(event(
                "Network.loadingFailed",
                json!({
                    "requestId": "req-fail-after-detach",
                    "timestamp": 2.2,
                    "type": "Fetch",
                    "errorText": "net::ERR_FAILED",
                }),
            ));
            after_batch.push(event("Page.loadEventFired", json!({ "timestamp": 2.3 })));
            assert!(played.send(&after_batch).await);
            assert!(loaded.heard().await.is_some());
            let _ = live.run.trace.flush_segments_snapshot().await;
        };

        tokio::select! {
            biased;
            () = check => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }
        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
        folder
    });

    let timeline = read_timeline(TimelineRead {
        run_folder: &run_folder,
        indexed_segments: &[],
        no_trace: None,
        run_ended: true,
        after: None,
        limit: Some(50),
        kinds: Some(&[TimelineKind::Network]),
    })
    .expect("read network timeline");

    let find = |url: &str| {
        timeline
            .steps
            .iter()
            .find(|s| s.url.as_deref() == Some(url))
            .unwrap_or_else(|| panic!("missing network step `{url}`: {:?}", timeline.steps))
    };

    assert_eq!(find("https://site.test/start-redir").ungated, Some(true));
    let end_redir = find("https://site.test/end-redir");
    assert_eq!(end_redir.ungated, Some(true));
    assert_eq!(end_redir.status, Some(200));
    assert_eq!(find("https://site.test/fail-ungated").ungated, Some(true));
    assert_eq!(find("https://site.test/fail-gated").ungated, None);
    assert_eq!(find("https://site.test/after-detach").ungated, None);
    assert_eq!(find("https://site.test/fail-after-detach").ungated, None);
}

fn redirect_hop_batch(request_id: &str, hop0_url: &str, hop1_url: &str) -> Vec<Value> {
    vec![
        event(
            "Network.requestWillBeSent",
            json!({
                "requestId": request_id,
                "loaderId": format!("loader-{request_id}"),
                "documentURL": hop0_url,
                "request": {
                    "url": hop0_url,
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
                "frameId": replay::FRAME,
            }),
        ),
        event(
            "Network.requestWillBeSent",
            json!({
                "requestId": request_id,
                "loaderId": format!("loader-{request_id}"),
                "documentURL": hop1_url,
                "request": {
                    "url": hop1_url,
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "VeryHigh",
                    "referrerPolicy": "strict-origin-when-cross-origin",
                },
                "redirectResponse": {
                    "url": hop0_url,
                    "status": 302,
                    "statusText": "Found",
                    "headers": { "Location": hop1_url },
                    "mimeType": "text/plain",
                    "charset": "",
                    "connectionReused": false,
                    "connectionId": 1,
                    "encodedDataLength": 0.0,
                    "securityState": "secure",
                },
                "timestamp": 1.1,
                "wallTime": 1.1,
                "initiator": { "type": "other" },
                "redirectHasExtraInfo": false,
                "type": "Document",
                "frameId": replay::FRAME,
            }),
        ),
        event(
            "Network.responseReceived",
            json!({
                "requestId": request_id,
                "loaderId": format!("loader-{request_id}"),
                "timestamp": 1.2,
                "type": "Document",
                "response": {
                    "url": hop1_url,
                    "status": 200,
                    "statusText": "OK",
                    "headers": { "Content-Type": "text/html" },
                    "mimeType": "text/html",
                    "charset": "utf-8",
                    "connectionReused": false,
                    "connectionId": 1,
                    "encodedDataLength": 10.0,
                    "securityState": "secure",
                },
                "frameId": replay::FRAME,
                "hasExtraInfo": false,
            }),
        ),
        event(
            "Network.loadingFinished",
            json!({
                "requestId": request_id,
                "timestamp": 1.3,
                "encodedDataLength": 10.0,
            }),
        ),
        event("Page.loadEventFired", json!({ "timestamp": 1.4 })),
    ]
}

/// `GatedIds` counts every request-stage pause sharing a CDP `network_id`:
/// two gated redirect hops both emit `ungated: None` even when hop 1 pauses
/// before hop 0 completes, while one gated hop + one ungated hop flags only
/// hop 1 as `ungated: Some(true)`.
#[rstest]
#[case::both_hops_gated(2, None, None)]
#[case::hop0_gated_hop1_ungated(1, None, Some(true))]
#[case::neither_hop_gated(0, Some(true), Some(true))]
fn redirect_hop_counter_tracks_each_hop_independently(
    #[case] gated_pauses: usize,
    #[case] expected_hop0_ungated: Option<bool>,
    #[case] expected_hop1_ungated: Option<bool>,
) {
    use goodfetch_engine::run_trace::{TimelineRead, read_timeline};
    use goodfetch_protocol::run_trace::TimelineKind;

    let env = TestEnv::new();
    let run_folder = runtime().block_on(async {
        let mut settings = serde_json::Map::new();
        settings.insert(
            "trace".to_owned(),
            json!({ "keep": "always", "frame_interval": 0 }),
        );
        let (live, mut engine) = LiveRun::start_with_settings(&env, settings).await;
        let folder = live.run.identity.folder().to_path_buf();
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-hop-counter".to_owned()));
        let refusals = Refusals::default();
        let events = PageEvents::start(
            cell.subscribe(),
            driver.clone(),
            crate::sessions::events_run(&live.run),
            live.events.clone(),
            refusals.clone(),
            Deadline::of_resolved(
                live.run.identity.settings().map(RunSettings::resolved),
                &TIMEOUT_WAIT,
            ),
            PageEventsOptions::default(),
        );

        let check = async {
            let mut loaded = events.listen(PageEventName::Load, false);
            let _guard = refusals.expect_fetch_guard();
            for _ in 0..gated_pauses {
                refusals.mark_gated("req-hops");
            }
            let batch = redirect_hop_batch(
                "req-hops",
                "https://site.test/hop-0",
                "https://site.test/hop-1",
            );
            assert!(played.send(&batch).await);
            assert!(loaded.heard().await.is_some());
            let _ = live.run.trace.flush_segments_snapshot().await;
        };

        tokio::select! {
            biased;
            () = check => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }
        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
        folder
    });

    let timeline = read_timeline(TimelineRead {
        run_folder: &run_folder,
        indexed_segments: &[],
        no_trace: None,
        run_ended: true,
        after: None,
        limit: Some(50),
        kinds: Some(&[TimelineKind::Network]),
    })
    .expect("read network timeline");

    let hop0 = timeline
        .steps
        .iter()
        .find(|s| s.url.as_deref() == Some("https://site.test/hop-0"))
        .expect("hop-0 network step");
    let hop1 = timeline
        .steps
        .iter()
        .find(|s| s.url.as_deref() == Some("https://site.test/hop-1"))
        .expect("hop-1 network step");
    assert_eq!(hop0.status, Some(302));
    assert_eq!(hop0.ungated, expected_hop0_ungated);
    assert_eq!(hop1.status, Some(200));
    assert_eq!(hop1.ungated, expected_hop1_ungated);
}

/// `Tracked.fetch_expected` is snapshotted at `Network.requestWillBeSent`:
/// (a) an in-flight ungated request started while `FetchExpectedGuard` is held
/// still records `ungated: Some(true)` if the guard drops before
/// `loadingFinished`; (b) a normal request started before the guard is acquired
/// still records `ungated: None` when it finishes while the guard is held; and
/// (c) a pre-guard hop 0 never steals a post-guard hop 1's `mark_gated` credit.
#[test]
fn fetch_expected_snapshot_at_request_start_survives_mid_flight_attach_and_detach() {
    use goodfetch_engine::run_trace::{TimelineRead, read_timeline};
    use goodfetch_protocol::run_trace::TimelineKind;

    let env = TestEnv::new();
    let run_folder = runtime().block_on(async {
        let mut settings = serde_json::Map::new();
        settings.insert(
            "trace".to_owned(),
            json!({ "keep": "always", "frame_interval": 0 }),
        );
        let (live, mut engine) = LiveRun::start_with_settings(&env, settings).await;
        let folder = live.run.identity.folder().to_path_buf();
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-snapshot".to_owned()));
        let refusals = Refusals::default();
        let events = PageEvents::start(
            cell.subscribe(),
            driver.clone(),
            crate::sessions::events_run(&live.run),
            live.events.clone(),
            refusals.clone(),
            Deadline::of_resolved(
                live.run.identity.settings().map(RunSettings::resolved),
                &TIMEOUT_WAIT,
            ),
            PageEventsOptions::default(),
        );

        let check = async {
            let mut requests = events.listen(PageEventName::Request, false);
            let mut loaded = events.listen(PageEventName::Load, false);

            // 1. Start `req-pre-attach` and hop 0 of `req-redir-attach` BEFORE guard attaches.
            let pre_events = [
                event(
                    "Network.requestWillBeSent",
                    json!({
                        "requestId": "req-pre-attach",
                        "loaderId": "loader-s",
                        "documentURL": "https://site.test/pre-attach",
                        "request": {
                            "url": "https://site.test/pre-attach",
                            "method": "GET",
                            "headers": {},
                            "initialPriority": "High",
                            "referrerPolicy": "strict-origin-when-cross-origin",
                        },
                        "timestamp": 1.0,
                        "wallTime": 1.0,
                        "initiator": { "type": "other" },
                        "redirectHasExtraInfo": false,
                        "type": "Fetch",
                        "frameId": replay::FRAME,
                    }),
                ),
                event(
                    "Network.requestWillBeSent",
                    json!({
                        "requestId": "req-redir-attach",
                        "loaderId": "loader-s",
                        "documentURL": "https://site.test/pre-hop0",
                        "request": {
                            "url": "https://site.test/pre-hop0",
                            "method": "GET",
                            "headers": {},
                            "initialPriority": "VeryHigh",
                            "referrerPolicy": "strict-origin-when-cross-origin",
                        },
                        "timestamp": 1.1,
                        "wallTime": 1.1,
                        "initiator": { "type": "other" },
                        "redirectHasExtraInfo": false,
                        "type": "Document",
                        "frameId": replay::FRAME,
                    }),
                ),
            ];
            assert!(played.send(&pre_events).await);
            assert!(requests.heard().await.is_some());
            assert!(requests.heard().await.is_some());

            // 2. Acquire guard: finish `req-pre-attach`, mark hop 1 of `req-redir-attach`
            //    gated and complete it, and start `req-mid-detach` (ungated).
            let guard = refusals.expect_fetch_guard();
            refusals.mark_gated("req-redir-attach");
            let mid_events = [
                event(
                    "Network.responseReceived",
                    json!({
                        "requestId": "req-pre-attach",
                        "loaderId": "loader-s",
                        "timestamp": 1.2,
                        "type": "Fetch",
                        "response": {
                            "url": "https://site.test/pre-attach",
                            "status": 200,
                            "statusText": "OK",
                            "headers": { "Content-Type": "text/plain" },
                            "mimeType": "text/plain",
                            "charset": "utf-8",
                            "connectionReused": false,
                            "connectionId": 1,
                            "encodedDataLength": 4.0,
                            "securityState": "secure",
                        },
                        "frameId": replay::FRAME,
                        "hasExtraInfo": false,
                    }),
                ),
                event(
                    "Network.loadingFinished",
                    json!({
                        "requestId": "req-pre-attach",
                        "timestamp": 1.3,
                        "encodedDataLength": 4.0,
                    }),
                ),
                event(
                    "Network.requestWillBeSent",
                    json!({
                        "requestId": "req-redir-attach",
                        "loaderId": "loader-s",
                        "documentURL": "https://site.test/post-hop1",
                        "request": {
                            "url": "https://site.test/post-hop1",
                            "method": "GET",
                            "headers": {},
                            "initialPriority": "VeryHigh",
                            "referrerPolicy": "strict-origin-when-cross-origin",
                        },
                        "redirectResponse": {
                            "url": "https://site.test/pre-hop0",
                            "status": 302,
                            "statusText": "Found",
                            "headers": { "Location": "https://site.test/post-hop1" },
                            "mimeType": "text/plain",
                            "charset": "",
                            "connectionReused": false,
                            "connectionId": 1,
                            "encodedDataLength": 0.0,
                            "securityState": "secure",
                        },
                        "timestamp": 1.4,
                        "wallTime": 1.4,
                        "initiator": { "type": "other" },
                        "redirectHasExtraInfo": false,
                        "type": "Document",
                        "frameId": replay::FRAME,
                    }),
                ),
                event(
                    "Network.responseReceived",
                    json!({
                        "requestId": "req-redir-attach",
                        "loaderId": "loader-s",
                        "timestamp": 1.5,
                        "type": "Document",
                        "response": {
                            "url": "https://site.test/post-hop1",
                            "status": 200,
                            "statusText": "OK",
                            "headers": { "Content-Type": "text/html" },
                            "mimeType": "text/html",
                            "charset": "utf-8",
                            "connectionReused": false,
                            "connectionId": 1,
                            "encodedDataLength": 10.0,
                            "securityState": "secure",
                        },
                        "frameId": replay::FRAME,
                        "hasExtraInfo": false,
                    }),
                ),
                event(
                    "Network.loadingFinished",
                    json!({
                        "requestId": "req-redir-attach",
                        "timestamp": 1.6,
                        "encodedDataLength": 10.0,
                    }),
                ),
                event(
                    "Network.requestWillBeSent",
                    json!({
                        "requestId": "req-mid-detach",
                        "loaderId": "loader-s",
                        "documentURL": "https://site.test/mid-detach",
                        "request": {
                            "url": "https://site.test/mid-detach",
                            "method": "GET",
                            "headers": {},
                            "initialPriority": "High",
                            "referrerPolicy": "strict-origin-when-cross-origin",
                        },
                        "timestamp": 1.7,
                        "wallTime": 1.7,
                        "initiator": { "type": "other" },
                        "redirectHasExtraInfo": false,
                        "type": "Fetch",
                        "frameId": replay::FRAME,
                    }),
                ),
            ];
            assert!(played.send(&mid_events).await);
            assert!(requests.heard().await.is_some());
            assert!(requests.heard().await.is_some());

            // 3. Drop guard BEFORE `req-mid-detach` finishes.
            drop(guard);
            let post_events = [
                event(
                    "Network.responseReceived",
                    json!({
                        "requestId": "req-mid-detach",
                        "loaderId": "loader-s",
                        "timestamp": 1.8,
                        "type": "Fetch",
                        "response": {
                            "url": "https://site.test/mid-detach",
                            "status": 200,
                            "statusText": "OK",
                            "headers": { "Content-Type": "text/plain" },
                            "mimeType": "text/plain",
                            "charset": "utf-8",
                            "connectionReused": false,
                            "connectionId": 1,
                            "encodedDataLength": 6.0,
                            "securityState": "secure",
                        },
                        "frameId": replay::FRAME,
                        "hasExtraInfo": false,
                    }),
                ),
                event(
                    "Network.loadingFinished",
                    json!({
                        "requestId": "req-mid-detach",
                        "timestamp": 1.9,
                        "encodedDataLength": 6.0,
                    }),
                ),
                event("Page.loadEventFired", json!({ "timestamp": 2.0 })),
            ];
            assert!(played.send(&post_events).await);
            assert!(loaded.heard().await.is_some());
            let _ = live.run.trace.flush_segments_snapshot().await;
        };

        tokio::select! {
            biased;
            () = check => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }
        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
        folder
    });

    let timeline = read_timeline(TimelineRead {
        run_folder: &run_folder,
        indexed_segments: &[],
        no_trace: None,
        run_ended: true,
        after: None,
        limit: Some(50),
        kinds: Some(&[TimelineKind::Network]),
    })
    .expect("read network timeline");

    let find = |url: &str| {
        timeline
            .steps
            .iter()
            .find(|s| s.url.as_deref() == Some(url))
            .unwrap_or_else(|| panic!("missing network step `{url}`: {:?}", timeline.steps))
    };
    assert_eq!(find("https://site.test/pre-attach").ungated, None);
    assert_eq!(find("https://site.test/pre-hop0").ungated, None);
    assert_eq!(find("https://site.test/post-hop1").ungated, None);
    assert_eq!(find("https://site.test/mid-detach").ungated, Some(true));
}
