//! The Live view's driver over fake frame sources and outputs, and its
//! channel over an in-memory WebSocket, on the paused `Clock` (ADR 0059).
#![expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    clippy::doc_markdown,
    reason = "the tests run on the test Clock (ADR 0059), the fakes' logs are read and written in one step each, and Covers lines name Feature IDs"
)]

use std::collections::{BTreeMap, VecDeque};
use std::num::NonZeroU64;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use futures_util::{Sink, Stream};
use goodfetch_protocol::audit::RefusalReason;
use goodfetch_protocol::live_view::{
    LiveViewEnd, LiveViewEngineMessage, LiveViewScreen, LiveViewTab, LiveViewTier,
};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::settings::{SettingLimit, SettingsLayer};
use rstest::rstest;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::{Error, Message};

use super::driver::Frame;
use super::{
    Admission, Channel, ControlTimings, Diagnosis, FrameSize, FrameSource, LiveView, NotWatched,
    SourceFrame, Tiers, VideoOutput, ViewerRole, Viewing, WatchFailure, WatchedSession,
    WatchedSessions, Watching,
};
use crate::clock::Clock;
use crate::mask::Masks;
use crate::tasks::{BlockingPolicy, TaskOwner};

const TOKEN: &str = "the-daemon-token";

fn session() -> SessionId {
    SessionId("s1".to_owned())
}

fn page(name: &str) -> PageId {
    PageId(name.to_owned())
}

fn screen(width: u32, height: u32, device_pixel_ratio: f64) -> LiveViewScreen {
    LiveViewScreen {
        width,
        height,
        device_pixel_ratio,
    }
}

fn source_frame(data: &str) -> SourceFrame {
    SourceFrame {
        width: 800.0,
        height: 600.0,
        data: data.to_owned(),
    }
}

/// How a fake source answers `start`.
#[derive(Clone)]
enum Start {
    Answers,
    Delayed(Duration, Clock),
    Fails(WatchFailure),
    Never,
}

/// What the fake sources were asked, in order.
#[derive(Default)]
struct Log(Vec<String>);

/// A tier that captures as its test says: each `start` and `stop` logged
/// under its name, its frames those the test sends.
struct Source {
    name: &'static str,
    log: Arc<Mutex<Log>>,
    start: Start,
    frames: mpsc::UnboundedReceiver<Result<SourceFrame, WatchFailure>>,
}

impl FrameSource for Source {
    fn tier(&self) -> LiveViewTier {
        LiveViewTier::Screencast
    }

    fn start<'a>(
        &'a mut self,
        page: &'a PageId,
        size: FrameSize,
    ) -> Watching<'a, Result<(), WatchFailure>> {
        self.log.lock().unwrap().0.push(format!(
            "{} start {} {}x{}",
            self.name, page.0, size.width, size.height
        ));
        let start = self.start.clone();
        Box::pin(async move {
            match start {
                Start::Answers => Ok(()),
                Start::Delayed(delay, clock) => {
                    clock.sleep(delay).await;
                    Ok(())
                }
                Start::Fails(failure) => Err(failure),
                Start::Never => std::future::pending().await,
            }
        })
    }

    fn next(&mut self) -> Watching<'_, Result<SourceFrame, WatchFailure>> {
        Box::pin(async move {
            self.frames
                .recv()
                .await
                .unwrap_or(Err(WatchFailure::BrowserGone))
        })
    }

    fn stop(&mut self) -> Watching<'_, ()> {
        self.log
            .lock()
            .unwrap()
            .0
            .push(format!("{} stop", self.name));
        Box::pin(async {})
    }
}

/// The open Sessions, each watch of one taking its next entry.
#[derive(Default)]
struct Sessions(Mutex<BTreeMap<SessionId, VecDeque<WatchedSession>>>);

impl WatchedSessions for Sessions {
    fn watch(&self, session: &SessionId) -> Option<WatchedSession> {
        self.0.lock().unwrap().get_mut(session)?.pop_front()
    }
}

/// A Live view of one Session, `s1`, with tabs `p1` then `p2`, captured by
/// one source per entry of `starts`, named `a`, `b`, … in that order.
struct Watched {
    live_view: LiveView,
    owner: TaskOwner,
    log: Arc<Mutex<Log>>,
    tabs: watch::Sender<Vec<PageId>>,
    _pause: watch::Sender<Option<super::WatchedPause>>,
    frames: Vec<mpsc::UnboundedSender<Result<SourceFrame, WatchFailure>>>,
    clock: Clock,
}

impl Watched {
    fn new(starts: &[Start]) -> Self {
        let log = Arc::new(Mutex::new(Log::default()));
        let (tabs, tabs_now) = watch::channel(vec![page("p1"), page("p2")]);
        let mut frames = Vec::new();
        let mut sources: Vec<Box<dyn FrameSource>> = Vec::new();
        for (start, name) in starts.iter().zip(["a", "b", "c"]) {
            let (sender, receiver) = mpsc::unbounded_channel();
            frames.push(sender);
            sources.push(Box::new(Source {
                name,
                log: Arc::clone(&log),
                start: start.clone(),
                frames: receiver,
            }));
        }
        let sessions = Sessions::default();
        let (pause_tx, pause_rx) = watch::channel(None);
        sessions.0.lock().unwrap().insert(
            session(),
            VecDeque::from([WatchedSession {
                tabs: tabs_now,
                sources,
                pause: pause_rx,
                pause_responder: None,
                input_dispatcher: None,
                control_timings: None,
                run_id: None,
                charging: None,
            }]),
        );
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let sessions: Arc<dyn WatchedSessions> = Arc::new(sessions);
        let live_view = LiveView::with_settings(Arc::from([sessions]), &owner, clock, None);
        Self {
            live_view,
            owner,
            log,
            tabs,
            _pause: pause_tx,
            frames,
            clock,
        }
    }

    fn viewer(&self, screen: LiveViewScreen) -> Viewing {
        self.live_view
            .watch(
                &session(),
                screen,
                10,
                Tiers::Any,
                "tester".to_owned(),
                ControlTimings::default(),
            )
            .unwrap()
    }

    /// What the sources were asked since last read.
    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut self.log.lock().unwrap().0)
    }

    fn capture(&self, source: usize, data: &str) {
        self.frames[source].send(Ok(source_frame(data))).unwrap();
    }

    fn fail(&self, source: usize, failure: WatchFailure) {
        self.frames[source].send(Err(failure)).unwrap();
    }

    /// Lets every task run until all wait.
    async fn settle(&self) {
        self.clock.sleep(Duration::from_millis(1)).await;
    }
}

/// The frames a viewer was sent, by number.
#[derive(Default)]
struct Collected(Vec<u64>);

impl VideoOutput for Collected {
    fn send<'a>(&'a mut self, frame: &'a Frame) -> Watching<'a, Result<(), WatchFailure>> {
        self.0.push(frame.number);
        Box::pin(async { Ok(()) })
    }
}

/// What `viewing` is told, frames to `output`, until nothing changes.
async fn told(viewing: &mut Viewing, output: &mut Collected) -> Vec<LiveViewEngineMessage> {
    let news = viewing.news();
    viewing.send_due(output).await.unwrap();
    news
}

fn tabs_message(shown: &str) -> LiveViewEngineMessage {
    LiveViewEngineMessage::Tabs {
        tabs: vec![
            LiveViewTab {
                page: page("p1"),
                paused: false,
            },
            LiveViewTab {
                page: page("p2"),
                paused: false,
            },
        ],
        shown: Some(page(shown)),
    }
}

fn ended(reason: LiveViewEnd) -> LiveViewEngineMessage {
    LiveViewEngineMessage::Ended { reason }
}

#[test]
fn the_capture_fills_the_largest_screen_watching_in_device_pixels() {
    goodfetch_test_support::runtime().block_on(async {
        let watched = Watched::new(&[Start::Answers]);
        let first = watched.viewer(screen(800, 600, 2.0));
        watched.settle().await;
        assert_eq!(watched.asked(), ["a start p2 1600x1200"]);

        let second = watched.viewer(screen(1920, 1080, 1.0));
        watched.settle().await;
        assert_eq!(watched.asked(), ["a stop", "a start p2 1920x1200"]);

        drop(second);
        watched.settle().await;
        assert_eq!(watched.asked(), ["a stop", "a start p2 1600x1200"]);
        drop(first);
    });
}

#[test]
fn a_slow_viewer_gets_only_the_newest_frame_once_it_acknowledged() {
    goodfetch_test_support::runtime().block_on(async {
        let watched = Watched::new(&[Start::Answers]);
        let mut viewing = watched.viewer(screen(800, 600, 1.0));
        let mut output = Collected::default();
        watched.settle().await;
        assert_eq!(told(&mut viewing, &mut output).await, [tabs_message("p2")]);

        watched.capture(0, "one");
        watched.settle().await;
        told(&mut viewing, &mut output).await;
        for data in ["two", "three", "four"] {
            watched.capture(0, data);
        }
        watched.settle().await;
        told(&mut viewing, &mut output).await;
        assert_eq!(output.0, [1], "nothing more before the acknowledgement");

        viewing.acknowledge(1);
        told(&mut viewing, &mut output).await;
        assert_eq!(output.0, [1, 4], "then the newest, never those between");
        told(&mut viewing, &mut output).await;
        assert_eq!(output.0, [1, 4], "and each frame once");
    });
}

#[test]
fn a_viewer_slow_or_gone_holds_up_no_other() {
    goodfetch_test_support::runtime().block_on(async {
        let watched = Watched::new(&[Start::Answers]);
        let mut slow = watched.viewer(screen(800, 600, 1.0));
        let mut quick = watched.viewer(screen(800, 600, 1.0));
        let (mut slow_frames, mut quick_frames) = (Collected::default(), Collected::default());
        for data in ["one", "two"] {
            watched.capture(0, data);
            watched.settle().await;
            told(&mut slow, &mut slow_frames).await;
            told(&mut quick, &mut quick_frames).await;
            quick.acknowledge(quick_frames.0.last().copied().unwrap());
        }
        assert_eq!((slow_frames.0, quick_frames.0), (vec![1], vec![1, 2]));
    });
}

#[test]
fn a_viewer_past_the_limit_is_refused_until_one_leaves() {
    goodfetch_test_support::runtime().block_on(async {
        let watched = Watched::new(&[Start::Answers]);
        let watch = || {
            watched.live_view.watch(
                &session(),
                screen(800, 600, 1.0),
                2,
                Tiers::Any,
                "tester".to_owned(),
                ControlTimings::default(),
            )
        };
        let first = watch().unwrap();
        let _second = watch().unwrap();
        assert_eq!(watch().err(), Some(NotWatched::ViewerLimit));

        drop(first);
        assert!(watch().is_ok());
    });
}

#[test]
fn a_session_no_driver_offers_or_no_tier_takes_is_not_watched() {
    goodfetch_test_support::runtime().block_on(async {
        let watched = Watched::new(&[Start::Answers]);
        let other = SessionId("s2".to_owned());
        let screen = screen(800, 600, 1.0);
        assert_eq!(
            watched
                .live_view
                .watch(
                    &other,
                    screen,
                    10,
                    Tiers::Any,
                    "tester".to_owned(),
                    ControlTimings::default(),
                )
                .err(),
            Some(NotWatched::UnknownSession)
        );

        let none = Watched::new(&[]);
        assert_eq!(
            none.live_view
                .watch(
                    &session(),
                    screen,
                    10,
                    Tiers::Any,
                    "tester".to_owned(),
                    ControlTimings::default(),
                )
                .err(),
            Some(NotWatched::NoTier)
        );
    });
}

#[test]
fn the_capture_stops_once_the_last_viewer_left() {
    goodfetch_test_support::runtime().block_on(async {
        let watched = Watched::new(&[Start::Answers]);
        let first = watched.viewer(screen(800, 600, 1.0));
        let second = watched.viewer(screen(800, 600, 1.0));
        watched.settle().await;
        watched.asked();

        drop(first);
        watched.settle().await;
        assert!(watched.asked().is_empty(), "a viewer still watches");
        drop(second);
        watched.settle().await;
        assert_eq!(watched.asked(), ["a stop"]);
        assert_eq!(
            watched
                .live_view
                .watch(
                    &session(),
                    screen(800, 600, 1.0),
                    10,
                    Tiers::Any,
                    "tester".to_owned(),
                    ControlTimings::default(),
                )
                .err(),
            Some(NotWatched::UnknownSession),
            "a viewer after the end asks the driver of Sessions again"
        );
        assert_eq!(watched.owner.running(), 0);
    });
}

/// What each failure of a capture comes to: the failure table every
/// translation point maps into.
#[rstest]
#[case::page_gone(WatchFailure::PageGone, &["a stop", "a start p1 800x600"], None)]
#[case::capture_refused(WatchFailure::CaptureRefused(Diagnosis::new("no")), &["a stop", "b start p2 800x600"], None)]
#[case::capture_timed_out(WatchFailure::CaptureTimedOut, &["a stop", "b start p2 800x600"], None)]
#[case::fell_behind(WatchFailure::FellBehind, &["a stop", "a start p2 800x600"], None)]
#[case::unrecognized(WatchFailure::Unrecognized(Diagnosis::new("odd")), &["a stop", "b start p2 800x600"], None)]
#[case::browser_gone(WatchFailure::BrowserGone, &["a stop"], Some(LiveViewEnd::CaptureLost))]
#[case::viewer_gone(WatchFailure::ViewerGone, &["a stop"], Some(LiveViewEnd::CaptureLost))]
fn a_failed_capture_shows_another_tab_takes_another_tier_or_ends(
    #[case] failure: WatchFailure,
    #[case] asked: &[&str],
    #[case] end: Option<LiveViewEnd>,
) {
    goodfetch_test_support::runtime().block_on(async {
        let watched = Watched::new(&[Start::Answers, Start::Answers]);
        let mut viewing = watched.viewer(screen(800, 600, 1.0));
        let mut output = Collected::default();
        watched.settle().await;
        told(&mut viewing, &mut output).await;
        watched.asked();

        watched.fail(0, failure);
        watched.settle().await;
        assert_eq!(watched.asked(), asked);
        let news = told(&mut viewing, &mut output).await;
        let told_end = news
            .into_iter()
            .find(|message| matches!(message, LiveViewEngineMessage::Ended { .. }));
        assert_eq!(told_end, end.map(ended));
    });
}

#[derive(Clone, Copy)]
enum BehindStep {
    FellBehind(usize),
    Frame(usize),
}

