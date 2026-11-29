use goodfetch_engine::CallError;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::events::EventData;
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
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{Listening, PageEvents, Refusals, Requested, listener_fell_behind};
use crate::access_mode::runtime_under_stealth;
use crate::cdp::TargetSession;
use crate::cdp::driver::PageDriver;
use crate::cdp::driver::replay::{self, answer, event};
use crate::live_run::{LiveRun, played_page};
use crate::page_children::{Child, ChildKind};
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
        events.publish(
            PageEventName::Request,
            &PAGE_REQUEST,
            &sample_request("https://login.test/during-model-only"),
        );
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
        events.publish(
            PageEventName::Request,
            &PAGE_REQUEST,
            &sample_request("https://login.test/during-both"),
        );
        assert_eq!(work.read(Row::MessageEncodes), encodes_before + 1);
        let (prog_seen, _) = program.taken();
        let (model_seen, _) = model.taken();
        assert_eq!(prog_seen.len(), 1);
        assert_eq!(model_seen, Vec::<Value>::new());
        assert_eq!(hold.finish(), 1);

        // 3. After pause ends, model listener receives subsequent events.
        events.publish(
            PageEventName::Request,
            &PAGE_REQUEST,
            &sample_request("https://login.test/after-pause"),
        );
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
            assert!(
                played
                    .send(&[
                        event(
                            "Page.frameNavigated",
                            json!({
                                "frame": {
                                    "id": frame_id,
                                    "loaderId": "loader-before-pause",
                                    "url": "https://login.test/start",
                                    "domainAndRegistry": "login.test",
                                    "securityOrigin": "https://login.test",
                                    "mimeType": "text/html",
                                    "secureContextType": "Secure",
                                    "crossOriginIsolatedContextType": "NotIsolated",
                                    "gatedAPIFeatures": [],
                                },
                                "type": "Navigation",
                            }),
                        ),
                        event(
                            "Page.lifecycleEvent",
                            json!({
                                "frameId": frame_id,
                                "loaderId": "loader-before-pause",
                                "name": "DOMContentLoaded",
                                "timestamp": 0.5,
                            }),
                        ),
                    ])
                    .await
            );
            let start_pattern =
                UrlPattern::glob("https://login.test/start").expect("invariant: a valid glob");
            events
                .wait_for_url_for(
                    start_pattern,
                    LoadState::DomContentLoaded,
                    deadline(),
                    false,
                )
                .await
                .expect("initial in-progress navigation commits before pause");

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
                        event(
                            "Page.frameNavigated",
                            json!({
                                "frame": {
                                    "id": frame_id,
                                    "loaderId": "loader-pause-1",
                                    "url": "https://login.test/done",
                                    "domainAndRegistry": "login.test",
                                    "securityOrigin": "https://login.test",
                                    "mimeType": "text/html",
                                    "secureContextType": "Secure",
                                    "crossOriginIsolatedContextType": "NotIsolated",
                                    "gatedAPIFeatures": [],
                                },
                                "type": "Navigation",
                            }),
                        ),
                        event(
                            "Page.lifecycleEvent",
                            json!({
                                "frameId": frame_id,
                                "loaderId": "loader-pause-1",
                                "name": "DOMContentLoaded",
                                "timestamp": 1.0,
                            }),
                        ),
                        event(
                            "Page.lifecycleEvent",
                            json!({
                                "frameId": frame_id,
                                "loaderId": "loader-pause-1",
                                "name": "load",
                                "timestamp": 2.0,
                            }),
                        ),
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
