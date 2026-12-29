//! The Live view (ADRs 0031 and 0149): how a person watches one Session of a
//! Daemon, through a channel of its own beside the protocol's Connections.
//!
//! Its interface: [`LiveView`] is the driver, which a Daemon has one of.
//! [`LiveView::watch`] admits a viewer of a Session, up to
//! `live_view.max_viewers`, and [`channel::serve`] serves the WebSocket that
//! viewer opened. The driver alone owns the work of a frame: which tier
//! captures the Session and which follows one that failed, which frame a
//! viewer gets next, and when the capture stops. It decodes no frame, opens
//! no file, compiles nothing and starts no task for one.
//!
//! What it watches and where frames go pass two narrow traits: a
//! [`FrameSource`] captures one Session by one tier, and a [`VideoOutput`]
//! carries frames to one viewer. Whoever drives Sessions offers them as
//! [`WatchedSessions`], and each failure of a browser, an encoder or a
//! transport becomes one [`WatchFailure`] where it enters.

mod channel;
mod control_lock;
mod driver;
mod grant;
mod grants;
#[cfg(test)]
mod tests;

use std::fmt;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_protocol::live_view::{
    ENABLED, LiveViewIceServer, LiveViewInput, LiveViewPauseAnswer, LiveViewScreen, LiveViewSignal,
    LiveViewTier,
};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::{PauseOrigin, RunId};
use tokio::sync::watch;

use crate::call_error::CallError;
use crate::clock::Clock;
use crate::settings::{Settings, get_or_default};
use crate::tasks::TaskStarter;

pub use channel::fuzz_viewer_message;
pub(crate) use channel::{Admission, Channel, RelayedChannel, serve, serve_relayed};
pub(crate) use driver::LiveView;
use driver::{Frame, NotWatched, Tiers, Viewing};
pub(crate) use grant::validate_origin;
pub(crate) use grants::Grants;

/// Timings of a Session's Live view control lock (ADR 0031): idle warning,
/// idle release, and request timeout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControlTimings {
    /// `live_view.control.idle_warning` (default 2 minutes).
    pub idle_warning: Duration,
    /// `live_view.control.idle_release` (default 3 minutes).
    pub idle_release: Duration,
    /// `live_view.control.request_timeout` (default 30 seconds).
    pub request_timeout: Duration,
}

impl Default for ControlTimings {
    fn default() -> Self {
        Self {
            idle_warning: Duration::from_secs(120),
            idle_release: Duration::from_secs(180),
            request_timeout: Duration::from_secs(30),
        }
    }
}

/// What a Live view channel's viewer is permitted to do with Session control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ViewerRole {
    /// May watch, take/hand back control, send input, force control, and
    /// answer Human pauses.
    Operator,
    /// May watch, take/hand back control, send input, and answer Human pauses
    /// (cannot force).
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "assigned to non-operator accounts in #1096")
    )]
    Member,
    /// Control grant holder: may watch, take/hand back control, and send input,
    /// but cannot force control or resolve a Human pause by "Done"/"Decline"
    /// (pauses resolve only through `until` or a Page check, ADR 0092).
    ControlGrant,
    /// View-only: cannot take control, force, answer pauses, or send input.
    Viewer,
}

/// A boxed future of a frame source's or a video output's answer.
pub type Watching<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The longest side a frame is asked for, in device pixels.
const LONGEST_SIDE: f64 = 8192.0;

/// Whether `live_view.enabled` is on in `settings` as they read now: a
/// hand edit of the files is seen at the next read.
pub(crate) async fn enabled(settings: &Settings) -> bool {
    let machine = settings.snapshot().await;
    get_or_default(machine.resolved().ok(), &ENABLED)
}

/// The Sessions a Live view can watch, which the crate that drives them
/// offers ([`Contribution::with_watched_sessions`](crate::composition::Contribution::with_watched_sessions)).
pub trait WatchedSessions: Send + Sync {
    /// The open Session `session`, as a Live view watches it; `None` when
    /// it is none of these.
    fn watch(&self, session: &SessionId) -> Option<WatchedSession>;