#[rstest]
#[case::falls_back_after_bound(
    &[Start::Answers, Start::Answers],
    &[
        BehindStep::FellBehind(0),
        BehindStep::FellBehind(0),
        BehindStep::FellBehind(0),
        BehindStep::FellBehind(0),
    ],
    &[
        "a stop", "a start p2 800x600",
        "a stop", "a start p2 800x600",
        "a stop", "a start p2 800x600",
        "a stop", "b start p2 800x600",
    ],
    None,
)]
#[case::ends_capture_lost_with_no_tier_left(
    &[Start::Answers],
    &[
        BehindStep::FellBehind(0),
        BehindStep::FellBehind(0),
        BehindStep::FellBehind(0),
        BehindStep::FellBehind(0),
    ],
    &[
        "a stop", "a start p2 800x600",
        "a stop", "a start p2 800x600",
        "a stop", "a start p2 800x600",
        "a stop",
    ],
    Some(LiveViewEnd::CaptureLost),
)]
#[case::frame_resets_consecutive_count(
    &[Start::Answers, Start::Answers],
    &[
        BehindStep::FellBehind(0),
        BehindStep::FellBehind(0),
        BehindStep::FellBehind(0),
        BehindStep::Frame(0),
        BehindStep::FellBehind(0),
        BehindStep::FellBehind(0),
        BehindStep::FellBehind(0),
    ],
    &[
        "a stop", "a start p2 800x600",
        "a stop", "a start p2 800x600",
        "a stop", "a start p2 800x600",
        "a stop", "a start p2 800x600",
        "a stop", "a start p2 800x600",
        "a stop", "a start p2 800x600",
    ],
    None,
)]
#[case::falls_back_when_bound_hit_again_after_reset(
    &[Start::Answers, Start::Answers],
    &[
        BehindStep::FellBehind(0),
        BehindStep::FellBehind(0),
        BehindStep::FellBehind(0),
        BehindStep::Frame(0),
        BehindStep::FellBehind(0),
        BehindStep::FellBehind(0),
        BehindStep::FellBehind(0),
        BehindStep::FellBehind(0),
    ],
    &[
        "a stop", "a start p2 800x600",
        "a stop", "a start p2 800x600",
        "a stop", "a start p2 800x600",
        "a stop", "a start p2 800x600",
        "a stop", "a start p2 800x600",
        "a stop", "a start p2 800x600",
        "a stop", "b start p2 800x600",
    ],
    None,
)]
#[case::next_tier_gets_its_own_restart_budget(
    &[Start::Answers, Start::Answers],
    &[
        BehindStep::FellBehind(0),
        BehindStep::FellBehind(0),
        BehindStep::FellBehind(0),
        BehindStep::FellBehind(0),
        BehindStep::FellBehind(1),
    ],
    &[
        "a stop", "a start p2 800x600",
        "a stop", "a start p2 800x600",
        "a stop", "a start p2 800x600",
        "a stop", "b start p2 800x600",
        "b stop", "b start p2 800x600",
    ],
    None,
)]
fn consecutive_fell_behind_restarts_are_bounded_and_reset_on_frame(
    #[case] starts: &[Start],
    #[case] steps: &[BehindStep],
    #[case] asked: &[&str],
    #[case] end: Option<LiveViewEnd>,
) {
    goodfetch_test_support::runtime().block_on(async {
        let watched = Watched::new(starts);
        let mut viewing = watched.viewer(screen(800, 600, 1.0));
        let mut output = Collected::default();
        watched.settle().await;
        told(&mut viewing, &mut output).await;
        watched.asked();

        for &step in steps {
            match step {
                BehindStep::FellBehind(source) => watched.fail(source, WatchFailure::FellBehind),
                BehindStep::Frame(source) => watched.capture(source, "frame"),
            }
            watched.settle().await;
        }
        assert_eq!(watched.asked(), asked);
        let news = told(&mut viewing, &mut output).await;
        let told_end = news
            .into_iter()
            .find(|message| matches!(message, LiveViewEngineMessage::Ended { .. }));
        assert_eq!(told_end, end.map(ended));
    });
}

#[test]
fn a_page_gone_shows_the_next_tab_and_no_frame_of_it() {
    goodfetch_test_support::runtime().block_on(async {
        let watched = Watched::new(&[Start::Answers]);
        let mut viewing = watched.viewer(screen(800, 600, 1.0));
        let mut output = Collected::default();
        watched.capture(0, "of p2");
        watched.settle().await;
        told(&mut viewing, &mut output).await;
        viewing.acknowledge(1);

        watched.fail(0, WatchFailure::PageGone);
        watched.settle().await;
        assert_eq!(told(&mut viewing, &mut output).await, [tabs_message("p1")]);
        assert_eq!(output.0, [1]);
    });
}

#[test]
fn the_last_tier_failing_loses_the_capture() {
    goodfetch_test_support::runtime().block_on(async {
        let watched = Watched::new(&[
            Start::Answers,
            Start::Fails(WatchFailure::CaptureRefused(Diagnosis::new("no"))),
        ]);
        let mut viewing = watched.viewer(screen(800, 600, 1.0));
        let mut output = Collected::default();
        watched.settle().await;
        told(&mut viewing, &mut output).await;

        watched.fail(0, WatchFailure::CaptureTimedOut);
        watched.settle().await;
        assert_eq!(
            watched.asked(),
            [
                "a start p2 800x600",
                "a stop",
                "b start p2 800x600",
                "b stop"
            ]
        );
        assert_eq!(
            told(&mut viewing, &mut output).await,
            [ended(LiveViewEnd::CaptureLost)]
        );
    });
}

#[test]
fn a_tier_that_never_starts_times_out_into_the_next() {
    goodfetch_test_support::runtime().block_on(async {
        let watched = Watched::new(&[Start::Never, Start::Answers]);
        let _viewing = watched.viewer(screen(800, 600, 1.0));
        watched.clock.sleep(Duration::from_secs(11)).await;
        assert_eq!(
            watched.asked(),
            ["a start p2 800x600", "a stop", "b start p2 800x600"]
        );
    });
}

#[test]
fn a_tab_opened_is_shown_and_a_closed_session_ends_the_watch() {
    goodfetch_test_support::runtime().block_on(async {
        let watched = Watched::new(&[Start::Answers]);
        let mut viewing = watched.viewer(screen(800, 600, 1.0));
        let mut output = Collected::default();
        watched.settle().await;
        told(&mut viewing, &mut output).await;
        watched.asked();

        watched.tabs.send_modify(|tabs| tabs.push(page("p3")));
        watched.settle().await;
        assert_eq!(watched.asked(), ["a stop", "a start p3 800x600"]);
        let Some(LiveViewEngineMessage::Tabs { shown, .. }) =
            told(&mut viewing, &mut output).await.pop()
        else {
            panic!("the tabs are told");
        };
        assert_eq!(shown, Some(page("p3")));

        let Watched { tabs, .. } = &watched;
        drop(tabs.clone());
        watched.tabs.send_replace(Vec::new());
        watched.settle().await;
        assert!(watched.asked().contains(&"a stop".to_owned()));
    });
}

#[test]
fn the_daemon_stopping_ends_every_watch() {
    goodfetch_test_support::runtime().block_on(async {
        let watched = Watched::new(&[Start::Answers]);
        let mut viewing = watched.viewer(screen(800, 600, 1.0));
        let mut output = Collected::default();
        watched.settle().await;
        told(&mut viewing, &mut output).await;

        watched.live_view.stop().await;
        assert_eq!(watched.asked(), ["a start p2 800x600", "a stop"]);
        assert_eq!(
            told(&mut viewing, &mut output).await,
            [ended(LiveViewEnd::DaemonStopping)]
        );
    });
}

#[test]
fn a_session_closing_ends_the_watch() {
    goodfetch_test_support::runtime().block_on(async {
        let Watched {
            live_view,
            log,
            tabs,
            _pause,
            clock,
            owner: _owner,
            frames: _frames,
        } = Watched::new(&[Start::Answers]);
        let mut viewing = live_view
            .watch(
                &session(),
                screen(800, 600, 1.0),
                10,
                Tiers::Any,
                "tester".to_owned(),
                ControlTimings::default(),
            )
            .unwrap();
        let mut output = Collected::default();
        clock.sleep(Duration::from_millis(1)).await;
        told(&mut viewing, &mut output).await;

        drop(tabs);
        clock.sleep(Duration::from_millis(1)).await;
        assert_eq!(
            log.lock().unwrap().0.last().map(String::as_str),
            Some("a stop")
        );
        assert_eq!(
            told(&mut viewing, &mut output).await,
            [ended(LiveViewEnd::SessionClosed)]
        );
    });
}

/// One end of an in-memory WebSocket.
struct Socket {
    incoming: mpsc::UnboundedReceiver<Message>,
    outgoing: mpsc::UnboundedSender<Message>,
}

impl Stream for Socket {
    type Item = Result<Message, Error>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.incoming
            .poll_recv(context)
            .map(|message| message.map(Ok))
    }
}

impl Sink<Message> for Socket {
    type Error = Error;

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, message: Message) -> Result<(), Error> {
        self.outgoing
            .send(message)
            .map_err(|_| Error::ConnectionClosed)
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Error>> {
        Poll::Ready(Ok(()))
    }
}

/// The viewer's end.
struct Viewer {
    sends: mpsc::UnboundedSender<Message>,
    receives: mpsc::UnboundedReceiver<Message>,
}

impl Viewer {
    fn say(&self, message: &Value) {
        self.sends.send(Message::text(message.to_string())).unwrap();
    }

    /// Every message it was sent so far, as JSON.
    fn heard(&mut self) -> Vec<Value> {
        let mut heard = Vec::new();
        while let Ok(message) = self.receives.try_recv() {
            let Message::Text(text) = message else {
                continue;
            };
            heard.push(serde_json::from_str(text.as_str()).unwrap());
        }
        heard
    }

    /// Waits for the next JSON text message from the engine.
    async fn hear(&mut self) -> Value {
        loop {
            let message = self
                .receives
                .recv()
                .await
                .expect("expected engine message on Live view channel");
            if let Message::Text(text) = message {
                return serde_json::from_str(text.as_str()).unwrap();
            }
        }
    }
}

fn socket() -> (Socket, Viewer) {
    let (sends, incoming) = mpsc::unbounded_channel();
    let (outgoing, receives) = mpsc::unbounded_channel();
    (Socket { incoming, outgoing }, Viewer { sends, receives })
}

fn channel(watched: &Watched, admission: Admission) -> Channel {
    Channel {
        live_view: watched.live_view.clone(),
        token: Arc::from(TOKEN),
        person: Arc::from("tester"),
        role: ViewerRole::Operator,
        masks: Masks::new(),
        clock: watched.clock,
        admission,
        linger: crate::waits::Waits::catalog_defaults().connection_linger,
        deadline: Some(watched.clock.now() + Duration::from_secs(5)),
        max_open_size: 4096,
        group_router: None,
        origin: None,
        origin_matches_daemon: true,
    }
}

fn open(token: &str) -> Value {
    json!({
        "kind": "open",
        "token": token,
        "session": "s1",
        "screen": { "width": 800, "height": 600, "device_pixel_ratio": 1.0 },
    })
}

/// What a channel whose viewer says `first` comes to, and what it heard.
fn opened_with(first: Option<Value>) -> (Result<(), RefusalReason>, Vec<Value>) {
    goodfetch_test_support::runtime().block_on(async {
        let watched = Watched::new(&[Start::Answers]);
        let (socket, mut viewer) = socket();
        if let Some(first) = first {
            viewer.say(&first);
        }
        let served = super::serve(
            channel(&watched, Admission::of(None)),
            socket,
            std::future::pending(),
        )
        .await;
        (served, viewer.heard())
    })
}

#[rstest]
#[case::not_open(Some(json!({"kind": "screen", "screen": {"width": 1, "height": 1, "device_pixel_ratio": 1.0}})), RefusalReason::HelloNotFirst)]
#[case::no_json(Some(json!("open")), RefusalReason::HelloNotFirst)]
#[case::token_missing(Some(json!({"kind": "open", "session": "s1"})), RefusalReason::TokenMissing)]
#[case::token_wrong(Some(open("another-token")), RefusalReason::TokenWrong)]
#[case::too_large(Some(json!({"kind": "open", "token": TOKEN, "pad": "x".repeat(5000)})), RefusalReason::HelloTooLarge)]
#[case::too_late(None, RefusalReason::HelloTimedOut)]
fn a_channel_that_does_not_open_with_the_token_is_closed_unanswered(
    #[case] first: Option<Value>,
    #[case] refused: RefusalReason,
) {
    assert_eq!(opened_with(first), (Err(refused), Vec::new()));
}

#[test]
fn an_open_with_the_token_but_no_screen_is_answered_invalid_params() {
    let mut first = open(TOKEN);
    first.as_object_mut().unwrap().remove("screen");
    let (served, heard) = opened_with(Some(first));
    assert_eq!(served, Ok(()));
    assert_eq!(heard.len(), 1);
    assert_eq!(heard[0]["kind"], "error");
    assert_eq!(heard[0]["error"]["code"], -32602);
}

#[test]
fn a_channel_opens_then_tells_the_tabs_and_paces_frames_by_acknowledgement() {
    goodfetch_test_support::runtime().block_on(async {
        let watched = Watched::new(&[Start::Answers]);
        let (socket, mut viewer) = socket();
        let (stop, stopping) = tokio::sync::oneshot::channel::<()>();
        let serving = super::serve(channel(&watched, Admission::of(None)), socket, async {
            let _ = stopping.await;
        });
        let test = async {
            viewer.say(&open(TOKEN));
            watched.settle().await;
            let kinds: Vec<Value> = viewer
                .heard()
                .iter()
                .map(|heard| heard["kind"].clone())
                .collect();
            assert_eq!(kinds, ["opened", "tabs"]);

            watched.capture(0, "one");
            watched.capture(0, "two");
            watched.settle().await;
            watched.capture(0, "three");
            watched.settle().await;
            let heard = viewer.heard();
            assert_eq!(heard.len(), 1);
            assert_eq!(heard[0]["kind"], "frame");
            let first = heard[0]["frame"].as_u64().unwrap();

            viewer.say(&json!({"kind": "tab", "page": "p1"}));
            watched.settle().await;
            assert_eq!(
                viewer.heard()[0]["error"]["code"],
                -32601,
                "known, not carried yet"
            );

            viewer.say(&json!({"kind": "acknowledge", "frame": first}));
            watched.settle().await;
            let heard = viewer.heard();
            assert_eq!(heard.len(), 1);
            assert_eq!(heard[0]["data"], "three");

            let _ = stop.send(());
            watched.settle().await;
            assert_eq!(
                viewer.heard(),
                [json!({"kind": "ended", "reason": "daemon_stopping"})]
            );
        };
        let (served, ()) = tokio::join!(serving, test);
        assert_eq!(served, Ok(()));
    });
}

#[test]
fn a_viewer_past_max_viewers_is_answered_live_view_viewer_limit() {
    goodfetch_test_support::runtime().block_on(async {
        let watched = Watched::new(&[Start::Answers]);
        let _watching = watched.viewer(screen(800, 600, 1.0));
        let limit = SettingLimit {
            key: "live_view.max_viewers".to_owned(),
            value: json!(1),
            layer: SettingsLayer::UserConfiguration,
            origin: None,
        };
        let admission = Admission {
            max_viewers: NonZeroU64::MIN,
            limit,
            ..Admission::of(None)
        };
        let (socket, mut viewer) = socket();
        viewer.say(&open(TOKEN));
        let served =
            super::serve(channel(&watched, admission), socket, std::future::pending()).await;
        assert_eq!(served, Ok(()));
        let heard = viewer.heard();
        assert_eq!(heard.len(), 1);
        assert_eq!(heard[0]["error"]["data"]["code"], "live_view_viewer_limit");
        assert_eq!(
            heard[0]["error"]["data"]["limit"],
            json!({"key": "live_view.max_viewers", "value": 1, "layer": "user_configuration"})
        );
    });
}

