//! The Live view's tabs and its `screencast` tier, the browser played in
//! process at the other end of a real `goodfetch_cdp::Connection`, so each
//! command is read as the browser would read it.

use std::sync::Arc;
use std::time::Duration;

use goodfetch_cdp::generated::page::StartScreencastParams;
use goodfetch_cdp::{
    Connection, Driver, Failure, Framer, SessionId as TargetSession, Subscription, SubscriptionEnd,
};
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::live_view::{
    Diagnosis, FrameSize, SourceFrame, WatchFailure, WatchedSession, WatchedSessions, Watching,
};
use goodfetch_protocol::live_view::{
    LiveViewInput, LiveViewModifier, LiveViewPoint, LiveViewPress, LiveViewTier,
};
use goodfetch_protocol::page::{PageId, SessionId};
use rstest::rstest;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream, ReadHalf, WriteHalf};

use super::{
    InputCdpCommand, LatestFrame, ScreencastCommand, ScreencastPage, WatchedTabs, events_ended,
    watch_failure,
};

/// The tab's session on the browser's connection.
const TARGET: &str = "tab";

fn session() -> SessionId {
    SessionId("s1".to_owned())
}

fn page(name: &str) -> PageId {
    PageId(name.to_owned())
}

/// A tab over a connection to a played browser, sending as a page's
/// driver does: on the tab's session, with no timeout of its own.
struct Tab {
    connection: Connection,
    target: TargetSession,
}

impl ScreencastPage for Tab {
    fn events(&self) -> Subscription {
        self.connection.subscribe(Some(&self.target))
    }

    fn send(&self, command: ScreencastCommand) -> Watching<'_, Result<(), Failure>> {
        use goodfetch_cdp::generated::page::{ScreencastFrameAckParams, StopScreencastParams};
        let (target, forever) = (Some(&self.target), Duration::MAX);
        Box::pin(async move {
            match command {
                ScreencastCommand::Start(params) => self
                    .connection
                    .send(target, &params, forever)
                    .await
                    .map(drop),
                ScreencastCommand::Acknowledge(session_id) => self
                    .connection
                    .send(target, &ScreencastFrameAckParams { session_id }, forever)
                    .await
                    .map(drop),
                ScreencastCommand::Stop => self
                    .connection
                    .send(target, &StopScreencastParams {}, forever)
                    .await
                    .map(drop),
            }
        })
    }

    fn dispatch_input(&self, input: LiveViewInput) -> Watching<'_, Result<(), Failure>> {
        let (target, forever) = (Some(&self.target), Duration::MAX);
        Box::pin(async move {
            match InputCdpCommand::from_input(input) {
                InputCdpCommand::Mouse(params) => self
                    .connection
                    .send(target, &params, forever)
                    .await
                    .map(drop),
                InputCdpCommand::Key(params) => self
                    .connection
                    .send(target, &params, forever)
                    .await
                    .map(drop),
                InputCdpCommand::InsertText(params) => self
                    .connection
                    .send(target, &params, forever)
                    .await
                    .map(drop),
                InputCdpCommand::ImeSetComposition(params) => self
                    .connection
                    .send(target, &params, forever)
                    .await
                    .map(drop),
                InputCdpCommand::Touch(params) => self
                    .connection
                    .send(target, &params, forever)
                    .await
                    .map(drop),
            }
        })
    }
}

/// The browser's end of the pipe.
struct Played {
    pipe: DuplexStream,
    framer: Framer,
}

impl Played {
    /// The next command the client wrote.
    async fn command(&mut self) -> Value {
        loop {
            if let Some(bytes) = self
                .framer
                .next_frame()
                .expect("invariant: the client's frames fit")
            {
                return serde_json::from_slice(&bytes).expect("invariant: the client writes JSON");
            }
            let mut buffer = vec![0; 4096];
            let count = self
                .pipe
                .read(&mut buffer)
                .await
                .expect("invariant: the pipe reads");
            assert_ne!(count, 0, "the client closed its end before a command");
            self.framer.push(&buffer[..count]);
        }
    }