    /// Observes Live view control-lock ownership changes on `session` so the
    /// page crate can hold `PageHold::Person` and pause/resume the Consent
    /// prompt runner without polling (ADRs 0040, 0048, 0122).
    fn control_observer(&self, _session: &SessionId) -> Option<Arc<dyn LiveViewControlObserver>> {
        None
    }
}

/// One waiting Human pause on a watched Session, published to Live view
/// viewers as `LiveViewEngineMessage::Pause` (ADRs 0031, 0092 and 0113).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchedPause {
    /// The waiting pause's ID from `needs_you.list`.
    pub id: String,
    /// The paused page.
    pub page: PageId,
    /// Why the pause waits.
    pub reason: Option<String>,
    /// Its `until` condition, as text.
    pub until: Option<String>,
    /// Who raised it.
    pub raised_by: PauseOrigin,
    /// Since when it waits.
    pub since: SystemTime,
    /// When it ends unanswered, if bounded.
    pub deadline: Option<SystemTime>,
}

/// Outcome of delivering "Hand back" to a Session's waiting Human pause
/// (ADRs 0031 and 0092).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandBackOutcome {
    /// The pause ended (its `until` condition and Page check passed), or no
    /// Human pause was waiting on the Session.
    Resumed,
    /// A Human pause is still waiting because its `until` condition or Page
    /// check did not pass; control returns to *waiting*.
    StillWaiting,
}

/// Delivers a Live view viewer's pause answer (`done` or `decline`) or
/// "Hand back" to the Human pause waiting on a Session (ADRs 0031, 0092 and
/// 0113).
pub trait LiveViewPauseResponder: Send + Sync {
    /// Delivers `answer` from `person` to the Session's waiting Human pause.
    ///
    /// # Errors
    ///
    /// Returns a [`CallError`] when `done` is sent while `until` does not hold
    /// (`human_pause_condition_unmet`) or when no pause waits on the Session.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting for the pause condition check or
    /// confirmation; if the answer was already accepted before cancellation,
    /// the Human pause remains resolved.
    fn answer(
        &self,
        answer: LiveViewPauseAnswer,
        person: String,
    ) -> Watching<'_, Result<(), CallError>>;

    /// Delivers "Hand back" from `person` to any waiting Human pause on the
    /// Session, running its `until` check and Page check before ending the
    /// pause (ADRs 0031 and 0092). When `require_condition_or_page_check` is
    /// `true` (a `ControlGrant` viewer), a bare pause with neither `until` nor
    /// a declared `session.page_check` stays waiting instead of resolving.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future abandons the in-flight hand-back check; if the
    /// pause was not yet resolved, it remains waiting.
    fn hand_back(
        &self,
        _person: String,
        _require_condition_or_page_check: bool,
    ) -> Watching<'_, HandBackOutcome> {
        Box::pin(async { HandBackOutcome::Resumed })
    }
}

/// Observes Live view control-lock ownership changes on a Session so the page
/// crate can hold `PageHold::Person` on its pages (ADRs 0040, 0122) and stop
/// or resume the Consent prompt runner (ADR 0048) without polling.
pub trait LiveViewControlObserver: Send + Sync {
    /// Called when a person takes control (or control passes to a new holder).
    fn control_taken(&self, holder: &str);

    /// Called when control leaves every person (hand back, idle release,
    /// holder disconnect, pause resolved, or Session end).
    fn control_released(&self);
}

/// Dispatches a holder's Live view input event (`Pointer`, `Wheel`, `Key`,
/// `Composition`, `Touch`) to a page of a watched Session (ADR 0031, C1).
pub trait LiveViewInputDispatcher: Send + Sync {
    /// Dispatches `input` to `page`.
    ///
    /// # Errors
    ///
    /// Why the browser could not accept the input.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting for the browser's acknowledgement;
    /// an input command already written to the browser transport may still be
    /// delivered.
    fn dispatch<'a>(
        &'a self,
        page: &'a PageId,
        input: LiveViewInput,
    ) -> Watching<'a, Result<(), CallError>>;
}