#[test]
fn the_settings_default_to_ten_viewers_and_any_tier() {
    let admission = Admission::of(None);
    assert_eq!(admission.max_viewers.get(), 10);
    assert_eq!(admission.limit.value, json!(10));
    assert_eq!(admission.tiers, Tiers::Any);
}

#[test]
fn a_frame_is_encoded_once_for_every_viewer() {
    struct Texts(Vec<tokio_tungstenite::tungstenite::Utf8Bytes>);
    impl VideoOutput for Texts {
        fn send<'a>(&'a mut self, frame: &'a Frame) -> Watching<'a, Result<(), WatchFailure>> {
            self.0.push(frame.text());
            self.0.push(frame.text());
            Box::pin(async { Ok(()) })
        }
    }
    goodfetch_test_support::runtime().block_on(async {
        let watched = Watched::new(&[Start::Answers]);
        let mut viewing = watched.viewer(screen(800, 600, 1.0));
        watched.capture(0, "one");
        watched.settle().await;
        let mut texts = Texts(Vec::new());
        viewing.send_due(&mut texts).await.unwrap();
        assert_eq!(texts.0[0].as_str().as_ptr(), texts.0[1].as_str().as_ptr());
        let frame: Value = serde_json::from_str(texts.0[0].as_str()).unwrap();
        assert_eq!(
            frame,
            json!({"kind": "frame", "frame": 1, "page": "p2", "width": 800.0, "height": 600.0, "data": "one"})
        );
    });
}

/// A paused Session announces its Human pause and `paused: true` tab on the
/// channel, routes Done (refusing unmet `until` with
/// `human_pause_condition_unmet`) and Decline, refuses any close-page message,
/// and leaves the pause waiting when the viewer disconnects.
///
struct PauseSessions {
    tabs: watch::Sender<Vec<PageId>>,
    pause: watch::Sender<Option<super::WatchedPause>>,
    responder: Arc<dyn super::LiveViewPauseResponder>,
    frame_senders: Mutex<Vec<mpsc::UnboundedSender<Result<SourceFrame, WatchFailure>>>>,
}

impl WatchedSessions for PauseSessions {
    fn watch(&self, id: &SessionId) -> Option<WatchedSession> {
        if *id != session() {
            return None;
        }
        let (tx, rx) = mpsc::unbounded_channel();
        self.frame_senders.lock().unwrap().push(tx);
        Some(WatchedSession {
            tabs: self.tabs.subscribe(),
            sources: vec![Box::new(Source {
                name: "s",
                log: Arc::new(Mutex::new(Log::default())),
                start: Start::Answers,
                frames: rx,
            })],
            pause: self.pause.subscribe(),
            pause_responder: Some(Arc::clone(&self.responder)),
            input_dispatcher: None,
            control_timings: None,
            run_id: None,
            charging: None,
        })
    }
}

struct FakePauseResponder {
    until_met: Arc<Mutex<bool>>,
    received: Arc<Mutex<Vec<(goodfetch_protocol::live_view::LiveViewPauseAnswer, String)>>>,
    pause_tx: watch::Sender<Option<super::WatchedPause>>,
}

impl super::LiveViewPauseResponder for FakePauseResponder {
    fn answer(
        &self,
        answer: goodfetch_protocol::live_view::LiveViewPauseAnswer,
        person: String,
    ) -> Watching<'_, Result<(), crate::call_error::CallError>> {
        use goodfetch_protocol::live_view::LiveViewPauseAnswer;
        use goodfetch_protocol::page::pause::{
            HUMAN_PAUSE_CONDITION_UNMET, HumanPauseConditionUnmetDetails,
        };

        Box::pin(async move {
            self.received.lock().unwrap().push((answer.clone(), person));
            match answer {
                LiveViewPauseAnswer::Done if !*self.until_met.lock().unwrap() => {
                    Err(crate::call_error::CallError::new(
                        &HUMAN_PAUSE_CONDITION_UNMET,
                        "condition unmet",
                        &HumanPauseConditionUnmetDetails {
                            pause: "human-pause:p1:1".to_owned(),
                            until: "url: **/done".to_owned(),
                        },
                    ))
                }
                LiveViewPauseAnswer::Done | LiveViewPauseAnswer::Decline { .. } => {
                    let _ = self.pause_tx.send(None);
                    Ok(())
                }
            }
        })
    }
}

fn pause_channel(live_view: &LiveView, clock: Clock, person: &str) -> Channel {
    Channel {
        live_view: live_view.clone(),
        token: Arc::from(TOKEN),
        person: Arc::from(person),
        role: ViewerRole::Operator,
        masks: Masks::new(),
        clock,
        linger: crate::waits::Waits::catalog_defaults().connection_linger,
        admission: Admission::of(None),
        deadline: Some(clock.now() + Duration::from_secs(5)),
        max_open_size: 4096,
        group_router: None,
        origin: None,
        origin_matches_daemon: true,
    }
}

/// Covers: story:12-33, story:12-34, story:12-35, story:12-36
#[test]
fn channel_publishes_answers_and_survives_lost_viewer_for_human_pause() {
    use goodfetch_protocol::run::PauseOrigin;

    use super::WatchedPause;

    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let (tabs_tx, _) = watch::channel(vec![page("p1")]);
        let initial_pause = WatchedPause {
            id: "human-pause:p1:1".to_owned(),
            page: page("p1"),
            reason: Some("finish MFA".to_owned()),
            until: Some("url: **/done".to_owned()),
            raised_by: PauseOrigin::Program,
            since: clock.point_in_time(),
            deadline: None,
        };
        let (pause_tx, _) = watch::channel(Some(initial_pause.clone()));
        let until_met = Arc::new(Mutex::new(false));
        let received = Arc::new(Mutex::new(Vec::new()));
        let responder = Arc::new(FakePauseResponder {
            until_met: Arc::clone(&until_met),
            received: Arc::clone(&received),
            pause_tx: pause_tx.clone(),
        });
        let sessions: Arc<dyn WatchedSessions> = Arc::new(PauseSessions {
            tabs: tabs_tx,
            pause: pause_tx.clone(),
            responder,
            frame_senders: Mutex::new(Vec::new()),
        });
        let live_view = LiveView::with_settings(Arc::from([sessions]), &owner, clock, None);

        let (sock1, mut v1) = socket();
        let serve1 = super::serve(
            pause_channel(&live_view, clock, "alice"),
            sock1,
            std::future::pending(),
        );
        let drive1 = async {
            v1.say(&open(TOKEN));
            assert_eq!(v1.hear().await["kind"], "opened");
            let tabs = v1.hear().await;
            assert_eq!(tabs["tabs"][0]["paused"], json!(true));
            let paused = v1.hear().await;
            assert_eq!(paused["pause"], json!("human-pause:p1:1"));
            assert_eq!(paused["reason"], json!("finish MFA"));
            assert_eq!(paused["until"], json!("url: **/done"));

            v1.say(&json!({"kind": "close", "page": "p1"}));
            assert_eq!(v1.hear().await["kind"], "error");

            v1.say(&json!({"kind": "pause", "answer": {"answer": "done"}}));
            let unmet = v1.hear().await;
            assert_eq!(
                unmet["error"]["data"]["code"],
                json!("human_pause_condition_unmet")
            );
            drop(v1);
        };
        let (res1, ()) = tokio::join!(serve1, drive1);
        assert_eq!(res1, Ok(()));
        assert_eq!(*pause_tx.borrow(), Some(initial_pause));

        *until_met.lock().unwrap() = true;
        let (sock2, mut v2) = socket();
        let serve2 = super::serve(
            pause_channel(&live_view, clock, "bob"),
            sock2,
            std::future::pending(),
        );
        let drive2 = async {
            v2.say(&open(TOKEN));
            let _ = (v2.hear().await, v2.hear().await, v2.hear().await);
            v2.say(&json!({"kind": "pause", "answer": {"answer": "done"}}));
            let mut saw_cleared = false;
            for _ in 0..4 {
                let msg = v2.hear().await;
                if msg["kind"] == "pause" && msg.get("pause").is_none() {
                    saw_cleared = true;
                    break;
                }
            }
            assert!(saw_cleared, "expected Pause cleared message");
            drop(v2);
        };
        let (res2, ()) = tokio::join!(serve2, drive2);
        assert_eq!(res2, Ok(()));
        assert!(pause_tx.borrow().is_none());
        {
            let calls = received.lock().unwrap();
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0].1, "alice");
            assert_eq!(calls[1].1, "bob");
        }
        live_view.stop().await;
    });
}

struct RecordingDispatcher(Arc<Mutex<Vec<(PageId, goodfetch_protocol::live_view::LiveViewInput)>>>);

impl super::LiveViewInputDispatcher for RecordingDispatcher {
    fn dispatch<'a>(
        &'a self,
        page: &'a PageId,
        input: goodfetch_protocol::live_view::LiveViewInput,
    ) -> Watching<'a, Result<(), crate::call_error::CallError>> {
        self.0.lock().unwrap().push((page.clone(), input));
        Box::pin(async { Ok(()) })
    }
}

struct ControlSessions {
    tabs: watch::Sender<Vec<PageId>>,
    dispatcher: Arc<RecordingDispatcher>,
    timings: ControlTimings,
    frame_senders: Mutex<Vec<mpsc::UnboundedSender<Result<SourceFrame, WatchFailure>>>>,
}

impl WatchedSessions for ControlSessions {
    fn watch(&self, id: &SessionId) -> Option<WatchedSession> {
        if *id != session() {
            return None;
        }
        let (tx, rx) = mpsc::unbounded_channel();
        self.frame_senders.lock().unwrap().push(tx);
        let (_pause_tx, pause) = watch::channel(None);
        Some(WatchedSession {
            tabs: self.tabs.subscribe(),
            sources: vec![Box::new(Source {
                name: "s",
                log: Arc::new(Mutex::new(Log::default())),
                start: Start::Answers,
                frames: rx,
            })],
            pause,
            pause_responder: None,
            input_dispatcher: Some(
                Arc::clone(&self.dispatcher) as Arc<dyn super::LiveViewInputDispatcher>
            ),
            control_timings: Some(self.timings),
            run_id: Some(serde_json::from_value(json!("run-control")).unwrap()),
            charging: None,
        })
    }
}

fn viewer_channel(live_view: &LiveView, clock: Clock, person: &str, role: ViewerRole) -> Channel {
    Channel {
        live_view: live_view.clone(),
        token: Arc::from(TOKEN),
        person: Arc::from(person),
        role,
        masks: Masks::new(),
        clock,
        linger: crate::waits::Waits::catalog_defaults().connection_linger,
        admission: Admission::of(None),
        deadline: Some(clock.now() + Duration::from_secs(5)),
        max_open_size: 4096,
        group_router: None,
        origin: None,
        origin_matches_daemon: true,
    }
}

async fn hear_kind(viewer: &mut Viewer, expected: &str) -> Value {
    for _ in 0..16 {
        let msg = viewer.hear().await;
        if msg["kind"] == expected {
            return msg;
        }
    }
    panic!("did not receive Live view message of kind `{expected}`");
}