    /// Writes `message`, framed as the browser's pipe frames it.
    async fn send(&mut self, message: &Value) {
        let mut bytes = serde_json::to_vec(message).expect("invariant: a JSON value serializes");
        bytes.push(0);
        self.pipe
            .write_all(&bytes)
            .await
            .expect("invariant: the client holds its end");
    }

    /// Answers `command` with `result`.
    async fn answer(&mut self, command: &Value, result: Value) {
        self.send(&json!({ "id": command["id"], "sessionId": TARGET, "result": result }))
            .await;
    }

    /// Refuses `command` with the browser's `message`.
    async fn refuse(&mut self, command: &Value, message: &str) {
        self.send(&json!({
            "id": command["id"],
            "sessionId": TARGET,
            "error": { "code": -32000, "message": message },
        }))
        .await;
    }

    /// The tab's event `method`, with its `params`.
    async fn event(&mut self, method: &str, params: Value) {
        self.send(&json!({ "method": method, "sessionId": TARGET, "params": params }))
            .await;
    }
}

type Piped = Driver<ReadHalf<DuplexStream>, WriteHalf<DuplexStream>>;

/// The Session `s1` with the tab `p1` over a played browser, its tier
/// unstarted, and the connection's driver, which the test runs.
fn played() -> (WatchedTabs, WatchedSession, Piped, Played) {
    let (client, browser) = tokio::io::duplex(1 << 16);
    let (reader, writer) = tokio::io::split(client);
    let (connection, driver) = Connection::new(
        reader,
        writer,
        goodfetch_counted_work::CountedWork::default(),
        None,
    );
    let tabs = WatchedTabs::default();
    tabs.session_opened_with(&session(), None, None, None, None);
    let tab = Tab {
        connection,
        target: TargetSession(TARGET.to_owned()),
    };
    tabs.page_opened(
        &session(),
        &page("p1"),
        Arc::new(tab),
        LatestFrame::disabled(),
    );
    let watched = tabs.watch(&session()).expect("the Session is open");
    let played = Played {
        pipe: browser,
        framer: Framer::default(),
    };
    (tabs, watched, driver, played)
}

/// A frame of 800 by 600 CSS pixels whose data is `data`, numbered `ack`.
fn frame(data: &str, ack: i64) -> Value {
    json!({
        "data": data,
        "metadata": {
            "offsetTop": 0, "pageScaleFactor": 1, "deviceWidth": 800, "deviceHeight": 600,
            "scrollOffsetX": 0, "scrollOffsetY": 0,
        },
        "sessionId": ack,
    })
}

const SIZE: FrameSize = FrameSize {
    width: 1600,
    height: 1200,
};

/// The tier starts the tab's screencast at the size its viewers' screens
/// fill, in JPEG, takes each frame as it came with no other event, and
/// acknowledges it before it gives it; its stop stops the screencast.
#[test]
fn a_screencast_starts_at_the_viewers_size_and_acknowledges_each_frame_it_gives() {
    goodfetch_test_support::runtime().block_on(async {
        let (tabs, mut watched, driver, mut played) = played();
        let mut source = watched.sources.remove(0);
        assert_eq!(source.tier(), LiveViewTier::Screencast);
        let browser = async {
            let start = played.command().await;
            played.answer(&start, json!({})).await;
            played
                .event("Page.loadEventFired", json!({ "timestamp": 1.0 }))
                .await;
            played.event("Page.screencastFrame", frame("AAAA", 7)).await;
            let ack = played.command().await;
            played.answer(&ack, json!({})).await;
            let stop = played.command().await;
            played.answer(&stop, json!({})).await;
            [start, ack, stop].map(|command| json!([command["method"], command["params"]]))
        };
        let tier = async {
            source.start(&page("p1"), SIZE).await.expect("it starts");
            let frame = source.next().await.expect("a frame comes");
            source.stop().await;
            drop((source, tabs));
            frame
        };
        let (_, commands, frame) = tokio::join!(driver.run(), browser, async {
            let frame = tier.await;
            drop(watched);
            frame
        });
        assert_eq!(
            commands,
            [
                json!(["Page.startScreencast", {
                    "format": "jpeg", "quality": 80, "maxWidth": 1600, "maxHeight": 1200,
                    "everyNthFrame": 1,
                }]),
                json!(["Page.screencastFrameAck", { "sessionId": 7 }]),
                json!(["Page.stopScreencast", {}]),
            ]
        );
        assert_eq!(
            frame,
            SourceFrame {
                width: 800.0,
                height: 600.0,
                data: "AAAA".to_owned(),
            }
        );
    });
}