/// One open Session, as a Live view watches it.
pub struct WatchedSession {
    /// Its tabs, oldest first, as they are now; its sender dropped once the
    /// Session closed.
    pub tabs: watch::Receiver<Vec<PageId>>,
    /// What captures it, the best tier first: none started, each used once
    /// those before it failed.
    pub sources: Vec<Box<dyn FrameSource>>,
    /// The Human pause currently waiting on this Session, if any.
    pub pause: watch::Receiver<Option<WatchedPause>>,
    /// Delivers a viewer's `LiveViewViewerMessage::Pause` answer to this
    /// Session's waiting Human pause, when supported.
    pub pause_responder: Option<Arc<dyn LiveViewPauseResponder>>,
    /// Dispatches a control holder's input events to the shown page.
    pub input_dispatcher: Option<Arc<dyn LiveViewInputDispatcher>>,
    /// Session/Run-scoped control lock timings, overriding machine defaults
    /// when set at the Connection, Run, or Session layer.
    pub control_timings: Option<ControlTimings>,
    /// The Run owning this Session, attached to control-lock Audit entries.
    pub run_id: Option<RunId>,
}

/// One tier's capture of one Session.
pub trait FrameSource: Send {
    /// The tier.
    fn tier(&self) -> LiveViewTier;

    /// Starts capturing `page` at `size`, once stopped or at first.
    ///
    /// # Errors
    ///
    /// Why it cannot: it is then stopped.
    ///
    /// # Cancel safety
    ///
    /// After dropping the future, [`FrameSource::stop`] stops what started.
    fn start<'a>(
        &'a mut self,
        page: &'a PageId,
        size: FrameSize,
    ) -> Watching<'a, Result<(), WatchFailure>>;

    /// The next frame, once one comes: the source then acknowledges it and
    /// captures on, whether a viewer takes it or not.
    ///
    /// # Errors
    ///
    /// Why no more come.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no frame.
    fn next(&mut self) -> Watching<'_, Result<SourceFrame, WatchFailure>>;

    /// Stops capturing, if it started.
    fn stop(&mut self) -> Watching<'_, ()>;
}

/// What carries frames to one viewer.
trait VideoOutput: Send {
    /// Sends `frame` to the viewer.
    ///
    /// # Errors
    ///
    /// Why it cannot, which ends the viewer's channel.
    fn send<'a>(&'a mut self, frame: &'a Frame) -> Watching<'a, Result<(), WatchFailure>>;
}

/// The size a frame is captured within, in device pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameSize {
    /// Its width.
    pub width: u32,
    /// Its height.
    pub height: u32,
}

impl FrameSize {
    /// The smallest size that fills every one of `screens`, so each shows
    /// the Session at its own resolution; `None` for no screen.
    fn filling<'a>(screens: impl IntoIterator<Item = &'a LiveViewScreen>) -> Option<Self> {
        screens
            .into_iter()
            .map(|screen| Self {
                width: device_pixels(screen.width, screen.device_pixel_ratio),
                height: device_pixels(screen.height, screen.device_pixel_ratio),
            })
            .reduce(|one, other| Self {
                width: one.width.max(other.width),
                height: one.height.max(other.height),
            })
    }
}

/// A side of `css` CSS pixels in device pixels, from 1 to [`LONGEST_SIDE`]
/// whatever `ratio` a viewer says.
fn device_pixels(css: u32, ratio: f64) -> u32 {
    let ratio = if ratio.is_finite() && ratio > 0.0 {
        ratio
    } else {
        1.0
    };
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a whole number from 1 to 8192"
    )]
    let side = (f64::from(css) * ratio).round().clamp(1.0, LONGEST_SIDE) as u32;
    side
}