/// Exercises the Live view control lock end to end over in-memory WebSocket
/// channels on a paused `Clock` with a real `AuditLog`: `take` returning
/// `granted` and `queued`, `hand_back` refused with `permission_denied`,
/// `force` refused for non-operators (`Member`) and allowed for operators,
/// non-holder input dropped, holder input dispatched and resetting idle timers,
/// `idle_warning` then `idle_release` returning to `waiting` (never
/// `automation`), `request_timeout`, `deny`, and Audit entries carrying no
/// keystrokes.
///
/// Covers: story:12-50, story:12-52, story:12-53, story:12-54, story:12-56, error:permission_denied
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "sequential end-to-end control-lock scenario across three viewers and audit assertions"
)]
fn control_lock_channel_lifecycle_roles_timers_input_and_audit() {
    use crate::audit::AuditLog;
    use crate::home::Home;

    goodfetch_test_support::runtime().block_on(async {
        let env = goodfetch_test_support::TestEnv::new();
        let clock = Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let home = Home::new(env.home().to_path_buf());
        let audit = AuditLog::of(&home, None, Arc::clone(&owner));

        let dispatched = Arc::new(Mutex::new(Vec::new()));
        let (tabs_tx, _) = watch::channel(vec![page("p1")]);
        let timings = ControlTimings {
            idle_warning: Duration::from_secs(2),
            idle_release: Duration::from_secs(3),
            request_timeout: Duration::from_secs(1),
        };
        let sessions: Arc<dyn WatchedSessions> = Arc::new(ControlSessions {
            tabs: tabs_tx,
            dispatcher: Arc::new(RecordingDispatcher(Arc::clone(&dispatched))),
            timings,
            frame_senders: Mutex::new(Vec::new()),
        });
        let live_view =
            LiveView::with_settings(Arc::from([sessions]), &owner, clock, None)
                .with_audit(audit.clone());

        let (s1, mut v1) = socket();
        let (s2, mut v2) = socket();
        let (s3, mut v3) = socket();
        let serve1 = super::serve(
            viewer_channel(&live_view, clock, "alice", ViewerRole::Member),
            s1,
            std::future::pending(),
        );
        let serve2 = super::serve(
            viewer_channel(&live_view, clock, "bob", ViewerRole::Operator),
            s2,
            std::future::pending(),
        );
        let serve3 = super::serve(
            viewer_channel(&live_view, clock, "carol", ViewerRole::Viewer),
            s3,
            std::future::pending(),
        );

        let drive = async {
            v1.say(&open(TOKEN));
            assert_eq!(hear_kind(&mut v1, "opened").await["kind"], "opened");
            assert_eq!(hear_kind(&mut v1, "tabs").await["kind"], "tabs");

            v2.say(&open(TOKEN));
            assert_eq!(hear_kind(&mut v2, "opened").await["kind"], "opened");
            assert_eq!(hear_kind(&mut v2, "tabs").await["kind"], "tabs");

            v3.say(&open(TOKEN));
            assert_eq!(hear_kind(&mut v3, "opened").await["kind"], "opened");
            assert_eq!(hear_kind(&mut v3, "tabs").await["kind"], "tabs");

            // View-only viewer cannot take control.
            v3.say(&json!({"kind": "control", "act": "take"}));
            let viewer_err = hear_kind(&mut v3, "error").await;
            assert_eq!(viewer_err["error"]["data"]["code"], "permission_denied");

            // Alice (Member) takes control -> granted.
            v1.say(&json!({"kind": "control", "act": "take"}));
            let res = hear_kind(&mut v1, "control_result").await;
            assert_eq!(res["outcome"]["status"], "granted");
            assert_eq!(hear_kind(&mut v1, "control").await["holder"], "you");
            let v2_ctrl = hear_kind(&mut v2, "control").await;
            assert_eq!(v2_ctrl["holder"], "another");
            assert_eq!(v2_ctrl["holder_name"], "alice");

            // Non-holder hand_back refused with permission_denied.
            v2.say(&json!({"kind": "control", "act": "hand_back"}));
            let err = hear_kind(&mut v2, "error").await;
            assert_eq!(err["error"]["data"]["code"], "permission_denied");

            // Non-holder input dropped.
            v2.say(&json!({
                "kind": "input",
                "input": { "device": "key", "press": "down", "code": "KeyX", "key": "x" }
            }));
            clock.sleep(Duration::from_millis(50)).await;
            assert!(dispatched.lock().unwrap().is_empty());

            // Holder sends input -> dispatched and restarts idle timers.
            v1.say(&json!({
                "kind": "input",
                "input": { "device": "key", "press": "down", "code": "KeyS", "key": "secret-keystroke" }
            }));
            clock.sleep(Duration::from_millis(50)).await;
            assert_eq!(dispatched.lock().unwrap().len(), 1);

            // Idle warning then idle release -> waiting (never automation).
            clock.sleep(Duration::from_secs(2)).await;
            assert_eq!(hear_kind(&mut v1, "idle_warning").await["kind"], "idle_warning");
            clock.sleep(Duration::from_secs(1)).await;
            let rel = hear_kind(&mut v1, "released").await;
            assert_eq!(rel["reason"], "idle");
            let after_idle = hear_kind(&mut v1, "control").await;
            assert_eq!(after_idle["holder"], "waiting");

            // Alice takes again; Bob requests -> queued; Alice denies -> denied.
            v1.say(&json!({"kind": "control", "act": "take"}));
            assert_eq!(hear_kind(&mut v1, "control_result").await["outcome"]["status"], "granted");
            let _ = hear_kind(&mut v1, "control").await;
            let _ = hear_kind(&mut v2, "control").await;

            v2.say(&json!({"kind": "control", "act": "take"}));
            let queued = hear_kind(&mut v2, "control_result").await;
            assert_eq!(queued["outcome"]["status"], "queued");
            assert_eq!(queued["outcome"]["holder"], "alice");
            let req = hear_kind(&mut v1, "control_request").await;
            assert_eq!(req["requester"], "bob");

            v1.say(&json!({"kind": "control", "act": "deny"}));
            let denied = hear_kind(&mut v2, "control_request_ended").await;
            assert_eq!(denied["reason"], "denied");

            // Bob requests again and request_timeout passes control to Bob.
            v2.say(&json!({"kind": "control", "act": "take"}));
            assert_eq!(hear_kind(&mut v2, "control_result").await["outcome"]["status"], "queued");
            let _ = hear_kind(&mut v1, "control_request").await;
            clock.sleep(Duration::from_secs(1)).await;
            assert_eq!(hear_kind(&mut v1, "released").await["reason"], "granted");
            assert_eq!(hear_kind(&mut v2, "control").await["holder"], "you");
            assert_eq!(hear_kind(&mut v1, "control").await["holder"], "another");

            // Member Alice cannot force -> permission_denied.
            v1.say(&json!({"kind": "control", "act": "force"}));
            let force_err = hear_kind(&mut v1, "error").await;
            assert_eq!(force_err["error"]["data"]["code"], "permission_denied");

            // Bob hands back; Alice takes; Operator Bob forces -> forced.
            v2.say(&json!({"kind": "control", "act": "hand_back"}));
            assert_eq!(hear_kind(&mut v2, "control").await["holder"], "automation");
            let _ = hear_kind(&mut v1, "control").await;

            v1.say(&json!({"kind": "control", "act": "take"}));
            assert_eq!(hear_kind(&mut v1, "control_result").await["outcome"]["status"], "granted");
            let _ = hear_kind(&mut v1, "control").await;
            let _ = hear_kind(&mut v2, "control").await;

            v2.say(&json!({"kind": "control", "act": "force"}));
            assert_eq!(hear_kind(&mut v1, "released").await["reason"], "forced");
            assert_eq!(hear_kind(&mut v2, "control").await["holder"], "you");

            v2.say(&json!({"kind": "control", "act": "hand_back"}));
            assert_eq!(hear_kind(&mut v2, "control").await["holder"], "automation");

            drop(v1);
            drop(v2);
            drop(v3);
        };

        let (r1, r2, r3, ()) = tokio::join!(serve1, serve2, serve3, drive);
        assert_eq!((r1, r2, r3), (Ok(()), Ok(()), Ok(())));
        live_view.stop().await;

        let entries = audit.export().unwrap();
        let kinds: Vec<&str> = entries.iter().map(|e| e.entry.kind.as_str()).collect();
        assert!(kinds.contains(&"live_view_control_taken"), "{kinds:?}");
        assert!(kinds.contains(&"live_view_input_started"), "{kinds:?}");
        assert!(kinds.contains(&"live_view_input_ended"), "{kinds:?}");
        assert!(kinds.contains(&"live_view_control_handed_back"), "{kinds:?}");
        let serialized = serde_json::to_string(&entries).unwrap();
        assert!(
            !serialized.contains("secret-keystroke"),
            "Audit log must never record keystrokes: {serialized}"
        );
    });
}

struct RecordingObserver(Arc<Mutex<Vec<String>>>);

impl super::LiveViewControlObserver for RecordingObserver {
    fn control_taken(&self, holder: &str) {
        self.0.lock().unwrap().push(format!("taken:{holder}"));
    }

    fn control_released(&self) {
        self.0.lock().unwrap().push("released".to_owned());
    }
}

struct HandBackResponder {
    allow_resume: Arc<Mutex<bool>>,
    pause: watch::Sender<Option<super::WatchedPause>>,
    calls: Arc<Mutex<Vec<String>>>,
}

impl super::LiveViewPauseResponder for HandBackResponder {
    fn answer(
        &self,
        _answer: goodfetch_protocol::live_view::LiveViewPauseAnswer,
        _person: String,
    ) -> Watching<'_, Result<(), crate::call_error::CallError>> {
        Box::pin(async { Ok(()) })
    }

    fn hand_back(
        &self,
        person: String,
        _require_condition_or_page_check: bool,
    ) -> Watching<'_, super::HandBackOutcome> {
        self.calls.lock().unwrap().push(person);
        let ok = *self.allow_resume.lock().unwrap();
        if ok {
            self.pause.send_replace(None);
            Box::pin(async { super::HandBackOutcome::Resumed })
        } else {
            Box::pin(async { super::HandBackOutcome::StillWaiting })
        }
    }
}

struct ObservedSessions {
    tabs: watch::Sender<Vec<PageId>>,
    pause: watch::Sender<Option<super::WatchedPause>>,
    responder: Arc<dyn super::LiveViewPauseResponder>,
    observer: Arc<dyn super::LiveViewControlObserver>,
    frame_senders: Mutex<Vec<mpsc::UnboundedSender<Result<SourceFrame, WatchFailure>>>>,
}

impl WatchedSessions for ObservedSessions {
    fn watch(&self, id: &SessionId) -> Option<WatchedSession> {
        if *id != session() {
            return None;
        }
        let (tx, rx) = mpsc::unbounded_channel();
        self.frame_senders.lock().unwrap().push(tx);
        Some(WatchedSession {
            tabs: self.tabs.subscribe(),
            sources: vec![Box::new(Source {
                name: "s",
                log: Arc::new(Mutex::new(Log::default())),
                start: Start::Answers,
                frames: rx,
            })],
            pause: self.pause.subscribe(),
            pause_responder: Some(Arc::clone(&self.responder)),
            input_dispatcher: None,
            control_timings: None,
            run_id: None,
            charging: None,
        })
    }

    fn control_observer(&self, id: &SessionId) -> Option<Arc<dyn super::LiveViewControlObserver>> {
        (*id == session()).then(|| Arc::clone(&self.observer))
    }
}

/// Hand back on a paused Session runs the pause responder's `hand_back` check
/// (returning control to `waiting` when unmet and resuming automation once it
/// passes), while resolving the pause externally releases the lock with
/// `pause_resolved` and notifies the control observer at every ownership change
/// (ADRs 0031, 0048, 0092).
///
/// Covers: story:12-51
#[test]
fn hand_back_and_pause_resolution_drive_control_observer_and_resume() {
    goodfetch_test_support::runtime().block_on(async {
        let (tabs, _) = watch::channel(vec![page("p1")]);
        let initial_pause = super::WatchedPause {
            id: "pause-1".to_owned(),
            page: page("p1"),
            reason: Some("Log in".to_owned()),
            until: Some("url: **/dashboard".to_owned()),
            raised_by: goodfetch_protocol::run::PauseOrigin::Program,
            since: SystemTime::UNIX_EPOCH,
            deadline: None,
        };
        let (pause_tx, _) = watch::channel(Some(initial_pause.clone()));
        let allow_resume = Arc::new(Mutex::new(false));
        let hand_back_calls = Arc::new(Mutex::new(Vec::new()));
        let observer_log = Arc::new(Mutex::new(Vec::new()));

        let responder: Arc<dyn super::LiveViewPauseResponder> = Arc::new(HandBackResponder {
            allow_resume: Arc::clone(&allow_resume),
            pause: pause_tx.clone(),
            calls: Arc::clone(&hand_back_calls),
        });
        let observer: Arc<dyn super::LiveViewControlObserver> =
            Arc::new(RecordingObserver(Arc::clone(&observer_log)));
        let sessions: Arc<dyn WatchedSessions> = Arc::new(ObservedSessions {
            tabs,
            pause: pause_tx.clone(),
            responder,
            observer,
            frame_senders: Mutex::new(Vec::new()),
        });
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let live_view = LiveView::with_settings(Arc::from([sessions]), &owner, clock, None);

        let (socket, mut viewer) = socket();
        let serve = super::serve(
            viewer_channel(&live_view, clock, "alice", ViewerRole::Operator),
            socket,
            std::future::pending(),
        );

        let drive = async {
            viewer.say(&open(TOKEN));
            assert_eq!(hear_kind(&mut viewer, "opened").await["kind"], "opened");
            assert_eq!(hear_kind(&mut viewer, "pause").await["pause"], "pause-1");

            // Take control -> observer sees taken:alice.
            viewer.say(&json!({"kind": "control", "act": "take"}));
            assert_eq!(
                hear_kind(&mut viewer, "control_result").await["outcome"]["status"],
                "granted"
            );
            assert_eq!(hear_kind(&mut viewer, "control").await["holder"], "you");

            // Hand back while until/Page check fails -> control returns to waiting, observer sees released.
            viewer.say(&json!({"kind": "control", "act": "hand_back"}));
            assert_eq!(hear_kind(&mut viewer, "control").await["holder"], "waiting");

            // Take control again, allow resume, hand back -> control returns to automation.
            viewer.say(&json!({"kind": "control", "act": "take"}));
            assert_eq!(
                hear_kind(&mut viewer, "control_result").await["outcome"]["status"],
                "granted"
            );
            assert_eq!(hear_kind(&mut viewer, "control").await["holder"], "you");
            *allow_resume.lock().unwrap() = true;
            viewer.say(&json!({"kind": "control", "act": "hand_back"}));
            assert_eq!(
                hear_kind(&mut viewer, "control").await["holder"],
                "automation"
            );

            // A second pause resolves via `until` while control is held -> released(pause_resolved) + observer released.
            pause_tx.send_replace(Some(initial_pause));
            assert_eq!(hear_kind(&mut viewer, "pause").await["pause"], "pause-1");
            viewer.say(&json!({"kind": "control", "act": "take"}));
            assert_eq!(
                hear_kind(&mut viewer, "control_result").await["outcome"]["status"],
                "granted"
            );
            assert_eq!(hear_kind(&mut viewer, "control").await["holder"], "you");
            pause_tx.send_replace(None);
            assert_eq!(
                hear_kind(&mut viewer, "released").await["reason"],
                "pause_resolved"
            );
            assert_eq!(
                hear_kind(&mut viewer, "control").await["holder"],
                "automation"
            );

            drop(viewer);
        };

        let (served, ()) = tokio::join!(serve, drive);
        assert_eq!(served, Ok(()));
        live_view.stop().await;

        assert_eq!(*hand_back_calls.lock().unwrap(), vec!["alice", "alice"]);
        assert_eq!(
            *observer_log.lock().unwrap(),
            vec![
                "taken:alice",
                "released",
                "taken:alice",
                "released",
                "taken:alice",
                "released",
            ]
        );
    });
}