/// A `next` dropped while it acknowledges loses no frame: the next one
/// acknowledges the same frame again and gives it.
#[test]
fn a_next_dropped_while_it_acknowledges_gives_the_frame_to_the_next() {
    goodfetch_test_support::runtime().block_on(async {
        let (tabs, mut watched, driver, mut played) = played();
        let mut source = watched.sources.remove(0);
        let run = async {
            let p1 = page("p1");
            let (started, ()) = tokio::join!(source.start(&p1, SIZE), async {
                let start = played.command().await;
                played.answer(&start, json!({})).await;
            });
            started.expect("it starts");
            played.event("Page.screencastFrame", frame("BBBB", 3)).await;
            let first_ack = tokio::select! {
                _ = source.next() => panic!("the frame was given before its acknowledgement"),
                ack = played.command() => ack,
            };
            let (given, second_ack) = tokio::join!(source.next(), async {
                let ack = played.command().await;
                played.answer(&ack, json!({})).await;
                ack
            });
            drop((source, tabs, watched, played));
            (first_ack, second_ack, given)
        };
        let (_, (first, second, given)) = tokio::join!(driver.run(), run);
        assert_eq!(first["params"], json!({ "sessionId": 3 }));
        assert_eq!(second["params"], json!({ "sessionId": 3 }));
        assert_eq!(given.expect("the frame comes").data, "BBBB");
    });
}

/// Each answer the browser refuses a screencast with is the
/// `WatchFailure` the Live view acts on.
#[rstest]
#[case::the_tab_is_gone("Target closed", WatchFailure::PageGone)]
#[case::its_session_is_gone("Session with given id not found", WatchFailure::PageGone)]
#[case::the_browser_does_not_capture(
    "Screencast is not supported",
    WatchFailure::CaptureRefused(Diagnosis::new(
        "the browser refused `Page.startScreencast` (-32000): <27 bytes, redacted>"
    ))
)]
fn a_refused_start_is_the_failure_it_reads_as(
    #[case] message: &str,
    #[case] expected: WatchFailure,
) {
    goodfetch_test_support::runtime().block_on(async {
        let (tabs, mut watched, driver, mut played) = played();
        let mut source = watched.sources.remove(0);
        let run = async {
            let p1 = page("p1");
            let (started, ()) = tokio::join!(source.start(&p1, SIZE), async {
                let start = played.command().await;
                played.refuse(&start, message).await;
            });
            drop((source, tabs, watched, played));
            started
        };
        let (_, started) = tokio::join!(driver.run(), run);
        assert_eq!(started, Err(expected));
    });
}

/// The failures no browser's message words read by their kind.
#[rstest]
#[case::no_answer_in_time(
    Failure::TimedOut { method: std::borrow::Cow::Borrowed("Page.screencastFrameAck") },
    WatchFailure::CaptureTimedOut
)]
#[case::the_browser_is_gone(Failure::Disconnected, WatchFailure::BrowserGone)]
#[case::the_lease_ended(
    Failure::Withheld { method: std::borrow::Cow::Borrowed("Page.startScreencast") },
    WatchFailure::CaptureRefused(Diagnosis::new(
        "`Page.startScreencast` was withheld: the lease of the page's work item ended"
    ))
)]
#[case::an_answer_too_long(
    Failure::TooLarge { method: std::borrow::Cow::Borrowed("Page.screencastFrameAck") },
    WatchFailure::Unrecognized(Diagnosis::new(
        "the browser's answer to `Page.screencastFrameAck` is longer than one message the connection reads"
    ))
)]
fn a_failure_with_no_message_reads_by_its_kind(
    #[case] failure: Failure,
    #[case] expected: WatchFailure,
) {
    assert_eq!(watch_failure(&failure), expected);
}