/// A frame as its source gives it.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceFrame {
    /// The shown page's width, in its CSS pixels.
    pub width: f64,
    /// The shown page's height, in its CSS pixels.
    pub height: f64,
    /// The frame, encoded as its source's tier says and then in base64.
    pub data: String,
}

/// Why a Live view's capture or its output failed: what every failure of a
/// browser, an encoder or a transport becomes where it enters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatchFailure {
    /// The page shown is gone: the Session's next tab is shown instead.
    PageGone,
    /// The browser answered that it does not capture.
    CaptureRefused(Diagnosis),
    /// The browser answered nothing in time.
    CaptureTimedOut,
    /// The capture's events fell behind it, a passing state: the same
    /// page's capture starts again on the same tier up to a bound without
    /// a published frame, then falls back to the next tier.
    FellBehind,
    /// The browser is gone.
    BrowserGone,
    /// The viewer is gone.
    ViewerGone,
    /// A failure this engine does not know, as its source tells it.
    Unrecognized(Diagnosis),
}

/// A source's own account of a [`WatchFailure`], never matched on: the
/// method it sent and the kind of failure, with any text of the browser's,
/// an encoder's or a transport's already redacted by the source that tells
/// it (ADR 0127), as the CDP crate's failures are. It is shown as it is, so
/// a failure the Live view does not know yet is noticed and added to its
/// table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnosis(String);

impl Diagnosis {
    /// The account `text`, whose party text its source already redacted.
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }
}

impl fmt::Display for Diagnosis {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl fmt::Display for WatchFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PageGone => formatter.write_str("the page shown is gone"),
            Self::CaptureRefused(reason) => {
                write!(formatter, "the browser refused to capture: {reason}")
            }
            Self::CaptureTimedOut => formatter.write_str("the browser did not answer in time"),
            Self::FellBehind => formatter.write_str("the capture's events fell behind it"),
            Self::BrowserGone => formatter.write_str("the browser is gone"),
            Self::ViewerGone => formatter.write_str("the viewer is gone"),
            Self::Unrecognized(failure) => write!(formatter, "the capture failed: {failure}"),
        }
    }
}

/// Why a viewer's Live view WebRTC peer failed (ADRs 0031, 0127 and 0130):
/// what every ICE, DTLS, SDP, packet, socket, or VP8 encoder failure becomes
/// at its translation point. Every variant causes the Live view driver to fall
/// back to JPEG frames over the channel, never an error a person sees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebRtcFailure {
    /// ICE connectivity was refused, timed out, or failed candidate checks.
    IceFailed(Diagnosis),
    /// The ICE connection dropped after connecting.
    IceDisconnected,
    /// The DTLS handshake or certificate fingerprint verification failed.
    DtlsFailed(Diagnosis),
    /// The remote SDP offer/answer or signalling state was rejected.
    SdpRejected(Diagnosis),
    /// RTP packetization, network packet parsing, or transport framing failed.
    PacketFailed(Diagnosis),
    /// Opening, reading, or writing the peer's UDP socket failed.
    SocketFailed(Diagnosis),
    /// Decoding the captured JPEG frame or encoding it to VP8 failed.
    EncoderFailed(Diagnosis),
    /// The remote peer closed its WebRTC connection.
    PeerClosed,
    /// A failure this engine does not recognize yet, logged at `warn` so it
    /// can be classified and added to the translation table.
    Unrecognized(Diagnosis),
}

impl fmt::Display for WebRtcFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IceFailed(reason) => write!(formatter, "WebRTC ICE failed: {reason}"),
            Self::IceDisconnected => formatter.write_str("WebRTC ICE disconnected"),
            Self::DtlsFailed(reason) => write!(formatter, "WebRTC DTLS failed: {reason}"),
            Self::SdpRejected(reason) => write!(formatter, "WebRTC SDP rejected: {reason}"),
            Self::PacketFailed(reason) => write!(formatter, "WebRTC packet failed: {reason}"),
            Self::SocketFailed(reason) => write!(formatter, "WebRTC UDP socket failed: {reason}"),
            Self::EncoderFailed(reason) => write!(formatter, "WebRTC VP8 encoder failed: {reason}"),
            Self::PeerClosed => formatter.write_str("WebRTC peer closed"),
            Self::Unrecognized(reason) => {
                write!(formatter, "WebRTC failed with unrecognized error: {reason}")
            }
        }
    }
}