/// Exercises grant issuance, Origin enforcement, single-use, view-only input
/// drop, control grant refusing "Done" and never resolving a pause on
/// hand-back, expiry bounding an open channel, revocation closing an open
/// channel, Session end revoking issued grants, and Audit log entries with
/// zero token leaks on a paused `Clock`.
///
/// Covers: story:12-59, story:12-61, story:12-62, story:12-63, story:12-64, error:live_view_grant_invalid
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "single paused-clock test covering grant lifecycle, origin, mode, expiry, revocation, and audit"
)]
fn live_view_grant_lifecycle_origin_modes_expiry_revocation_and_audit() {
    use goodfetch_protocol::audit::Actor;
    use goodfetch_protocol::live_view::{LiveViewGrantMode, LiveViewPauseAnswer};
    use goodfetch_protocol::run::PauseOrigin;

    use super::{HandBackOutcome, LiveViewInputDispatcher, LiveViewPauseResponder, WatchedPause};
    use crate::CallError;
    use crate::audit::{AuditLog, Origin};
    use crate::home::Home;

    struct NeverResolvedPause {
        answers: Arc<Mutex<Vec<String>>>,
        hand_backs: Arc<Mutex<Vec<(String, bool)>>>,
    }

    impl LiveViewPauseResponder for NeverResolvedPause {
        fn answer(
            &self,
            _answer: LiveViewPauseAnswer,
            person: String,
        ) -> Watching<'_, Result<(), CallError>> {
            self.answers.lock().unwrap().push(person);
            Box::pin(async { Ok(()) })
        }

        fn hand_back(
            &self,
            person: String,
            require_condition_or_page_check: bool,
        ) -> Watching<'_, HandBackOutcome> {
            self.hand_backs
                .lock()
                .unwrap()
                .push((person, require_condition_or_page_check));
            let outcome = if require_condition_or_page_check {
                HandBackOutcome::StillWaiting
            } else {
                HandBackOutcome::Resumed
            };
            Box::pin(async move { outcome })
        }
    }

    struct GrantSessionProvider {
        tabs: watch::Receiver<Vec<PageId>>,
        pause: watch::Receiver<Option<WatchedPause>>,
        responder: Arc<dyn LiveViewPauseResponder>,
        input_dispatcher: Arc<dyn LiveViewInputDispatcher>,
        frame_senders: Mutex<Vec<mpsc::UnboundedSender<Result<SourceFrame, WatchFailure>>>>,
    }

    impl WatchedSessions for GrantSessionProvider {
        fn watch(&self, s: &SessionId) -> Option<WatchedSession> {
            if *s != session() {
                return None;
            }
            let (tx, rx) = mpsc::unbounded_channel();
            self.frame_senders.lock().unwrap().push(tx);
            Some(WatchedSession {
                tabs: self.tabs.clone(),
                sources: vec![Box::new(Source {
                    name: "s",
                    log: Arc::new(Mutex::new(Log::default())),
                    start: Start::Answers,
                    frames: rx,
                })],
                pause: self.pause.clone(),
                pause_responder: Some(Arc::clone(&self.responder)),
                input_dispatcher: Some(Arc::clone(&self.input_dispatcher)),
                control_timings: None,
                run_id: None,
                charging: None,
            })
        }
    }

    goodfetch_test_support::runtime().block_on(async {
        let env = goodfetch_test_support::TestEnv::new();
        let clock = Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let home = Home::new(env.home().to_path_buf());
        let audit = AuditLog::of(&home, None, Arc::clone(&owner));

        let (tabs_tx, tabs_rx) = watch::channel(vec![page("p1")]);
        let (_pause_tx, pause_rx) = watch::channel(Some(WatchedPause {
            id: "pause-grant".to_owned(),
            page: page("p1"),
            reason: Some("finish login".to_owned()),
            until: Some("url:https://example.test/home".to_owned()),
            raised_by: PauseOrigin::Program,
            since: SystemTime::UNIX_EPOCH,
            deadline: None,
        }));
        let answers = Arc::new(Mutex::new(Vec::new()));
        let hand_backs = Arc::new(Mutex::new(Vec::new()));
        let dispatched = Arc::new(Mutex::new(Vec::new()));
        let responder: Arc<dyn LiveViewPauseResponder> = Arc::new(NeverResolvedPause {
            answers: Arc::clone(&answers),
            hand_backs: Arc::clone(&hand_backs),
        });
        let input_dispatcher: Arc<dyn LiveViewInputDispatcher> =
            Arc::new(RecordingDispatcher(Arc::clone(&dispatched)));

        let live_view = LiveView::with_settings(
            Arc::from([Arc::new(GrantSessionProvider {
                tabs: tabs_rx.clone(),
                pause: pause_rx,
                responder,
                input_dispatcher,
                frame_senders: Mutex::new(Vec::new()),
            }) as Arc<dyn WatchedSessions>]),
            &owner,
            clock,
            None,
        )
        .with_audit(audit.clone());

        let actor = Origin {
            actor: Actor::Person {
                name: "dev".to_owned(),
            },
            surface: None,
            layer: None,
            run_id: None,
        };

        // 1. View-only grant tied to one origin: wrong origin gets
        //    `live_view_grant_invalid(origin)`, right origin opens, input is
        //    dropped and control refused, second open gets `used`, expiry
        //    closes the open channel with `grant_expired`.
        let view_grant = live_view
            .grants()
            .issue(
                session(),
                None,
                tabs_rx.clone(),
                LiveViewGrantMode::View,
                Duration::from_secs(10),
                vec!["http://app.test:4321".to_owned()],
                "ws://127.0.0.1:7878/live-view".to_owned(),
                actor.clone(),
            )
            .await
            .unwrap();

        let make_grant_channel = |origin: Option<&str>| Channel {
            live_view: live_view.clone(),
            token: Arc::from(TOKEN),
            person: Arc::from("os-user"),
            role: ViewerRole::Operator,
            masks: Masks::new(),
            clock,
            linger: crate::waits::Waits::catalog_defaults().connection_linger,
            admission: Admission::of(None),
            deadline: Some(clock.now() + Duration::from_secs(5)),
            max_open_size: 4096,
            group_router: None,
            origin: origin.map(ToOwned::to_owned),
            origin_matches_daemon: false,
        };

        // Wrong origin -> live_view_grant_invalid(origin), grant stays Issued.
        let (bad_sock, mut bad_viewer) = socket();
        let bad_serve = super::serve(
            make_grant_channel(Some("http://evil.test:9999")),
            bad_sock,
            std::future::pending(),
        );
        let bad_drive = async {
            bad_viewer.say(&open(view_grant.token.expose()));
            let err = bad_viewer.hear().await;
            assert_eq!(err["kind"], "error");
            assert_eq!(err["error"]["data"]["code"], "live_view_grant_invalid");
            assert_eq!(err["error"]["data"]["reason"], "origin");
            assert_eq!(bad_viewer.receives.recv().await, None);
        };
        let (bad_res, ()) = tokio::join!(bad_serve, bad_drive);
        assert_eq!(bad_res, Ok(()));

        // Listed origin -> opens; second open -> `used`; input dropped; expiry closes.
        let (v_sock, mut v_viewer) = socket();
        let v_serve = super::serve(
            make_grant_channel(Some("http://app.test:4321")),
            v_sock,
            std::future::pending(),
        );
        let v_drive = async {
            v_viewer.say(&open(view_grant.token.expose()));
            assert_eq!(hear_kind(&mut v_viewer, "opened").await["kind"], "opened");

            // Second open while active -> refused with `used`.
            let (dup_sock, mut dup_viewer) = socket();
            let dup_serve = super::serve(
                make_grant_channel(Some("http://app.test:4321")),
                dup_sock,
                std::future::pending(),
            );
            let dup_drive = async {
                dup_viewer.say(&open(view_grant.token.expose()));
                let err = dup_viewer.hear().await;
                assert_eq!(err["error"]["data"]["code"], "live_view_grant_invalid");
                assert_eq!(err["error"]["data"]["reason"], "used");
            };
            let (dup_res, ()) = tokio::join!(dup_serve, dup_drive);
            assert_eq!(dup_res, Ok(()));

            // View-only control refused and input dropped.
            v_viewer.say(&json!({ "kind": "control", "act": "take" }));
            let denied = hear_kind(&mut v_viewer, "error").await;
            assert_eq!(denied["error"]["data"]["code"], "permission_denied");
            v_viewer.say(&json!({
                "kind": "input",
                "input": { "device": "composition", "text": "ignored", "ended": true }
            }));

            // Advance past TTL -> open channel closes with `grant_expired`.
            tokio::time::advance(Duration::from_secs(11)).await;
            let ended = hear_kind(&mut v_viewer, "ended").await;
            assert_eq!(ended["reason"], "grant_expired");
        };
        let (v_res, ()) = tokio::join!(v_serve, v_drive);
        assert_eq!(v_res, Ok(()));
        assert!(dispatched.lock().unwrap().is_empty());

        // 2. Control grant with empty origins (admits no Origin): can take
        //    control and send input, cannot send Pause "done", hand_back does
        //    not call pause_responder.hand_back, revocation closes channel.
        let ctrl_grant = live_view
            .grants()
            .issue(
                session(),
                None,
                tabs_rx.clone(),
                LiveViewGrantMode::Control,
                Duration::from_secs(60),
                vec![],
                "ws://127.0.0.1:7878/live-view".to_owned(),
                actor.clone(),
            )
            .await
            .unwrap();

        let (c_sock, mut c_viewer) = socket();
        let c_serve = super::serve(make_grant_channel(None), c_sock, std::future::pending());
        let c_drive = async {
            c_viewer.say(&open(ctrl_grant.token.expose()));
            assert_eq!(hear_kind(&mut c_viewer, "opened").await["kind"], "opened");

            c_viewer.say(&json!({ "kind": "control", "act": "take" }));
            assert_eq!(
                hear_kind(&mut c_viewer, "control_result").await["outcome"]["status"],
                "granted"
            );

            // Pause "done" refused with permission_denied.
            c_viewer.say(&json!({ "kind": "pause", "answer": { "answer": "done" } }));
            let denied = hear_kind(&mut c_viewer, "error").await;
            assert_eq!(denied["error"]["data"]["code"], "permission_denied");

            // Input dispatched when holding control.
            c_viewer.say(&json!({
                "kind": "input",
                "input": { "device": "composition", "text": "ok", "ended": true }
            }));
            // Hand back does NOT end pause (stays `waiting`).
            c_viewer.say(&json!({ "kind": "control", "act": "hand_back" }));
            let ctrl = hear_kind(&mut c_viewer, "control").await;
            assert_eq!(ctrl["holder"], "waiting");

            // Revocation closes the open channel with `grant_revoked`.
            let revoked = live_view
                .grants()
                .revoke(&session(), &ctrl_grant.id, actor.clone())
                .await;
            assert!(revoked);
            let ended = hear_kind(&mut c_viewer, "ended").await;
            assert_eq!(ended["reason"], "grant_revoked");
        };
        let (c_res, ()) = tokio::join!(c_serve, c_drive);
        assert_eq!(c_res, Ok(()));
        assert!(answers.lock().unwrap().is_empty());
        assert_eq!(
            *hand_backs.lock().unwrap(),
            vec![(format!("grant:{}", ctrl_grant.id.0), true)]
        );
        assert_eq!(dispatched.lock().unwrap().len(), 1);

        // 3. Session end revokes an issued grant.
        let end_grant = live_view
            .grants()
            .issue(
                session(),
                None,
                tabs_rx,
                LiveViewGrantMode::View,
                Duration::from_secs(60),
                vec![],
                "ws://127.0.0.1:7878/live-view".to_owned(),
                actor,
            )
            .await
            .unwrap();
        drop(tabs_tx);
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        let (e_sock, mut e_viewer) = socket();
        let e_serve = super::serve(make_grant_channel(None), e_sock, std::future::pending());
        let e_drive = async {
            e_viewer.say(&open(end_grant.token.expose()));
            let err = e_viewer.hear().await;
            assert_eq!(err["error"]["data"]["code"], "live_view_grant_invalid");
            assert_eq!(err["error"]["data"]["reason"], "revoked");
        };
        let (e_res, ()) = tokio::join!(e_serve, e_drive);
        assert_eq!(e_res, Ok(()));

        // Audit log recorded issued/opened/revoked and contains zero grant tokens.
        let exported = audit.export().unwrap();
        let serialized = serde_json::to_string(&exported).unwrap();
        assert!(!serialized.contains(view_grant.token.expose()));
        assert!(!serialized.contains(ctrl_grant.token.expose()));
        assert!(!serialized.contains(end_grant.token.expose()));
        assert!(
            exported
                .iter()
                .any(|e| e.entry.kind == "live_view_grant_issued")
        );
        assert!(
            exported
                .iter()
                .any(|e| e.entry.kind == "live_view_grant_opened")
        );
        assert!(
            exported
                .iter()
                .any(|e| e.entry.kind == "live_view_grant_revoked")
        );

        live_view.stop().await;
    });
}

#[test]
fn malformed_open_does_not_burn_grant() {
    use goodfetch_protocol::audit::Actor;
    use goodfetch_protocol::live_view::LiveViewGrantMode;

    goodfetch_test_support::runtime().block_on(async {
        let (_tabs_tx, tabs_rx) = watch::channel(vec![page("p1")]);
        let (_pause_tx, pause_rx) = watch::channel(None);
        let provider: Arc<dyn WatchedSessions> = Arc::new(SingleSessionProvider {
            tabs: tabs_rx.clone(),
            pause: pause_rx,
        });
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let live_view = LiveView::with_settings(Arc::from([provider]), &owner, clock, None);
        let actor = crate::audit::Origin {
            actor: Actor::Engine,
            surface: None,
            layer: None,
            run_id: None,
        };

        let grant = live_view
            .grants()
            .issue(
                session(),
                None,
                tabs_rx,
                LiveViewGrantMode::View,
                Duration::from_secs(60),
                vec!["https://app.example".to_owned()],
                "ws://127.0.0.1:7878/live-view".to_owned(),
                actor,
            )
            .await
            .unwrap();
        assert_eq!(grant.session_id, session());

        let make_channel = || Channel {
            origin: Some("https://app.example".to_owned()),
            origin_matches_daemon: false,
            ..viewer_channel(&live_view, clock, "viewer", ViewerRole::Operator)
        };

        let (bad_sock, mut bad_viewer) = socket();
        let bad_serve = super::serve(make_channel(), bad_sock, std::future::pending());
        let bad_drive = async {
            bad_viewer.say(&json!({
                "kind": "open",
                "token": grant.token.expose(),
                "session": session().0,
                "screen": "not-an-object"
            }));
            let err = bad_viewer.hear().await;
            assert!(err.get("error").is_some(), "expected error frame: {err}");
        };
        let (bad_res, ()) = tokio::join!(bad_serve, bad_drive);
        assert_eq!(bad_res, Ok(()));

        // Subsequent valid open with the same grant token must still succeed.
        let (ok_sock, mut ok_viewer) = socket();
        let ok_serve = super::serve(make_channel(), ok_sock, std::future::pending());
        let ok_drive = async {
            ok_viewer.say(&open(grant.token.expose()));
            let opened = hear_kind(&mut ok_viewer, "opened").await;
            assert_eq!(opened["session"], session().0);
            drop(ok_viewer);
        };
        let (ok_res, ()) = tokio::join!(ok_serve, ok_drive);
        assert_eq!(ok_res, Ok(()));

        live_view.stop().await;
    });
}

#[test]
fn active_grant_cap_refuses_excess_grants() {
    use super::grants::MAX_ACTIVE_GRANTS;
    use goodfetch_protocol::audit::Actor;
    use goodfetch_protocol::live_view::LiveViewGrantMode;

    goodfetch_test_support::runtime().block_on(async {
        let (_tabs_tx, tabs_rx) = watch::channel(vec![page("p1")]);
        let (_pause_tx, pause_rx) = watch::channel(None);
        let provider: Arc<dyn WatchedSessions> = Arc::new(SingleSessionProvider {
            tabs: tabs_rx.clone(),
            pause: pause_rx,
        });
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let live_view = LiveView::with_settings(Arc::from([provider]), &owner, clock, None);
        let actor = crate::audit::Origin {
            actor: Actor::Engine,
            surface: None,
            layer: None,
            run_id: None,
        };

        let mut issued_ids = Vec::with_capacity(MAX_ACTIVE_GRANTS);
        for _ in 0..MAX_ACTIVE_GRANTS {
            let g = live_view
                .grants()
                .issue(
                    session(),
                    None,
                    tabs_rx.clone(),
                    LiveViewGrantMode::View,
                    Duration::from_secs(60),
                    vec![],
                    "ws://127.0.0.1:7878/live-view".to_owned(),
                    actor.clone(),
                )
                .await
                .unwrap();
            issued_ids.push(g.id);
        }
        let overflow = live_view
            .grants()
            .issue(
                session(),
                None,
                tabs_rx.clone(),
                LiveViewGrantMode::View,
                Duration::from_secs(60),
                vec![],
                "ws://127.0.0.1:7878/live-view".to_owned(),
                actor.clone(),
            )
            .await;
        assert!(overflow.is_err(), "expected active grant cap refusal");

        assert!(
            live_view
                .grants()
                .revoke(&session(), &issued_ids[0], actor.clone())
                .await
        );
        let after_revoke = live_view
            .grants()
            .issue(
                session(),
                None,
                tabs_rx,
                LiveViewGrantMode::View,
                Duration::from_secs(60),
                vec![],
                "ws://127.0.0.1:7878/live-view".to_owned(),
                actor,
            )
            .await;
        assert!(after_revoke.is_ok(), "{after_revoke:?}");

        live_view.stop().await;
    });
}