/// Each way a tab's events end is the `WatchFailure` the Live view acts
/// on: events fallen behind start the same capture again.
#[rstest]
#[case::the_tab_detached(Some(SubscriptionEnd::Detached), WatchFailure::PageGone)]
#[case::its_events_fell_behind(Some(SubscriptionEnd::FellBehind), WatchFailure::FellBehind)]
#[case::the_connection_ended(Some(SubscriptionEnd::Disconnected), WatchFailure::BrowserGone)]
#[case::no_end_said(None, WatchFailure::BrowserGone)]
fn an_end_of_the_tabs_events_reads_by_its_kind(
    #[case] end: Option<SubscriptionEnd>,
    #[case] expected: WatchFailure,
) {
    assert_eq!(events_ended(end), expected);
}

/// A browser gone while a frame is awaited ends the tier with
/// `BrowserGone`.
#[test]
fn a_browser_gone_while_a_frame_is_awaited_ends_the_tier() {
    goodfetch_test_support::runtime().block_on(async {
        let (tabs, mut watched, driver, mut played) = played();
        let mut source = watched.sources.remove(0);
        let run = async {
            let p1 = page("p1");
            let (started, ()) = tokio::join!(source.start(&p1, SIZE), async {
                let start = played.command().await;
                played.answer(&start, json!({})).await;
            });
            started.expect("it starts");
            drop(played);
            let next = source.next().await;
            drop((source, tabs, watched));
            next
        };
        let (_, next) = tokio::join!(driver.run(), run);
        assert_eq!(next, Err(WatchFailure::BrowserGone));
    });
}

/// A tab the Session no longer holds is never started: its start fails
/// with `PageGone` and sends nothing.
#[test]
fn a_tab_no_longer_held_is_never_started() {
    goodfetch_test_support::runtime().block_on(async {
        let (tabs, mut watched, driver, played) = played();
        let mut source = watched.sources.remove(0);
        tabs.page_closed(&session(), &page("p1"));
        let started = source.start(&page("p1"), SIZE).await;
        assert_eq!(started, Err(WatchFailure::PageGone));
        drop((source, tabs, watched));
        let mut pipe = played.pipe;
        let (_, read) = tokio::join!(driver.run(), async {
            let mut sent = Vec::new();
            pipe.read_to_end(&mut sent)
                .await
                .expect("invariant: the pipe reads");
            sent
        });
        assert!(read.is_empty(), "nothing was sent: {read:?}");
    });
}

/// A Session's tabs are its open pages, oldest first, as they open and
/// close; its watchers see it gone once it closed, and a Session never
/// opened is no Session to watch.
#[test]
fn a_sessions_tabs_follow_its_pages_until_it_closes() {
    goodfetch_test_support::runtime().block_on(async {
        let (tabs, watched, _driver, _played) = played();
        let mut seen = watched.tabs;
        assert_eq!(*seen.borrow_and_update(), [page("p1")]);
        let (other, _) = Connection::new(
            tokio::io::empty(),
            tokio::io::sink(),
            goodfetch_counted_work::CountedWork::default(),
            None,
        );
        let second = Arc::new(Tab {
            connection: other,
            target: TargetSession("other".to_owned()),
        });
        tabs.page_opened(
            &session(),
            &page("p2"),
            Arc::<Tab>::clone(&second),
            LatestFrame::disabled(),
        );
        assert_eq!(*seen.borrow_and_update(), [page("p1"), page("p2")]);
        tabs.page_closed(&session(), &page("p1"));
        assert_eq!(*seen.borrow_and_update(), [page("p2")]);
        tabs.page_opened(
            &SessionId("s9".to_owned()),
            &page("p3"),
            second,
            LatestFrame::disabled(),
        );
        assert!(!seen.has_changed().expect("the Session is open"));
        assert!(tabs.watch(&SessionId("s9".to_owned())).is_none());
        tabs.session_closed(&session());
        assert!(seen.changed().await.is_err(), "the Session closed");
        assert!(tabs.watch(&session()).is_none());
    });
}

