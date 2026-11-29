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

use super::{Listening, PageEvents, Refusals, Requested, StagedBody, listener_fell_behind, lock};
use crate::access_mode::runtime_under_stealth;
use crate::cdp::TargetSession;
use crate::cdp::driver::PageDriver;
use crate::cdp::driver::replay::{self, answer, event};
use crate::live_run::{LiveRun, played_page, read_body_handle};
use crate::page_children::{Child, ChildKind};
use crate::page_value::{Kept, ObservedResponse, Observer, ResponseObserver};
use crate::url_pattern::UrlPattern;

/// The session of the page's out-of-process iframe.
const IFRAME: &str = "iframe";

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
        None,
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
        PageEventName::Popup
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
            let mut earlier = events.listen(PageEventName::Console);
            let enable = played.command().await;
            assert_eq!(enable["method"], "Runtime.enable", "{enable}");
            assert!(played.send(&[answer(&enable, json!({}))]).await);
            events.replace_request(&cell, next.clone());
            let (_, earlier_ended) = earlier.taken();
            let mut listening = events.listen(PageEventName::Console);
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
        let mut listening = events.listen(event);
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
            let _earlier = events.listen(PageEventName::Console);
            asked(2).await;
            if let Some(arming) = events.arming() {
                arming.await;
            }
            events.replace_request(&cell, next.clone());
            let _listening = events.listen(PageEventName::Console);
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
        let request = events.wait_for_request(Some(pattern()), deadline());
        let response = events.wait_for_response(Some(pattern()), deadline());
        let finished =
            events.wait_for_request_finished(Some(pattern()), Form::Typescript, deadline());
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
        observer,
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
    event(
        "Page.frameNavigated",
        json!({
            "frame": {
                "id": replay::FRAME,
                "loaderId": loader_id,
                "url": url,
                "domainAndRegistry": "site.test",
                "securityOrigin": "https://site.test",
                "mimeType": "text/html",
                "secureContextType": "Secure",
                "crossOriginIsolatedContextType": "NotIsolated",
                "gatedAPIFeatures": [],
            },
            "type": "Navigation",
        }),
    )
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
        bodies.stage("req-2".to_owned(), StagedBody::Cut);
        // req-3: staged bytes shorter than declared Content-Length.
        bodies.stage(
            "req-3".to_owned(),
            StagedBody::Whole(Bytes::from_static(b"short")),
        );

        let check = async {
            let mut loaded = events.listen(PageEventName::Load);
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
            let mut loaded = events.listen(PageEventName::Load);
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

        let response_listener = events.listen(PageEventName::Response);
        assert!(bodies.wants_response_body("https://site.test/plain"));
        drop(response_listener);
        assert!(!bodies.wants_response_body("https://site.test/plain"));

        let finished_listener = events.listen(PageEventName::RequestFinished);
        assert!(bodies.wants_response_body("https://site.test/plain"));
        drop(finished_listener);
        assert!(!bodies.wants_response_body("https://site.test/plain"));

        let waiter = events.wait_for_request_finished(
            Some(UrlPattern::glob("**/api/*").expect("valid glob")),
            Form::Catalog,
            deadline(),
        );
        assert!(bodies.wants_response_body("https://site.test/api/x"));
        assert!(!bodies.wants_response_body("https://site.test/plain"));
        drop(waiter);
        assert!(!bodies.wants_response_body("https://site.test/api/x"));

        let response_waiter = events.wait_for_response(
            Some(UrlPattern::glob("**/resp/*").expect("valid glob")),
            deadline(),
        );
        assert!(bodies.wants_response_body("https://site.test/resp/x"));
        drop(response_waiter);
        assert!(!bodies.wants_response_body("https://site.test/resp/x"));

        drop((events, live));
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}