struct SingleSessionProvider {
    tabs: watch::Receiver<Vec<PageId>>,
    pause: watch::Receiver<Option<super::WatchedPause>>,
}

impl WatchedSessions for SingleSessionProvider {
    fn watch(&self, s: &SessionId) -> Option<WatchedSession> {
        if *s != session() {
            return None;
        }
        let (_tx, rx) = mpsc::unbounded_channel();
        Some(WatchedSession {
            tabs: self.tabs.clone(),
            sources: vec![Box::new(Source {
                name: "s",
                log: Arc::new(Mutex::new(Log::default())),
                start: Start::Answers,
                frames: rx,
            })],
            pause: self.pause.clone(),
            pause_responder: None,
            input_dispatcher: None,
            control_timings: None,
            run_id: None,
            charging: None,
        })
    }
}

#[test]
fn observer_records_control_taken_on_both_take_and_force() {
    goodfetch_test_support::runtime().block_on(async {
        let (tabs_tx, _tabs_rx) = watch::channel(vec![page("p1")]);
        let (pause_tx, _pause_rx) = watch::channel(None);
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let provider: Arc<dyn WatchedSessions> = Arc::new(ObservedSessions {
            tabs: tabs_tx,
            pause: pause_tx.clone(),
            responder: Arc::new(HandBackResponder {
                allow_resume: Arc::new(Mutex::new(true)),
                pause: pause_tx,
                calls: Arc::new(Mutex::new(Vec::new())),
            }),
            observer: Arc::new(RecordingObserver(Arc::clone(&events))),
            frame_senders: Mutex::new(Vec::new()),
        });
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let live_view = LiveView::with_settings(Arc::from([provider]), &owner, clock, None);

        let (s1, mut v1) = socket();
        let (s2, mut v2) = socket();
        let serve1 = super::serve(
            viewer_channel(&live_view, clock, "alice", ViewerRole::Member),
            s1,
            std::future::pending(),
        );
        let serve2 = super::serve(
            viewer_channel(&live_view, clock, "operator", ViewerRole::Operator),
            s2,
            std::future::pending(),
        );
        let drive = async {
            v1.say(&open(TOKEN));
            let _ = hear_kind(&mut v1, "opened").await;
            v2.say(&open(TOKEN));
            let _ = hear_kind(&mut v2, "opened").await;

            // 1. Force from Free triggers observer.control_taken("operator").
            v2.say(&json!({ "kind": "control", "act": "force" }));
            let ctrl = hear_kind(&mut v2, "control").await;
            assert_eq!(ctrl["holder"], "you");
            v2.say(&json!({ "kind": "control", "act": "hand_back" }));
            let _ = hear_kind(&mut v2, "control").await;

            // 2. Take from Free triggers observer.control_taken("alice").
            v1.say(&json!({ "kind": "control", "act": "take" }));
            let _ = hear_kind(&mut v1, "control_result").await;
            let _ = hear_kind(&mut v1, "control").await;

            // 3. Force from Held triggers observer.control_taken("operator").
            v2.say(&json!({ "kind": "control", "act": "force" }));
            let _ = hear_kind(&mut v2, "control").await;
            drop(v1);
            drop(v2);
        };
        let (r1, r2, ()) = tokio::join!(serve1, serve2, drive);
        assert_eq!(r1, Ok(()));
        assert_eq!(r2, Ok(()));
        live_view.stop().await;
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "taken:operator",
                "released",
                "taken:alice",
                "taken:operator",
                "released",
            ]
        );
    });
}

#[test]
fn live_view_stop_cancels_active_grant_watchers_without_advancing_clock() {
    use goodfetch_protocol::audit::Actor;
    use goodfetch_protocol::live_view::LiveViewGrantMode;

    goodfetch_test_support::runtime().block_on(async {
        let (_tabs_tx, tabs_rx) = watch::channel(vec![page("p1")]);
        let (_pause_tx, pause_rx) = watch::channel(None);
        let provider: Arc<dyn WatchedSessions> = Arc::new(SingleSessionProvider {
            tabs: tabs_rx.clone(),
            pause: pause_rx,
        });
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let live_view = LiveView::with_settings(Arc::from([provider]), &owner, clock, None);
        let actor = crate::audit::Origin {
            actor: Actor::Engine,
            surface: None,
            layer: None,
            run_id: None,
        };

        let _grant = live_view
            .grants()
            .issue(
                session(),
                None,
                tabs_rx,
                LiveViewGrantMode::View,
                Duration::from_secs(3600),
                vec![],
                "ws://127.0.0.1:7878/live-view".to_owned(),
                actor,
            )
            .await
            .unwrap();

        let before = clock.now();
        live_view.stop().await;
        assert_eq!(
            clock.now(),
            before,
            "live_view.stop() must cancel active grant watchers without waiting for grant TTL"
        );
    });
}

#[test]
fn live_view_extreme_durations_do_not_panic_on_feed_or_grants() {
    use goodfetch_protocol::audit::Actor;
    use goodfetch_protocol::live_view::LiveViewGrantMode;

    goodfetch_test_support::runtime().block_on(async {
        let dispatched = Arc::new(Mutex::new(Vec::new()));
        let (tabs_tx, tabs_rx) = watch::channel(vec![page("p1")]);
        let huge = Duration::from_millis(u64::MAX);
        let timings = ControlTimings {
            idle_warning: huge,
            idle_release: huge,
            request_timeout: huge,
        };
        let sessions: Arc<dyn WatchedSessions> = Arc::new(ControlSessions {
            tabs: tabs_tx,
            dispatcher: Arc::new(RecordingDispatcher(Arc::clone(&dispatched))),
            timings,
            frame_senders: Mutex::new(Vec::new()),
        });
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let clock = Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        let live_view = LiveView::with_settings(Arc::from([sessions]), &owner, clock, None);

        // Overflowing grant TTL returns a typed `setting_invalid` error instead of panicking.
        let actor = crate::audit::Origin {
            actor: Actor::Engine,
            surface: None,
            layer: None,
            run_id: None,
        };
        let err = live_view
            .grants()
            .issue(
                session(),
                None,
                tabs_rx,
                LiveViewGrantMode::View,
                huge,
                vec![],
                "ws://127.0.0.1:7878/live-view".to_owned(),
                actor,
            )
            .await
            .expect_err("overflowing grant TTL must return a typed error");
        assert_eq!(err.code(), "setting_invalid");

        // Feed control lock survives u64::MAX ms idle/request timings on take, input, and contest.
        let (s1, mut v1) = socket();
        let (s2, mut v2) = socket();
        let serve1 = super::serve(
            viewer_channel(&live_view, clock, "alice", ViewerRole::Member),
            s1,
            std::future::pending(),
        );
        let serve2 = super::serve(
            viewer_channel(&live_view, clock, "bob", ViewerRole::Member),
            s2,
            std::future::pending(),
        );
        let drive = async {
            v1.say(&open(TOKEN));
            assert_eq!(hear_kind(&mut v1, "opened").await["kind"], "opened");
            v2.say(&open(TOKEN));
            assert_eq!(hear_kind(&mut v2, "opened").await["kind"], "opened");

            v1.say(&json!({"kind": "control", "act": "take"}));
            assert_eq!(hear_kind(&mut v1, "control").await["holder"], "you");
            v1.say(&json!({
                "kind": "input",
                "input": { "device": "key", "press": "down", "code": "KeyA", "key": "a" }
            }));
            v2.say(&json!({"kind": "control", "act": "take"}));
            let queued = hear_kind(&mut v2, "control_result").await;
            assert_eq!(queued["outcome"]["status"], "queued");

            drop(v1);
            drop(v2);
        };
        let (r1, r2, ()) = tokio::join!(serve1, serve2, drive);
        assert_eq!((r1, r2), (Ok(()), Ok(())));
        assert_eq!(dispatched.lock().unwrap().len(), 1);
        live_view.stop().await;
    });
}

#[test]
fn operator_self_force_is_clean_noop_without_lockout_or_spurious_audit() {
    use crate::audit::AuditLog;
    use crate::home::Home;

    goodfetch_test_support::runtime().block_on(async {
        let env = goodfetch_test_support::TestEnv::new();
        let clock = Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let home = Home::new(env.home().to_path_buf());
        let audit = AuditLog::of(&home, None, Arc::clone(&owner));

        let dispatched = Arc::new(Mutex::new(Vec::new()));
        let (tabs_tx, _) = watch::channel(vec![page("p1")]);
        let timings = ControlTimings {
            idle_warning: Duration::from_secs(20),
            idle_release: Duration::from_secs(30),
            request_timeout: Duration::from_secs(5),
        };
        let sessions: Arc<dyn WatchedSessions> = Arc::new(ControlSessions {
            tabs: tabs_tx,
            dispatcher: Arc::new(RecordingDispatcher(Arc::clone(&dispatched))),
            timings,
            frame_senders: Mutex::new(Vec::new()),
        });
        let live_view = LiveView::with_settings(Arc::from([sessions]), &owner, clock, None)
            .with_audit(audit.clone());

        let (s_op, mut v_op) = socket();
        let (s_bob, mut v_bob) = socket();
        let serve_op = super::serve(
            viewer_channel(&live_view, clock, "operator", ViewerRole::Operator),
            s_op,
            std::future::pending(),
        );
        let serve_bob = super::serve(
            viewer_channel(&live_view, clock, "bob", ViewerRole::Member),
            s_bob,
            std::future::pending(),
        );

        let drive = async {
            v_op.say(&open(TOKEN));
            assert_eq!(hear_kind(&mut v_op, "opened").await["kind"], "opened");
            assert_eq!(hear_kind(&mut v_op, "tabs").await["kind"], "tabs");
            v_bob.say(&open(TOKEN));
            assert_eq!(hear_kind(&mut v_bob, "opened").await["kind"], "opened");
            assert_eq!(hear_kind(&mut v_bob, "tabs").await["kind"], "tabs");

            // Operator takes control and sends an input event.
            v_op.say(&json!({"kind": "control", "act": "take"}));
            assert_eq!(hear_kind(&mut v_op, "control").await["holder"], "you");
            assert_eq!(hear_kind(&mut v_bob, "control").await["holder"], "another");
            v_op.say(&json!({
                "kind": "input",
                "input": { "device": "key", "press": "down", "code": "KeyA", "key": "a" }
            }));

            // Self-force while Held: must NOT send `released` or disturb control.
            v_op.say(&json!({"kind": "control", "act": "force"}));

            // Bob requests control -> Contested { holder: op, requester: bob }.
            v_bob.say(&json!({"kind": "control", "act": "take"}));
            assert_eq!(
                hear_kind(&mut v_bob, "control_result").await["outcome"]["status"],
                "queued"
            );
            let req = hear_kind(&mut v_op, "control_request").await;
            assert_eq!(req["requester"], "bob");

            // Self-force while Contested: drops Bob's request cleanly without releasing operator.
            v_op.say(&json!({"kind": "control", "act": "force"}));
            let dropped = hear_kind(&mut v_bob, "control_request_ended").await;
            assert_eq!(dropped["reason"], "dropped");

            // Operator still holds control and can send input without lockout.
            v_op.say(&json!({
                "kind": "input",
                "input": { "device": "key", "press": "up", "code": "KeyA", "key": "a" }
            }));
            // Hand back so we can drain operator's incoming messages and prove no `released` arrived.
            v_op.say(&json!({"kind": "control", "act": "hand_back"}));
            let next = v_op.hear().await;
            assert_eq!(
                next["kind"], "control",
                "expected control message on hand_back, not spurious released: {next}"
            );
            assert_eq!(next["holder"], "automation");

            drop(v_op);
            drop(v_bob);
        };
        let (r_op, r_bob, ()) = tokio::join!(serve_op, serve_bob, drive);
        assert_eq!((r_op, r_bob), (Ok(()), Ok(())));
        live_view.stop().await;

        assert_eq!(dispatched.lock().unwrap().len(), 2);
        let entries = audit.export().unwrap();
        let kinds: Vec<&str> = entries.iter().map(|e| e.entry.kind.as_str()).collect();
        assert_eq!(
            kinds,
            vec![
                "live_view_control_taken",
                "live_view_input_started",
                "live_view_input_ended",
                "live_view_control_handed_back",
            ],
            "self-force must not emit spurious release/take audit entries: {kinds:?}"
        );
    });
}

#[test]
fn fuzz_viewer_message_exercises_production_open_and_grant_paths() {
    let valid_daemon = serde_json::to_vec(&json!({
        "kind": "open",
        "token": "fuzz-token",
        "session": "s1",
        "screen": { "width": 800, "height": 600, "device_pixel_ratio": 1.0 }
    }))
    .unwrap();
    let valid_grant = serde_json::to_vec(&json!({
        "kind": "open",
        "token": "fuzz-grant-token",
        "session": "s1",
        "screen": { "width": 800, "height": 600, "device_pixel_ratio": 1.0 }
    }))
    .unwrap();
    let malformed_grant = serde_json::to_vec(&json!({
        "kind": "open",
        "token": "fuzz-grant-token",
        "session": "s1",
        "screen": "bad"
    }))
    .unwrap();
    super::fuzz_viewer_message(&valid_daemon);
    super::fuzz_viewer_message(&valid_grant);
    super::fuzz_viewer_message(&malformed_grant);
    super::fuzz_viewer_message(b"not json at all");
}

mod live_view_viewer_message {
    goodfetch_test_support::fuzz_replay!(
        super::super::fuzz_viewer_message,
        "fuzz/live_view_viewer_message"
    );
}