/// `StartScreencastParams` keeps every option the tier leaves unset out
/// of the command.
#[test]
fn the_start_command_sends_only_what_the_tier_sets() {
    let unset = serde_json::to_value(StartScreencastParams::default()).expect("it serializes");
    assert_eq!(unset, json!({}));
}

/// Every Live view input (AZERTY, QWERTZ, dead key, editing key, shortcut,
/// `AltGr`, IME composition update/commit, and touch) dispatches as exactly one
/// ordinary CDP command (C1: 1 encode, 1 send, 0 file opens per input).
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "table of 11 LiveViewInput wire payloads and their exact expected CDP command assertions"
)]
fn live_view_inputs_dispatch_one_cdp_command_each_for_layouts_composition_and_touch() {
    goodfetch_test_support::runtime().block_on(async {
        let (client, browser) = tokio::io::duplex(1 << 16);
        let (reader, writer) = tokio::io::split(client);
        let work = CountedWork::default();
        let (connection, driver) = Connection::new(reader, writer, work.clone(), None);
        let tabs = WatchedTabs::default();
        tabs.session_opened_with(&session(), None, None, None, None);
        tabs.page_opened(
            &session(),
            &page("p1"),
            Arc::new(Tab {
                connection,
                target: TargetSession(TARGET.to_owned()),
            }),
            LatestFrame::disabled(),
        );
        let mut watched = tabs.watch(&session()).expect("the Session is open");
        let dispatcher = watched
            .input_dispatcher
            .take()
            .expect("WatchedTabs provides an input dispatcher");
        drop(watched);
        let mut played = Played {
            pipe: browser,
            framer: Framer::default(),
        };

        let inputs = vec![
            // AZERTY: physical KeyQ types 'a'.
            LiveViewInput::Key {
                press: LiveViewPress::Down,
                code: "KeyQ".to_owned(),
                key: "a".to_owned(),
                modifiers: vec![],
            },
            // QWERTZ: physical KeyY types 'z'.
            LiveViewInput::Key {
                press: LiveViewPress::Down,
                code: "KeyY".to_owned(),
                key: "z".to_owned(),
                modifiers: vec![],
            },
            // Dead key followed by resolved character.
            LiveViewInput::Key {
                press: LiveViewPress::Down,
                code: "BracketLeft".to_owned(),
                key: "Dead".to_owned(),
                modifiers: vec![],
            },
            LiveViewInput::Key {
                press: LiveViewPress::Down,
                code: "KeyE".to_owned(),
                key: "ê".to_owned(),
                modifiers: vec![],
            },
            // Editing key carries its Windows virtual key code for Blink.
            LiveViewInput::Key {
                press: LiveViewPress::Down,
                code: "Backspace".to_owned(),
                key: "Backspace".to_owned(),
                modifiers: vec![],
            },
            // Control shortcut suppresses character text.
            LiveViewInput::Key {
                press: LiveViewPress::Down,
                code: "KeyA".to_owned(),
                key: "a".to_owned(),
                modifiers: vec![LiveViewModifier::Control],
            },
            // AltGr (Control+Alt) keeps character text.
            LiveViewInput::Key {
                press: LiveViewPress::Down,
                code: "Digit0".to_owned(),
                key: "@".to_owned(),
                modifiers: vec![LiveViewModifier::Control, LiveViewModifier::Alt],
            },
            // IME composition update uses UTF-16 code unit count (surrogate pair = 2).
            LiveViewInput::Composition {
                text: "日本😀".to_owned(),
                ended: false,
            },
            // IME composition commit inserts final text.
            LiveViewInput::Composition {
                text: "日本語".to_owned(),
                ended: true,
            },
            // Touch start and end.
            LiveViewInput::Touch {
                press: LiveViewPress::Down,
                points: vec![LiveViewPoint {
                    id: 0,
                    x: 42.0,
                    y: 84.0,
                }],
            },
            LiveViewInput::Touch {
                press: LiveViewPress::Up,
                points: vec![],
            },
        ];
        let count = inputs.len();

        let browser_side = async {
            let mut commands = Vec::with_capacity(count);
            for _ in 0..count {
                let cmd = played.command().await;
                played.answer(&cmd, json!({})).await;
                commands.push(json!([cmd["method"], cmd["params"]]));
            }
            commands
        };
        let dispatch_side = async {
            let p1 = page("p1");
            for input in inputs {
                dispatcher
                    .dispatch(&p1, input)
                    .await
                    .expect("input dispatches cleanly");
            }
            drop(dispatcher);
            drop(tabs);
        };
        let (_, commands, ()) = tokio::join!(driver.run(), browser_side, dispatch_side);

        assert_eq!(commands.len(), count);
        assert_eq!(
            commands[0],
            json!(["Input.dispatchKeyEvent", {
                "type": "keyDown",
                "text": "a",
                "unmodifiedText": "a",
                "code": "KeyQ",
                "key": "a",
                "windowsVirtualKeyCode": 65,
                "nativeVirtualKeyCode": 65,
            }])
        );
        assert_eq!(
            commands[1],
            json!(["Input.dispatchKeyEvent", {
                "type": "keyDown",
                "text": "z",
                "unmodifiedText": "z",
                "code": "KeyY",
                "key": "z",
                "windowsVirtualKeyCode": 90,
                "nativeVirtualKeyCode": 90,
            }])
        );
        assert_eq!(
            commands[2],
            json!(["Input.dispatchKeyEvent", {
                "type": "rawKeyDown",
                "code": "BracketLeft",
                "key": "Dead",
            }])
        );
        assert_eq!(
            commands[3],
            json!(["Input.dispatchKeyEvent", {
                "type": "keyDown",
                "text": "ê",
                "unmodifiedText": "ê",
                "code": "KeyE",
                "key": "ê",
            }])
        );
        assert_eq!(
            commands[4],
            json!(["Input.dispatchKeyEvent", {
                "type": "rawKeyDown",
                "code": "Backspace",
                "key": "Backspace",
                "windowsVirtualKeyCode": 8,
                "nativeVirtualKeyCode": 8,
            }])
        );
        assert_eq!(
            commands[5],
            json!(["Input.dispatchKeyEvent", {
                "type": "rawKeyDown",
                "modifiers": 2,
                "code": "KeyA",
                "key": "a",
                "windowsVirtualKeyCode": 65,
                "nativeVirtualKeyCode": 65,
            }])
        );
        assert_eq!(
            commands[6],
            json!(["Input.dispatchKeyEvent", {
                "type": "keyDown",
                "modifiers": 3,
                "text": "@",
                "unmodifiedText": "@",
                "code": "Digit0",
                "key": "@",
            }])
        );
        assert_eq!(
            commands[7],
            json!(["Input.imeSetComposition", {
                "text": "日本😀",
                "selectionStart": 4,
                "selectionEnd": 4,
            }])
        );
        assert_eq!(
            commands[8],
            json!(["Input.insertText", { "text": "日本語" }])
        );
        assert_eq!(
            commands[9],
            json!(["Input.dispatchTouchEvent", {
                "type": "touchStart",
                "touchPoints": [{ "x": 42.0, "y": 84.0, "id": 0.0 }],
            }])
        );
        assert_eq!(
            commands[10],
            json!(["Input.dispatchTouchEvent", {
                "type": "touchEnd",
                "touchPoints": [],
            }])
        );

        let expected = u64::try_from(count).expect("invariant: small test count");
        assert_eq!(work.read(Row::CdpEncodes), expected);
        assert_eq!(work.read(Row::CdpSends), expected);
        assert_eq!(work.read(Row::CdpFileOpens), 0);
    });
}