/// Configuration handed to a [`WebRtcPeerFactory`] when a viewer initiates
/// WebRTC negotiation on its Live view channel (ADRs 0031, 0043, 0059, 0060).
#[derive(Clone, Debug)]
pub struct WebRtcSessionConfig {
    /// Configured ICE servers from `live_view.webrtc.ice_servers`. When empty,
    /// the peer uses host candidates only and makes zero external connections.
    pub ice_servers: Vec<LiveViewIceServer>,
    /// Local IP address the channel's TCP socket was accepted on, used to bind
    /// the UDP host candidate without probing external routes.
    pub local_ip: Option<IpAddr>,
    /// Maximum time allowed for ICE + DTLS connection before falling back to
    /// JPEG (derived from `timeout.hello`, ADR 0059).
    pub connect_timeout: Duration,
    /// Engine clock used for `str0m` time and deadlines (ADR 0059).
    pub clock: Clock,
    /// Task starter used to run the single-threaded VP8 encoder actor through
    /// `tasks` (ADR 0060).
    pub tasks: TaskStarter,
}

/// An event produced by an active [`WebRtcPeer`] for its Live view channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebRtcEvent {
    /// An outgoing WebRTC signalling message (`answer` or `candidate`) to send
    /// on the channel.
    Signal(LiveViewSignal),
    /// ICE and DTLS connected; the channel should stream frames to
    /// [`WebRtcPeer::send_frame`] instead of sending JPEG frames.
    Connected,
}

/// One viewer's WebRTC video peer (ADRs 0031, 0087 and 0130).
///
/// Owned by a single Live view channel task. Any `Err(WebRtcFailure)` ends
/// the peer and falls back cleanly to JPEG frames over the channel.
pub trait WebRtcPeer: Send {
    /// Accepts a viewer's WebRTC signal (`offer`, `answer`, or `candidate`).
    ///
    /// # Errors
    ///
    /// Any peer failure, causing the channel to fall back to JPEG.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the peer in an intermediate state; the
    /// caller drops the peer when cancelling the channel.
    fn accept_signal(&mut self, signal: LiveViewSignal) -> Watching<'_, Result<(), WebRtcFailure>>;

    /// Waits for the next outgoing signal or connection state transition while
    /// driving UDP I/O and `str0m` timers.
    ///
    /// # Errors
    ///
    /// Any peer failure, causing the channel to fall back to JPEG.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it resolves loses no peer state; polling
    /// again resumes driving the socket and timers.
    fn poll_event(&mut self) -> Watching<'_, Result<WebRtcEvent, WebRtcFailure>>;

    /// Encodes `jpeg` into VP8 and transmits it over the connected video track.
    ///
    /// # Errors
    ///
    /// Any encoder or peer failure, causing the channel to fall back to JPEG.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting for this frame; the caller drops the
    /// peer when cancelling the channel.
    fn send_frame<'a>(&'a mut self, jpeg: &'a [u8]) -> Watching<'a, Result<(), WebRtcFailure>>;
}

/// Constructs a [`WebRtcPeer`] for one Live view channel (ADRs 0031, 0087 and
/// 0130). Passed in by `goodfetch-live-view` in executable compositions and
/// omitted from linked SDK engines.
pub trait WebRtcPeerFactory: Send + Sync {
    /// Opens a new WebRTC peer for a viewer initiating WebRTC negotiation.
    ///
    /// # Errors
    ///
    /// Any setup failure, causing the channel to fall back to JPEG.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cleans up any partially initialized peer.
    fn open(
        &self,
        config: WebRtcSessionConfig,
    ) -> Watching<'_, Result<Box<dyn WebRtcPeer>, WebRtcFailure>>;
}