mod live_view_usage_tests {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, SystemTime};

    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::live_view::{LiveViewEnd, LiveViewEngineMessage};
    use goodfetch_protocol::run::{LimitScope, LimitSetter, RunId, StopReason};
    use goodfetch_protocol::usage::{INSTALL, LIVE_VIEW, Limit, PERSON, RUN};
    use goodfetch_test_support::TestEnv;
    use tokio::sync::{mpsc, watch};

    use super::{
        ControlTimings, LiveView, Log, Source, Start, Tiers, WatchedSession, WatchedSessions, page,
        screen, session,
    };
    use crate::clock::Clock;
    use crate::ledger::{
        Charged, Charging, ChargingParts, Holder, Ledger, Placement, RunCharging, SliceSizing,
    };
    use crate::metrics::Metrics;
    use crate::run_identity::{Parts as IdentityParts, RunIdentity};
    use crate::run_state::{RunState, RunStateOptions, RunStateTables};
    use crate::tasks::{BlockingPolicy, TaskOwner};

    const USAGE_TABLES: &[&str] = &[
        "CREATE TABLE IF NOT EXISTS run (uncapped INTEGER NOT NULL) STRICT",
        "INSERT OR IGNORE INTO run (rowid, uncapped) VALUES (1, 0)",
        "CREATE TABLE IF NOT EXISTS usage_slices (
            run_epoch INTEGER NOT NULL,
            slice_id INTEGER NOT NULL,
            used INTEGER NOT NULL,
            PRIMARY KEY (run_epoch, slice_id)
        ) STRICT",
        "CREATE TABLE IF NOT EXISTS usage_totals (
            usage_kind TEXT NOT NULL,
            currency TEXT NOT NULL,
            amount INTEGER NOT NULL,
            PRIMARY KEY (usage_kind, currency)
        ) STRICT",
    ];

    fn test_journal(
        connection: &rusqlite::Connection,
        epoch: u64,
        journaled: &Charged,
        _uncapped: bool,
    ) -> rusqlite::Result<()> {
        for &(slice_id, used) in &journaled.used {
            connection
                .prepare_cached(
                    "INSERT INTO usage_slices (run_epoch, slice_id, used) VALUES (?1, ?2, ?3)
                     ON CONFLICT (run_epoch, slice_id) DO UPDATE SET used = excluded.used",
                )?
                .execute((
                    i64::try_from(epoch).unwrap_or(0),
                    slice_id,
                    i64::try_from(used).unwrap_or(0),
                ))?;
        }
        for counted in &journaled.counted {
            let currency = counted.currency.as_deref().unwrap_or("");
            connection
                .prepare_cached(
                    "INSERT INTO usage_totals (usage_kind, currency, amount) VALUES (?1, ?2, ?3)
                     ON CONFLICT (usage_kind, currency) DO UPDATE SET amount = amount + excluded.amount",
                )?
                .execute((&counted.usage_kind, currency, counted.delta))?;
        }
        Ok(())
    }

    struct ChargedSessions {
        tabs: watch::Sender<Vec<goodfetch_protocol::page::PageId>>,
        pause: watch::Sender<Option<super::super::WatchedPause>>,
        charging: RunCharging,
        run_id: RunId,
        start: Start,
        frame_senders:
            Mutex<Vec<mpsc::UnboundedSender<Result<super::SourceFrame, super::WatchFailure>>>>,
    }

    impl WatchedSessions for ChargedSessions {
        fn watch(&self, id: &goodfetch_protocol::page::SessionId) -> Option<WatchedSession> {
            if *id != session() {
                return None;
            }
            let (tx, rx) = mpsc::unbounded_channel();
            self.frame_senders.lock().unwrap().push(tx);
            Some(WatchedSession {
                tabs: self.tabs.subscribe(),
                sources: vec![Box::new(Source {
                    name: "s",
                    log: Arc::new(Mutex::new(Log::default())),
                    start: self.start.clone(),
                    frames: rx,
                })],
                pause: self.pause.subscribe(),
                pause_responder: None,
                input_dispatcher: None,
                control_timings: None,
                run_id: Some(self.run_id.clone()),
                charging: Some(self.charging.clone()),
            })
        }
    }

    async fn make_run_charging(
        env: &TestEnv,
        run_id: &str,
        clock: Clock,
        owner: &Arc<TaskOwner>,
        limits: &[Limit],
    ) -> (
        Ledger,
        RunState,
        RunIdentity,
        RunCharging,
        TaskOwner,
        Arc<Mutex<Vec<crate::ledger::ThresholdCrossing>>>,
    ) {
        let recorded_crossings = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&recorded_crossings);
        let (ledger, state, identity, run_charging, writer) = make_run_charging_with_crossings(
            env,
            run_id,
            clock,
            owner,
            limits,
            Arc::new(move |crossed| {
                let sink = Arc::clone(&sink);
                Box::pin(async move {
                    sink.lock().unwrap().extend(crossed);
                })
            }),
        )
        .await;
        (
            ledger,
            state,
            identity,
            run_charging,
            writer,
            recorded_crossings,
        )
    }

    async fn make_run_charging_with_crossings(
        env: &TestEnv,
        run_id: &str,
        clock: Clock,
        owner: &Arc<TaskOwner>,
        limits: &[Limit],
        on_crossings: crate::ledger::CrossingsNotifier,
    ) -> (Ledger, RunState, RunIdentity, RunCharging, TaskOwner) {
        let ledger = Ledger::at(env.home().join("usage-ledger.sqlite"), None);
        let now = clock.timestamp();
        for lim in limits {
            ledger.add_limit(lim, now).unwrap();
        }
        let run_dir = env.home().join("runs").join(run_id);
        std::fs::create_dir_all(&run_dir).unwrap();
        let writer = owner.child();
        let state = RunState::open(
            run_dir.join("run.sqlite"),
            &RunStateOptions::default(),
            vec![RunStateTables {
                name: "live_view_usage_tests",
                statements: USAGE_TABLES,
            }],
            1,
            &writer,
        )
        .await
        .unwrap();
        let id = RunId::parse(run_id).unwrap();
        let (identity, stop) = RunIdentity::new(IdentityParts {
            id: id.clone(),
            folder: run_dir.clone(),
            clock,
            settings: None,
            recipe_run: false,
            recipe: None,
            strict_replay: false,
            metrics: Metrics::none(),
            span: tracing::info_span!("live_view_usage_test"),
            owner: Arc::clone(owner),
        });
        let scopes = vec![
            LimitScope {
                kind: INSTALL.to_owned(),
                id: String::new(),
            },
            LimitScope {
                kind: PERSON.to_owned(),
                id: "tester".to_owned(),
            },
            LimitScope {
                kind: RUN.to_owned(),
                id: run_id.to_owned(),
            },
        ];
        let mut charging = Charging::new(
            ledger.clone(),
            Holder {
                run_id: run_id.to_owned(),
                epoch: 1,
                folder: run_dir,
            },
            Placement {
                product: Product::Collie,
                scopes,
            },
            SliceSizing::default(),
        );
        charging.may_start(now).unwrap();
        let run_charging = RunCharging::new(ChargingParts {
            charging,
            identity: identity.clone(),
            state: state.clone(),
            stop,
            journal: test_journal,
            storage_failed: Box::new(|_| Box::pin(async {})),
            on_crossings,
        });
        (ledger, state, identity, run_charging, writer)
    }

    fn live_view_limit(scope_kind: &str, scope_id: &str, amount: u64) -> Limit {
        Limit {
            scope: LimitScope {
                kind: scope_kind.to_owned(),
                id: scope_id.to_owned(),
            },
            usage_kind: LIVE_VIEW.to_owned(),
            currency: None,
            period: None,
            amount,
            must_understand: true,
            set_by: LimitSetter::Person,
        }
    }

    async fn tick_seconds(clock: Clock, seconds: u64) {
        for _ in 0..seconds {
            clock.sleep(Duration::from_secs(1)).await;
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        }
    }

    /// Viewer seconds appear as `live_view` Usage under the run and every
    /// Limit scope over it, counted on `Clock::paused`, with zero charges once
    /// all viewers disconnect (ADRs 0031, 0041; issue #1009).
    ///
    /// Covers: `story:12-58`
    #[test]
    fn viewer_seconds_count_as_live_view_usage_under_run_and_scopes_on_paused_clock() {
        goodfetch_test_support::runtime().block_on(async {
            let env = TestEnv::new();
            let clock = Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
            let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let limits = [
                live_view_limit(INSTALL, "", 100),
                live_view_limit(PERSON, "tester", 50),
                live_view_limit(RUN, "lv-run", 30),
            ];
            let (ledger, state, _identity, run_charging, writer, _crossings) =
                make_run_charging(&env, "lv-run", clock, &owner, &limits).await;

            let (tabs_tx, _) = watch::channel(vec![page("p1")]);
            let (pause_tx, _) = watch::channel(None);
            let provider: Arc<dyn WatchedSessions> = Arc::new(ChargedSessions {
                tabs: tabs_tx,
                pause: pause_tx,
                charging: run_charging.clone(),
                run_id: RunId::parse("lv-run").unwrap(),
                start: Start::Answers,
                frame_senders: Mutex::new(Vec::new()),
            });
            let live_view = LiveView::with_settings(Arc::from([provider]), &owner, clock, None);

            // Viewer 1 watches for 2 seconds -> 2 viewer-seconds.
            let v1 = live_view
                .watch(
                    &session(),
                    screen(800, 600, 1.0),
                    10,
                    Tiers::Any,
                    "tester".to_owned(),
                    ControlTimings::default(),
                )
                .unwrap();
            tick_seconds(clock, 2).await;

            // Viewer 2 joins for 3 seconds alongside Viewer 1 -> +6 viewer-seconds (8 total).
            let v2 = live_view
                .watch(
                    &session(),
                    screen(800, 600, 1.0),
                    10,
                    Tiers::Any,
                    "other".to_owned(),
                    ControlTimings::default(),
                )
                .unwrap();
            tick_seconds(clock, 3).await;

            // Both viewers leave; 5 more seconds pass with zero viewers -> still 8.
            drop(v1);
            drop(v2);
            tick_seconds(clock, 5).await;

            live_view.stop().await;
            let applied = run_charging.give_back(&writer).await;
            let run_live_view: u64 = state
                .read(|conn| {
                    conn.prepare_cached(
                        "SELECT amount FROM usage_totals WHERE usage_kind = ?1 AND currency = ''",
                    )?
                    .query_row([LIVE_VIEW], |row| row.get::<_, i64>(0))
                    .map(|v| u64::try_from(v).unwrap_or(0))
                })
                .await
                .unwrap();
            let scoped = ledger.usage(Product::Collie, clock.timestamp()).unwrap();
            writer.stop().await;
            owner.stop().await;

            assert_eq!(run_live_view, 8);
            assert_eq!(applied.len(), 3);
            let by_scope: Vec<(&str, u64, u64, bool)> = scoped
                .iter()
                .map(|entry| {
                    (
                        entry.limit.scope.kind.as_str(),
                        entry.charged,
                        entry.left,
                        entry.limit.must_understand,
                    )
                })
                .collect();
            assert_eq!(
                by_scope,
                vec![
                    (INSTALL, 8, 92, true),
                    (PERSON, 8, 42, true),
                    (RUN, 8, 22, true),
                ]
            );
        });
    }

    /// Reaching a `live_view` Limit while a viewer watches stops the Run with
    /// `StopReason::Limit` naming `live_view` and ends the viewer's feed
    /// (ADRs 0031, 0041; issue #1009).
    ///
    /// Covers: `story:12-58`
    #[test]
    fn reaching_live_view_limit_stops_the_run_and_ends_the_feed() {
        goodfetch_test_support::runtime().block_on(async {
            let env = TestEnv::new();
            let clock = Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
            let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let limits = [live_view_limit(PERSON, "tester", 3)];
            let (_ledger, _state, identity, run_charging, writer, _crossings) =
                make_run_charging(&env, "lv-cap", clock, &owner, &limits).await;

            let (tabs_tx, _) = watch::channel(vec![page("p1")]);
            let (pause_tx, _) = watch::channel(None);
            let provider: Arc<dyn WatchedSessions> = Arc::new(ChargedSessions {
                tabs: tabs_tx,
                pause: pause_tx,
                charging: run_charging.clone(),
                run_id: RunId::parse("lv-cap").unwrap(),
                start: Start::Answers,
                frame_senders: Mutex::new(Vec::new()),
            });
            let live_view = LiveView::with_settings(Arc::from([provider]), &owner, clock, None);

            let mut viewer = live_view
                .watch(
                    &session(),
                    screen(800, 600, 1.0),
                    10,
                    Tiers::Any,
                    "tester".to_owned(),
                    ControlTimings::default(),
                )
                .unwrap();
            let _ = viewer.news();

            // 3 seconds fit within the Limit of 3.
            tick_seconds(clock, 3).await;
            assert_eq!(identity.stop_reason(), None);

            // The 4th second exceeds the Limit and stops the Run.
            tick_seconds(clock, 1).await;
            let stop = identity.stopping().await;
            let ended_news = viewer.news();

            drop(viewer);
            live_view.stop().await;
            let _ = run_charging.give_back(&writer).await;
            writer.stop().await;
            owner.stop().await;

            match stop {
                StopReason::Limit(reached) => {
                    assert_eq!(reached.scope.kind, PERSON);
                    assert_eq!(reached.usage_kind, LIVE_VIEW);
                }
                other => panic!("expected StopReason::Limit, got {other:?}"),
            }
            assert!(
                ended_news.iter().any(|msg| matches!(
                    msg,
                    LiveViewEngineMessage::Ended {
                        reason: LiveViewEnd::SessionClosed
                    }
                )),
                "expected SessionClosed end after live_view Limit reached: {ended_news:?}"
            );
        });
    }

    /// Two concurrent viewers exceeding a 1-second `live_view` Limit in one
    /// billing step still drain the remaining room to `left == 0`, record the
    /// 100 % `limit_needs_you` item and 100 % threshold crossing, and block
    /// new Runs from starting until a person raises the Limit (ADR 0041;
    /// issue #1009).
    ///
    /// Covers: `story:12-58`
    #[test]
    fn two_viewers_hitting_a_one_second_live_view_limit_drains_left_to_zero_records_needs_you_and_blocks_restart()
     {
        goodfetch_test_support::runtime().block_on(async {
            let env = TestEnv::new();
            let clock = Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
            let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let limits = [live_view_limit(PERSON, "tester", 1)];
            let (ledger, state, identity, run_charging, writer, crossings) =
                make_run_charging(&env, "lv-two", clock, &owner, &limits).await;

            let (tabs_tx, _) = watch::channel(vec![page("p1")]);
            let (pause_tx, _) = watch::channel(None);
            let provider: Arc<dyn WatchedSessions> = Arc::new(ChargedSessions {
                tabs: tabs_tx,
                pause: pause_tx,
                charging: run_charging.clone(),
                run_id: RunId::parse("lv-two").unwrap(),
                start: Start::Answers,
                frame_senders: Mutex::new(Vec::new()),
            });
            let live_view = LiveView::with_settings(Arc::from([provider]), &owner, clock, None);

            let mut v1 = live_view
                .watch(
                    &session(),
                    screen(800, 600, 1.0),
                    10,
                    Tiers::Any,
                    "tester".to_owned(),
                    ControlTimings::default(),
                )
                .unwrap();
            let mut v2 = live_view
                .watch(
                    &session(),
                    screen(800, 600, 1.0),
                    10,
                    Tiers::Any,
                    "other".to_owned(),
                    ControlTimings::default(),
                )
                .unwrap();
            let _ = v1.news();
            let _ = v2.news();

            // After 1 second, 2 viewer-seconds are due against a Limit of 1.
            tick_seconds(clock, 1).await;
            let stop = identity.stopping().await;
            let v1_news = v1.news();
            let v2_news = v2.news();

            drop(v1);
            drop(v2);
            live_view.stop().await;
            let _ = run_charging.give_back(&writer).await;

            let run_live_view: u64 = state
                .read(|conn| {
                    conn.prepare_cached(
                        "SELECT COALESCE(SUM(amount), 0) FROM usage_totals WHERE usage_kind = ?1 AND currency = ''",
                    )?
                    .query_row([LIVE_VIEW], |row| row.get::<_, i64>(0))
                    .map(|v| u64::try_from(v).unwrap_or(0))
                })
                .await
                .unwrap();
            let usage = ledger.usage(Product::Collie, clock.timestamp()).unwrap();
            let needs_you = ledger.needs_you_items(clock.timestamp()).unwrap();
            let saw_100 = crossings.lock().unwrap().iter().any(|c| c.threshold == 100);

            let mut run2 = Charging::new(
                ledger.clone(),
                Holder {
                    run_id: "lv-two-next".to_owned(),
                    epoch: 1,
                    folder: env.home().join("runs").join("lv-two-next"),
                },
                Placement {
                    product: Product::Collie,
                    scopes: vec![LimitScope {
                        kind: PERSON.to_owned(),
                        id: "tester".to_owned(),
                    }],
                },
                SliceSizing::default(),
            );
            let run2_start = run2.may_start(clock.timestamp());

            writer.stop().await;
            owner.stop().await;

            assert!(matches!(stop, StopReason::Limit(ref r) if r.usage_kind == LIVE_VIEW));
            assert!(
                v1_news.iter().any(|m| matches!(
                    m,
                    LiveViewEngineMessage::Ended {
                        reason: LiveViewEnd::SessionClosed
                    }
                )),
                "v1 should end: {v1_news:?}"
            );
            assert!(
                v2_news.iter().any(|m| matches!(
                    m,
                    LiveViewEngineMessage::Ended {
                        reason: LiveViewEnd::SessionClosed
                    }
                )),
                "v2 should end: {v2_news:?}"
            );
            assert_eq!(run_live_view, 1, "drained 1s must be journaled on Run");
            assert_eq!(usage.len(), 1);
            assert_eq!((usage[0].charged, usage[0].left), (1, 0));
            assert_eq!(needs_you.len(), 1, "100% limit_needs_you must be recorded");
            assert!(saw_100, "100% threshold crossing must fire");
            assert!(
                matches!(run2_start, Err(crate::ledger::Refusal::Reached(_))),
                "new Run must be refused until Limit is raised, got {run2_start:?}"
            );
        });
    }

    /// A viewer that disconnects before a slow `source.start()` completes is
    /// billed only for whole seconds between its join and leave instants,
    /// never for time after it left (ADRs 0031, 0041; issue #1009).
    ///
    /// Covers: `story:12-58`
    #[test]
    fn a_viewer_disconnecting_during_slow_source_start_is_billed_only_its_connected_whole_seconds()
    {
        for (run_name, stay_ms, expected_seconds) in
            [("lv-ghost-0", 200, 0), ("lv-ghost-2", 2_500, 2)]
        {
            goodfetch_test_support::runtime().block_on(async {
                let env = TestEnv::new();
                let clock =
                    Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
                let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
                let limits = [live_view_limit(PERSON, "tester", 100)];
                let (ledger, _state, _identity, run_charging, writer, _crossings) =
                    make_run_charging(&env, run_name, clock, &owner, &limits).await;

                let (tabs_tx, _) = watch::channel(vec![page("p1")]);
                let (pause_tx, _) = watch::channel(None);
                let provider: Arc<dyn WatchedSessions> = Arc::new(ChargedSessions {
                    tabs: tabs_tx,
                    pause: pause_tx,
                    charging: run_charging.clone(),
                    run_id: RunId::parse(run_name).unwrap(),
                    start: Start::Delayed(Duration::from_millis(3_500), clock),
                    frame_senders: Mutex::new(Vec::new()),
                });
                let live_view =
                    LiveView::with_settings(Arc::from([provider]), &owner, clock, None);

                let viewer = live_view
                    .watch(
                        &session(),
                        screen(800, 600, 1.0),
                        10,
                        Tiers::Any,
                        "tester".to_owned(),
                        ControlTimings::default(),
                    )
                    .unwrap();
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                clock.sleep(Duration::from_millis(stay_ms)).await;
                drop(viewer);
                // Let the slow 3.5s start finish and the feed retire.
                clock.sleep(Duration::from_secs(5)).await;
                for _ in 0..16 {
                    tokio::task::yield_now().await;
                }

                live_view.stop().await;
                let _ = run_charging.give_back(&writer).await;
                let usage = ledger.usage(Product::Collie, clock.timestamp()).unwrap();
                writer.stop().await;
                owner.stop().await;

                assert_eq!(
                    usage[0].charged, expected_seconds,
                    "run {run_name} connected {stay_ms}ms during 3.5s start should bill {expected_seconds}s"
                );
            });
        }
    }

    /// A non-Limit `ChargeError` (such as a stopped Run-state journal writer)
    /// ends the Live view feed fail-closed instead of streaming uncharged
    /// (ADRs 0031, 0041; issue #1009).
    ///
    /// Covers: `story:12-58`
    #[test]
    fn a_non_limit_live_view_charge_error_ends_the_feed_fail_closed() {
        goodfetch_test_support::runtime().block_on(async {
            let env = TestEnv::new();
            let clock = Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
            let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let limits = [live_view_limit(PERSON, "tester", 100)];
            let (_ledger, _state, _identity, run_charging, writer, _crossings) =
                make_run_charging(&env, "lv-fail-closed", clock, &owner, &limits).await;

            let (tabs_tx, _) = watch::channel(vec![page("p1")]);
            let (pause_tx, _) = watch::channel(None);
            let provider: Arc<dyn WatchedSessions> = Arc::new(ChargedSessions {
                tabs: tabs_tx,
                pause: pause_tx,
                charging: run_charging.clone(),
                run_id: RunId::parse("lv-fail-closed").unwrap(),
                start: Start::Answers,
                frame_senders: Mutex::new(Vec::new()),
            });
            let live_view = LiveView::with_settings(Arc::from([provider]), &owner, clock, None);

            let mut viewer = live_view
                .watch(
                    &session(),
                    screen(800, 600, 1.0),
                    10,
                    Tiers::Any,
                    "tester".to_owned(),
                    ControlTimings::default(),
                )
                .unwrap();
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            let _ = viewer.news();

            // Stop the Run state writer so the next charge fails with
            // `ChargeError::State(...)` (not a Limit refusal).
            writer.stop().await;

            tick_seconds(clock, 1).await;
            let ended_news = viewer.news();

            drop(viewer);
            live_view.stop().await;
            owner.stop().await;

            assert!(
                ended_news.iter().any(|msg| matches!(
                    msg,
                    LiveViewEngineMessage::Ended {
                        reason: LiveViewEnd::SessionClosed
                    }
                )),
                "feed must end fail-closed on non-Limit ChargeError: {ended_news:?}"
            );
        });
    }

    /// When a looser Limit is stored before a tighter Limit across multiple
    /// scopes, `RunCharging::charge_elapsed` drains the tightest Limit to
    /// `left == 0` and blames that tightest Limit in both the returned
    /// `Refusal::Reached` and `StopReason::Limit` — including when the tighter
    /// Limit was already at `left == 0` (ADR 0041; issue #1009).
    ///
    /// Covers: `story:12-58`
    #[test]
    fn multi_scope_charge_elapsed_blames_the_tightest_limit_with_zero_left() {
        for (run_name, install_cap, person_cap, pre_charge, charge_amount, expected_install_left) in [
            ("lv-multi-drain", 3_u64, 1_u64, 0_u64, 4_u64, 2_u64),
            ("lv-multi-zero", 2_u64, 1_u64, 1_u64, 3_u64, 1_u64),
        ] {
            goodfetch_test_support::runtime().block_on(async {
                let env = TestEnv::new();
                let clock =
                    Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
                let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
                // Looser INSTALL Limit is inserted BEFORE tighter PERSON Limit.
                let limits = [
                    live_view_limit(INSTALL, "", install_cap),
                    live_view_limit(PERSON, "tester", person_cap),
                ];
                let (ledger, _state, identity, run_charging, writer, _crossings) =
                    make_run_charging(&env, run_name, clock, &owner, &limits).await;

                if pre_charge > 0 {
                    run_charging
                        .charge_elapsed(LIVE_VIEW, pre_charge)
                        .await
                        .expect("pre-charge fits within tighter limit");
                }

                let err = run_charging
                    .charge_elapsed(LIVE_VIEW, charge_amount)
                    .await
                    .expect_err("charge exceeding limits must be refused");
                let stop = identity.stopping().await;
                let _ = run_charging.give_back(&writer).await;
                let usage = ledger.usage(Product::Collie, clock.timestamp()).unwrap();
                writer.stop().await;
                owner.stop().await;

                match err {
                    crate::ledger::ChargeError::Refused(crate::ledger::Refusal::Reached(
                        reached,
                    )) => {
                        assert_eq!(
                            (reached.scope.kind.as_str(), reached.amount),
                            (PERSON, person_cap),
                            "case {run_name}: Refusal::Reached must blame tightest Limit, got {reached:?}"
                        );
                    }
                    other => panic!("case {run_name}: expected Refusal::Reached, got {other:?}"),
                }
                match stop {
                    StopReason::Limit(reached) => {
                        assert_eq!(
                            (reached.scope.kind.as_str(), reached.amount),
                            (PERSON, person_cap),
                            "case {run_name}: StopReason::Limit must blame tightest Limit, got {reached:?}"
                        );
                    }
                    other => panic!("case {run_name}: expected StopReason::Limit, got {other:?}"),
                }
                let by_scope: Vec<(&str, u64, u64)> = usage
                    .iter()
                    .map(|u| (u.limit.scope.kind.as_str(), u.charged, u.left))
                    .collect();
                assert_eq!(
                    by_scope,
                    vec![
                        (INSTALL, person_cap, expected_install_left),
                        (PERSON, person_cap, 0),
                    ],
                    "case {run_name}: tighter Limit must reach left==0 while looser retains room"
                );
            });
        }
    }

    /// When viewer V1 leaves and viewer V2 joins while the Feed is awaiting
    /// a billing charge on a static source (no frames/commands), unified
    /// `sync_viewers` does not lose V2's join notification, so V2 is billed
    /// and hits the `live_view` Limit (ADRs 0031, 0041; issue #1009).
    ///
    /// Covers: `story:12-58`
    #[test]
    fn viewer_joining_while_previous_viewer_leaves_during_charge_await_is_billed_and_hits_limit() {
        goodfetch_test_support::runtime().block_on(async {
            let env = TestEnv::new();
            let clock = Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
            let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let limits = [live_view_limit(PERSON, "tester", 5)];

            let crossing_entered = Arc::new(tokio::sync::Notify::new());
            let crossing_release = Arc::new(tokio::sync::Notify::new());
            let entered_clone = Arc::clone(&crossing_entered);
            let release_clone = Arc::clone(&crossing_release);
            let paused_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let paused_clone = Arc::clone(&paused_once);

            let (ledger, _state, identity, run_charging, writer) =
                make_run_charging_with_crossings(
                    &env,
                    "lv-handoff",
                    clock,
                    &owner,
                    &limits,
                    Arc::new(move |crossed| {
                        let entered = Arc::clone(&entered_clone);
                        let release = Arc::clone(&release_clone);
                        let paused = Arc::clone(&paused_clone);
                        Box::pin(async move {
                            if crossed.iter().any(|c| c.threshold == 80)
                                && !paused.swap(true, std::sync::atomic::Ordering::SeqCst)
                            {
                                entered.notify_one();
                                release.notified().await;
                            }
                        })
                    }),
                )
                .await;

            let (tabs_tx, _) = watch::channel(vec![page("p1")]);
            let (pause_tx, _) = watch::channel(None);
            let provider: Arc<dyn WatchedSessions> = Arc::new(ChargedSessions {
                tabs: tabs_tx,
                pause: pause_tx,
                charging: run_charging.clone(),
                run_id: RunId::parse("lv-handoff").unwrap(),
                start: Start::Delayed(Duration::from_secs(4), clock),
                frame_senders: Mutex::new(Vec::new()),
            });
            let live_view = LiveView::with_settings(Arc::from([provider]), &owner, clock, None);

            // V1 connects; Feed awaits the 4s capture start.
            let v1 = live_view
                .watch(
                    &session(),
                    screen(800, 600, 1.0),
                    10,
                    Tiers::Any,
                    "tester".to_owned(),
                    ControlTimings::default(),
                )
                .unwrap();
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            // V0 joins & leaves briefly during capture start so `viewers` watch
            // is dirty when `ensure_capture` finishes, sending the loop directly
            // to the top-of-loop `charge_due_viewer_seconds().await` (4s -> 80%).
            clock.sleep(Duration::from_millis(200)).await;
            let v0 = live_view
                .watch(
                    &session(),
                    screen(800, 600, 1.0),
                    10,
                    Tiers::Any,
                    "transient".to_owned(),
                    ControlTimings::default(),
                )
                .unwrap();
            drop(v0);

            // Advance past the 4s start until the 4s charge suspends inside `on_crossings`.
            let wait_for_charge = async {
                tokio::select! {
                    () = crossing_entered.notified() => {}
                    () = async {
                        clock.sleep(Duration::from_secs(4)).await;
                        crossing_entered.notified().await;
                    } => {}
                }
            };
            tokio::time::timeout(Duration::from_secs(5), wait_for_charge)
                .await
                .expect("expected 80% crossing during top-of-loop charge");

            // While Feed is suspended in `charge_due_viewer_seconds().await`,
            // V1 leaves and V2 joins on the static source (zero frames emitted).
            drop(v1);
            let mut v2 = live_view
                .watch(
                    &session(),
                    screen(800, 600, 1.0),
                    10,
                    Tiers::Any,
                    "second".to_owned(),
                    ControlTimings::default(),
                )
                .unwrap();
            let _ = v2.news();
            crossing_release.notify_one();

            // V2 watches for 3 seconds: the 1 remaining second must be billed
            // and stop the Run at the 5-second Limit.
            tick_seconds(clock, 3).await;
            let stop_reason = identity.stop_reason();
            let v2_news = v2.news();

            drop(v2);
            live_view.stop().await;
            let _ = run_charging.give_back(&writer).await;
            let usage = ledger.usage(Product::Collie, clock.timestamp()).unwrap();
            writer.stop().await;
            owner.stop().await;

            assert!(
                matches!(stop_reason, Some(StopReason::Limit(ref r)) if r.usage_kind == LIVE_VIEW),
                "V2 joining during charge await must be billed and trigger live_view Limit stop; got stop_reason={stop_reason:?}, usage={usage:?}"
            );
            assert_eq!((usage[0].charged, usage[0].left), (5, 0));
            assert!(
                v2_news.iter().any(|m| matches!(
                    m,
                    LiveViewEngineMessage::Ended {
                        reason: LiveViewEnd::SessionClosed
                    }
                )),
                "V2 feed should end when Limit is reached: {v2_news:?}"
            );
        });
    }
}