/// Holder input dispatched through [`OrderedScreencastPage`] waits until any
/// stopping Automation Gesture finishes and releases `GestureOrder`, then
/// reaches the browser strictly in order after the stopped call's commands
/// with nothing dropped or interleaved (ADR 0151, #1960).
#[test]
fn ordered_screencast_page_waits_for_gesture_order_and_preserves_holder_input_order() {
    goodfetch_test_support::runtime().block_on(async {
        let (driver, mut played, connection) = crate::live_run::played_page();
        let (mut order, _pointer) = crate::gesture_order::GestureOrder::new();
        driver.bind_gesture_order(order.hold());

        // Acquire an initial GestureTurn simulating a running automation call.
        let (tx, rx) = tokio::sync::oneshot::channel();
        order.ask(tx);
        let automation_turn = rx.await.expect("automation turn granted");

        // Drive GestureOrder inside a concurrent future (no raw tokio::spawn)
        // so `ask` never contends with `changed().await`.
        let (ask_tx, mut ask_rx) = tokio::sync::mpsc::channel::<
            tokio::sync::oneshot::Sender<crate::gesture_order::GestureTurn>,
        >(8);
        let stop_pump = tokio_util::sync::CancellationToken::new();
        let stop_pump_bg = stop_pump.clone();
        let pump = async move {
            loop {
                tokio::select! {
                    biased;
                    () = stop_pump_bg.cancelled() => break,
                    () = order.changed() => {}
                    Some(reply) = ask_rx.recv() => order.ask(reply),
                }
            }
        };

        let (drained_tx, drained_rx) = tokio::sync::watch::channel(false);
        let acquirer = super::HolderTurnAcquirer::new(move || {
            let ask_tx = ask_tx.clone();
            let mut drained_rx = drained_rx.clone();
            async move {
                let _ = drained_rx.wait_for(|done| *done).await;
                let (tx, rx) = tokio::sync::oneshot::channel();
                ask_tx.send(tx).await.ok()?;
                rx.await.ok()
            }
        });
        let screencast = super::OrderedScreencastPage::new(driver.clone(), acquirer);

        let browser = async {
            let mut seen = Vec::new();
            for _ in 0..4 {
                let cmd = played.command().await;
                let text = cmd["params"]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                seen.push((cmd["method"].as_str().unwrap_or_default().to_owned(), text));
                played
                    .send(&[crate::cdp::driver::replay::answer(&cmd, json!({}))])
                    .await;
            }
            seen
        };

        let (holder_started_tx, holder_started_rx) = tokio::sync::oneshot::channel();
        let (holder_done_tx, holder_done_rx) = tokio::sync::oneshot::channel();
        let holder = async move {
            let _ = holder_started_rx.await;
            let send_text = |text: &str| LiveViewInput::Composition {
                text: text.to_owned(),
                ended: true,
            };
            screencast
                .dispatch_input(send_text("h1"))
                .await
                .expect("holder input h1 dispatches");
            screencast
                .dispatch_input(send_text("h2"))
                .await
                .expect("holder input h2 dispatches");
            screencast
                .dispatch_input(send_text("h3"))
                .await
                .expect("holder input h3 dispatches");
            let _ = holder_done_tx.send(());
        };

        let actor = async {
            let cdp = crate::cdp::CdpPage::of(&driver);
            let call = crate::errors::Call::Action {
                operation: "locator.press_sequentially",
            };
            // Automation sends its last command before stopping.
            cdp.insert_text("auto-last", &call)
                .await
                .expect("automation command inside turn");

            // Start holder input while automation still holds GestureTurn and is draining.
            let _ = holder_started_tx.send(());
            tokio::task::yield_now().await;

            // Drop automation's GestureTurn and signal drain complete.
            drop(automation_turn);
            drained_tx.send_replace(true);

            holder_done_rx.await.expect("holder task completes");
            stop_pump.cancel();
            drop(driver);
            drop(cdp);
        };

        let ((), seen, (), (), ()) = tokio::join!(pump, browser, holder, actor, connection);
        assert_eq!(
            seen,
            vec![
                ("Input.insertText".to_owned(), "auto-last".to_owned()),
                ("Input.insertText".to_owned(), "h1".to_owned()),
                ("Input.insertText".to_owned(), "h2".to_owned()),
                ("Input.insertText".to_owned(), "h3".to_owned()),
            ]
        );
    });
}
