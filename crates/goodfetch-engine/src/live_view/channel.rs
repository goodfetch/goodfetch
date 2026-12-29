//! One viewer's channel: its `open`, held to the Daemon's token as a
//! Connection's `hello` is, then the Session's news and frames one way and
//! the viewer's screen and acknowledgements the other. A first message that
//! is no `open`, or whose token is missing or wrong, closes the channel
//! unanswered, as does one too long or too late, so a stranger learns
//! nothing; the caller records the refusal. Every message but a frame
//! passes the masks of the live Runs, as a Connection's do.

use std::future::Future;
use std::net::IpAddr;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::SplitSink;
use futures_util::{Sink, SinkExt as _, Stream, StreamExt as _};
use goodfetch_protocol::audit::RefusalReason;
use goodfetch_protocol::group::RUN_MOVED;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::live_view::{
    CONTROL_IDLE_RELEASE, CONTROL_IDLE_WARNING, CONTROL_REQUEST_TIMEOUT, LIVE_VIEW_GRANT_INVALID,
    LIVE_VIEW_VIEWER_LIMIT, LiveViewEnd, LiveViewEngineMessage, LiveViewGrantInvalidDetails,
    LiveViewGrantMode, LiveViewGrantRefusalReason, LiveViewIceServer, LiveViewScreen, LiveViewTier,
    LiveViewViewerLimitDetails, LiveViewViewerMessage, MAX_VIEWERS, TIER, WEBRTC_ICE_SERVERS,
};
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::settings::{SettingLimit, SettingsLayer};
use serde_json::Value;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::{Error, Message};

use super::grants::{GrantAuditTask, GrantOpenAttempt, GrantTable, OpenedGrant, grant_principal};
use super::{
    ControlTimings, Frame, LiveView, NotWatched, Tiers, VideoOutput, ViewerRole, Viewing,
    WatchFailure, Watching, WebRtcEvent, WebRtcFailure,
};
use crate::call_error::CallError;
use crate::clock::Clock;
use crate::endpoint::same_token;
use crate::engine_context::{GroupRouter, LiveViewRelay, LiveViewRoute};
use crate::mask::{Masks, Scope};
use crate::settings::{Resolved, get_or_default};

mod webrtc;
use webrtc::{WebRtcContext, WebRtcState};

/// What a Daemon's Live view settings say, read as a channel opens.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Admission {
    /// `live_view.max_viewers`.
    pub(super) max_viewers: NonZeroU64,
    /// `live_view.max_viewers` as a refusal names it: its value and its
    /// layer.
    pub(super) limit: SettingLimit,
    /// `live_view.tier`.
    pub(super) tiers: Tiers,
    /// `live_view.control.*` timings resolved from machine settings (fallback
    /// when a Session provides no run/session-scoped timings).
    pub(super) control_timings: ControlTimings,
    /// `live_view.webrtc.ice_servers`: empty means host candidates only (ADR 0043).
    pub(super) ice_servers: Vec<LiveViewIceServer>,
}

impl Admission {
    /// What `resolved` says, or the catalog's defaults when the machine's
    /// settings could not be read.
    pub(crate) fn of(resolved: Option<&Resolved>) -> Self {
        let max_viewers: NonZeroU64 = get_or_default(resolved, &MAX_VIEWERS);
        let (layer, origin) = resolved
            .and_then(|resolved| resolved.effective(&MAX_VIEWERS))
            .map_or((SettingsLayer::Default, None), |effective| {
                (effective.layer, effective.origin)
            });
        let tier: &str = get_or_default(resolved, &TIER);
        let control_timings = ControlTimings {
            idle_warning: get_or_default(resolved, &CONTROL_IDLE_WARNING),
            idle_release: get_or_default(resolved, &CONTROL_IDLE_RELEASE),
            request_timeout: get_or_default(resolved, &CONTROL_REQUEST_TIMEOUT),
        };
        let ice_servers = resolved
            .and_then(|resolved| resolved.effective(&WEBRTC_ICE_SERVERS))
            .and_then(|effective| serde_json::from_value(effective.value.clone()).ok())
            .unwrap_or_default();
        Self {
            max_viewers,
            limit: SettingLimit {
                key: MAX_VIEWERS.name.to_owned(),
                value: max_viewers.get().into(),
                layer,
                origin,
            },
            tiers: match tier {
                "screencast" => Tiers::Only(LiveViewTier::Screencast),
                _ => Tiers::Any,
            },
            control_timings,
            ice_servers,
        }
    }
}

/// What a channel needs of its Daemon.
pub(crate) struct Channel {
    /// The Daemon's Live view.
    pub(crate) live_view: LiveView,
    /// The Daemon's token, which `open` carries.
    pub(crate) token: std::sync::Arc<str>,
    /// The person acting on this channel (the OS user on a single-user Daemon).
    pub(crate) person: std::sync::Arc<str>,
    /// The control role of this viewer (`Operator`, `Member`, or `Viewer`).
    pub(crate) role: ViewerRole,
    /// The live Runs' masks.
    pub(crate) masks: Masks,
    /// The Daemon's clock.
    pub(crate) clock: Clock,
    /// Its settings, as the channel opened.
    pub(crate) admission: Admission,
    /// How long a closed channel still drains viewer frames before closing
    /// (derived from `timeout.close`, ADR 0059).
    pub(crate) linger: Duration,
    /// When `open` must have come by, from `timeout.hello`; none for no
    /// bound.
    pub(crate) deadline: Option<Instant>,
    /// How long `open` may be, from `network.max_hello_size`.
    pub(crate) max_open_size: usize,
    /// Daemon group router for redirecting or relaying remote Sessions and
    /// verifying single-use redirect tokens (ADRs 0055 and 0149).
    pub(crate) group_router: Option<Arc<dyn GroupRouter>>,
    /// The `Origin` header sent on the channel's WebSocket handshake, if any
    /// (ADR 0149).
    pub(crate) origin: Option<String>,
    /// Whether the handshake's `Origin` matched the Daemon's own authorities
    /// (required for the Daemon token and redirect tokens).
    pub(crate) origin_matches_daemon: bool,
    /// Local IP address of the accepted channel TCP socket, used to bind a
    /// WebRTC host-candidate UDP socket without probing external routes.
    pub(crate) local_ip: Option<IpAddr>,
}

/// How a viewer's first message opens its channel.
enum Opening {
    /// It watches this Session on this screen, optionally under a Live view
    /// grant.
    Open {
        session: SessionId,
        screen: LiveViewScreen,
        grant: Option<OpenedGrant>,
    },
    /// A grant token was presented but refused (`live_view_grant_invalid`).
    GrantRefused(LiveViewGrantRefusalReason),
    /// Its token was right, its message not: answered, then closed.
    Invalid(String),
    /// Closed unanswered, for this reason.
    Refused(RefusalReason),
    /// The viewer left first.
    Gone,
}

/// Why a channel's watch ended.
enum Ending {
    /// What the viewer is told last.
    Told(LiveViewEngineMessage),
    /// The viewer went away, or its channel failed.
    Gone,
}

/// Serves a viewer's channel over `socket` until it ends, or until
/// `closing` ends, which tells the viewer the Daemon is stopping.
///
/// # Errors
///
/// Why its first message was refused unanswered, which the caller records.
///
/// # Cancel safety
///
/// Dropping the future drops the channel and leaves the Session.
pub(crate) async fn serve<S>(
    channel: Channel,
    socket: S,
    closing: impl Future<Output = ()>,
) -> Result<(), RefusalReason>
where
    S: Stream<Item = Result<Message, Error>> + Sink<Message, Error = Error> + Send + Unpin,
{
    let (mut sink, mut stream) = socket.split();
    let (session, screen, opened_grant) = match read_opening(&mut stream, &channel).await {
        Opening::Open {
            session,
            screen,
            grant,
        } => (session, screen, grant),
        Opening::GrantRefused(reason) => {
            let refused = error_message(&grant_invalid_error(reason));
            end_channel(&channel, &mut sink, &mut stream, Some(refused)).await;
            return Ok(());
        }
        Opening::Refused(reason) => {
            end_channel(&channel, &mut sink, &mut stream, None).await;
            return Err(reason);
        }
        Opening::Invalid(reason) => {
            let error = CallError::protocol(ProtocolFailure::InvalidParams, reason);
            end_channel(
                &channel,
                &mut sink,
                &mut stream,
                Some(error_message(&error)),
            )
            .await;
            return Ok(());
        }
        Opening::Gone => return Ok(()),
    };
    let (person, role, grant_id, grant_close_rx) = principal_of(opened_grant, &channel);
    let admission = &channel.admission;
    let watched = channel.live_view.watch(
        &session,
        screen,
        admission.max_viewers.get(),
        admission.tiers,
        person.clone(),
        admission.control_timings,
    );
    let mut viewing = match watched {
        Ok(viewing) => viewing,
        Err(NotWatched::UnknownSession) if grant_id.is_none() && channel.group_router.is_some() => {
            serve_remote_group_session(&channel, &session, screen, &mut sink, &mut stream, closing)
                .await;
            return Ok(());
        }
        Err(not_watched) => {
            if let Some(id) = &grant_id {
                channel.live_view.grants().close(id).await;
            }
            let last = refusal(not_watched, &session, admission);
            end_channel(&channel, &mut sink, &mut stream, Some(last)).await;
            return Ok(());
        }
    };
    let opened = LiveViewEngineMessage::Opened {
        session,
        tier: viewing.tier(),
    };
    let webrtc_context = WebRtcContext {
        factory: channel.live_view.webrtc_factory(),
        ice_servers: &channel.admission.ice_servers,
        local_ip: channel.local_ip,
        connect_timeout: channel.live_view.webrtc_connect_timeout(),
        clock: channel.clock,
        tasks: channel.live_view.task_starter(),
    };
    let ending = run_session(
        &mut viewing,
        &mut sink,
        &mut stream,
        &channel.masks,
        (&person, role),
        opened,
        &webrtc_context,
        closing,
        grant_close_rx,
    )
    .await;
    drop(viewing);
    if let Some(id) = &grant_id {
        channel.live_view.grants().close(id).await;
    }
    if let Ending::Told(last) = ending {
        end_channel(&channel, &mut sink, &mut stream, Some(last)).await;
    }
    Ok(())
}

async fn end_channel<S>(
    channel: &Channel,
    sink: &mut SplitSink<S, Message>,
    stream: &mut futures_util::stream::SplitStream<S>,
    last: Option<LiveViewEngineMessage>,
) where
    S: Stream<Item = Result<Message, Error>> + Sink<Message, Error = Error> + Unpin,
{
    end(
        sink,
        stream,
        channel.clock,
        channel.linger,
        last.map(|message| (message, &channel.masks)),
    )
    .await;
}

async fn read_opening<S>(stream: &mut S, channel: &Channel) -> Opening
where
    S: Stream<Item = Result<Message, Error>> + Unpin,
{
    let clock = channel.clock;
    let deadline = channel.deadline;
    let reading = opening(stream, channel);
    tokio::select! {
        biased;
        opening = reading => opening,
        () = sleep_until(clock, deadline) => Opening::Refused(RefusalReason::HelloTimedOut),
    }
}

fn principal_of(
    opened_grant: Option<OpenedGrant>,
    channel: &Channel,
) -> (
    String,
    ViewerRole,
    Option<goodfetch_protocol::live_view::LiveViewGrantId>,
    Option<oneshot::Receiver<LiveViewEnd>>,
) {
    match opened_grant {
        Some(grant) => {
            let role = match grant.mode {
                LiveViewGrantMode::View => ViewerRole::Viewer,
                LiveViewGrantMode::Control => ViewerRole::ControlGrant,
            };
            (
                grant_principal(&grant.id),
                role,
                Some(grant.id),
                Some(grant.close_rx),
            )
        }
        None => (channel.person.to_string(), channel.role, None, None),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal watch loop adapter separating select arms from channel setup"
)]
async fn run_session<S>(
    viewing: &mut Viewing,
    sink: &mut SplitSink<S, Message>,
    stream: &mut futures_util::stream::SplitStream<S>,
    masks: &Masks,
    viewer: (&str, ViewerRole),
    opened: LiveViewEngineMessage,
    webrtc: &WebRtcContext<'_>,
    closing: impl Future<Output = ()>,
    grant_close_rx: Option<oneshot::Receiver<LiveViewEnd>>,
) -> Ending
where
    S: Stream<Item = Result<Message, Error>> + Sink<Message, Error = Error> + Send + Unpin,
{
    let watching = watch(
        viewing, sink, stream, masks, viewer.0, viewer.1, opened, webrtc,
    );
    tokio::select! {
        biased;
        () = closing => Ending::Told(LiveViewEngineMessage::Ended {
            reason: LiveViewEnd::DaemonStopping,
        }),
        reason = wait_grant_close(grant_close_rx) => Ending::Told(LiveViewEngineMessage::Ended {
            reason,
        }),
        ending = watching => ending,
    }
}

/// The last message of a channel `open` asked for in vain.
fn refusal(
    not_watched: NotWatched,
    session: &SessionId,
    admission: &Admission,
) -> LiveViewEngineMessage {
    let error = match not_watched {
        NotWatched::ViewerLimit => CallError::new(
            &LIVE_VIEW_VIEWER_LIMIT,
            format!(
                "{} viewers watch Session `{}` already, as many as `live_view.max_viewers` allows",
                admission.max_viewers, session.0
            ),
            &LiveViewViewerLimitDetails {
                limit: admission.limit.clone(),
            },
        ),
        NotWatched::UnknownSession => CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("no open Session of this Daemon is `{}`", session.0),
        ),
        NotWatched::NoTier => {
            return LiveViewEngineMessage::Ended {
                reason: LiveViewEnd::CaptureLost,
            };
        }
    };
    error_message(&error)
}

fn error_message(error: &CallError) -> LiveViewEngineMessage {
    error.record_outcome();
    LiveViewEngineMessage::Error {
        error: error.to_error_object(),
    }
}

/// Reads the viewer's first message and what it opens.
async fn opening<S>(stream: &mut S, channel: &Channel) -> Opening
where
    S: Stream<Item = Result<Message, Error>> + Unpin,
{
    let bytes = loop {
        match stream.next().await {
            Some(Ok(Message::Text(text))) => break text.as_bytes().to_vec(),
            Some(Ok(Message::Binary(bytes))) => break bytes.to_vec(),
            Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
            Some(Err(Error::Capacity(_))) => {
                return Opening::Refused(RefusalReason::HelloTooLarge);
            }
            Some(Ok(Message::Close(_)) | Err(_)) | None => return Opening::Gone,
        }
    };
    if bytes.len() > channel.max_open_size {
        return Opening::Refused(RefusalReason::HelloTooLarge);
    }
    opened_with_grants(&bytes, channel).await
}

async fn opened_with_grants(bytes: &[u8], channel: &Channel) -> Opening {
    let origin = channel.origin.as_deref();
    let (opening, audits) = open_frame(
        bytes,
        &channel.token,
        channel.origin_matches_daemon,
        origin,
        channel.group_router.as_deref(),
        |given, session, open_valid| {
            channel
                .live_view
                .grants()
                .try_open_sync(given, session, origin, open_valid)
        },
    );
    channel.live_view.grants().record_audits(audits).await;
    opening
}

fn parse_open_message(value: Value, grant: Option<OpenedGrant>) -> Opening {
    match serde_json::from_value::<LiveViewViewerMessage>(value) {
        Ok(LiveViewViewerMessage::Open {
            session, screen, ..
        }) => Opening::Open {
            session,
            screen,
            grant,
        },
        Ok(_) => Opening::Refused(RefusalReason::HelloNotFirst),
        Err(error) => Opening::Invalid(format!("`open` is not a Live view's: {error}")),
    }
}

/// Validates and classifies the first viewer frame (`open`) under the Daemon
/// token, redirect token, or a Live view grant.
///
/// Shared by the live WebSocket handler and [`fuzz_viewer_message`] so both
/// run the exact same production parsing, origin, and grant checks.
fn open_frame(
    bytes: &[u8],
    token: &str,
    origin_matches_daemon: bool,
    origin: Option<&str>,
    group_router: Option<&dyn GroupRouter>,
    try_grant: impl FnOnce(&str, &SessionId, bool) -> (GrantOpenAttempt, Vec<GrantAuditTask>),
) -> (Opening, Vec<GrantAuditTask>) {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return (Opening::Refused(RefusalReason::HelloNotFirst), Vec::new());
    };
    if value.get("kind").and_then(Value::as_str) != Some("open") {
        return (Opening::Refused(RefusalReason::HelloNotFirst), Vec::new());
    }
    let Some(given) = value
        .get("token")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return (Opening::Refused(RefusalReason::TokenMissing), Vec::new());
    };
    let daemon_token_ok = same_token(&given, token);
    let session_hint = value
        .get("session")
        .and_then(Value::as_str)
        .map(|s| SessionId(s.to_owned()));
    let redirect_token_ok = !daemon_token_ok
        && origin_matches_daemon
        && session_hint.as_ref().is_some_and(|session| {
            group_router.is_some_and(|router| router.verify_live_view_token(session, &given))
        });

    if (daemon_token_ok && origin_matches_daemon) || redirect_token_ok {
        return (parse_open_message(value, None), Vec::new());
    }

    if let Some(session) = &session_hint {
        let parsed = parse_open_message(value, None);
        let open_valid = matches!(parsed, Opening::Open { .. });
        let (attempt, audits) = try_grant(&given, session, open_valid);
        match attempt {
            GrantOpenAttempt::Admitted(grant) => {
                if let Opening::Open {
                    session, screen, ..
                } = parsed
                {
                    return (
                        Opening::Open {
                            session,
                            screen,
                            grant: Some(grant),
                        },
                        audits,
                    );
                }
                return (parsed, audits);
            }
            GrantOpenAttempt::MalformedOpen => return (parsed, audits),
            GrantOpenAttempt::Refused(reason) => {
                return (Opening::GrantRefused(reason), audits);
            }
            GrantOpenAttempt::WrongSession => {
                return (Opening::Refused(RefusalReason::TokenWrong), audits);
            }
            GrantOpenAttempt::NotAGrant => {}
        }
    }

    if daemon_token_ok {
        return (
            Opening::Refused(if origin.is_some() {
                RefusalReason::OriginForeign
            } else {
                RefusalReason::OriginMissing
            }),
            Vec::new(),
        );
    }
    (Opening::Refused(RefusalReason::TokenWrong), Vec::new())
}

fn grant_invalid_error(reason: LiveViewGrantRefusalReason) -> CallError {
    let reason_text = match reason {
        LiveViewGrantRefusalReason::Origin => "origin",
        LiveViewGrantRefusalReason::Used => "used",
        LiveViewGrantRefusalReason::Revoked => "revoked",
        LiveViewGrantRefusalReason::Expired => "expired",
    };
    CallError::new(
        &LIVE_VIEW_GRANT_INVALID,
        format!("Live view grant invalid ({reason_text})"),
        &LiveViewGrantInvalidDetails { reason },
    )
}

async fn wait_grant_close(close_rx: Option<oneshot::Receiver<LiveViewEnd>>) -> LiveViewEnd {
    match close_rx {
        Some(rx) => match rx.await {
            Ok(reason) => reason,
            Err(_) => std::future::pending().await,
        },
        None => std::future::pending().await,
    }
}

enum WatchWake {
    ViewingChanged,
    WebRtc(Result<WebRtcEvent, WebRtcFailure>),
    Incoming(Option<Vec<u8>>),
    TooLarge,
    Closed,
}

/// Watches the Session until the channel ends: `opened` first, then each
/// change and each frame the viewer is due.
#[expect(
    clippy::too_many_arguments,
    reason = "internal watch loop receives its split socket, viewer identity, and WebRTC context"
)]
async fn watch<S>(
    viewing: &mut Viewing,
    sink: &mut SplitSink<S, Message>,
    stream: &mut futures_util::stream::SplitStream<S>,
    masks: &Masks,
    person: &str,
    role: ViewerRole,
    opened: LiveViewEngineMessage,
    webrtc_ctx: &WebRtcContext<'_>,
) -> Ending
where
    S: Stream<Item = Result<Message, Error>> + Sink<Message, Error = Error> + Send + Unpin,
{
    if send(sink, masks, &opened).await.is_err() {
        return Ending::Gone;
    }
    let mut webrtc = WebRtcState::Inactive;
    loop {
        for news in viewing.news() {
            if matches!(news, LiveViewEngineMessage::Ended { .. }) {
                return Ending::Told(news);
            }
            if send(sink, masks, &news).await.is_err() {
                return Ending::Gone;
            }
        }
        if webrtc
            .send_due_frame(viewing, &mut Output(sink))
            .await
            .is_err()
        {
            return Ending::Gone;
        }
        let webrtc_active = webrtc.is_active();
        let wake = tokio::select! {
            biased;
            event = webrtc.poll_event(), if webrtc_active => WatchWake::WebRtc(event),
            () = viewing.changed() => WatchWake::ViewingChanged,
            message = stream.next() => match message {
                Some(Ok(Message::Text(text))) => WatchWake::Incoming(Some(text.as_bytes().to_vec())),
                Some(Ok(Message::Binary(bytes))) => WatchWake::Incoming(Some(bytes.to_vec())),
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => WatchWake::Incoming(None),
                Some(Err(Error::Capacity(_))) => WatchWake::TooLarge,
                Some(Ok(Message::Close(_)) | Err(_)) | None => WatchWake::Closed,
            },
        };
        match wake {
            WatchWake::ViewingChanged | WatchWake::Incoming(None) => {}
            WatchWake::TooLarge => {
                return Ending::Told(error_message(&CallError::protocol(
                    ProtocolFailure::MessageTooLarge,
                    "a Live view message is longer than a channel reads",
                )));
            }
            WatchWake::Closed => return Ending::Gone,
            WatchWake::WebRtc(Ok(WebRtcEvent::Signal(signal))) => {
                if send(sink, masks, &LiveViewEngineMessage::Signal { signal })
                    .await
                    .is_err()
                {
                    return Ending::Gone;
                }
            }
            WatchWake::WebRtc(Ok(WebRtcEvent::Connected)) => {
                webrtc.mark_connected();
            }
            WatchWake::WebRtc(Err(failure)) => {
                webrtc.fall_back_to_jpeg(viewing, &failure);
            }
            WatchWake::Incoming(Some(bytes)) => {
                if let Some(answer) = received(
                    viewing,
                    &bytes,
                    person,
                    role,
                    Some((&mut webrtc, webrtc_ctx)),
                )
                .await
                    && send(sink, masks, &error_message(&answer)).await.is_err()
                {
                    return Ending::Gone;
                }
            }
        }
    }
}

/// Takes the viewer's message `bytes`: the error it is answered with, if
/// any.
async fn received(
    viewing: &mut Viewing,
    bytes: &[u8],
    person: &str,
    role: ViewerRole,
    webrtc: Option<(&mut WebRtcState, &WebRtcContext<'_>)>,
) -> Option<CallError> {
    match read(bytes) {
        Ok(LiveViewViewerMessage::Screen { screen }) => {
            viewing.set_screen(screen);
            None
        }
        Ok(LiveViewViewerMessage::Acknowledge { frame }) => {
            viewing.acknowledge(frame);
            None
        }
        Ok(LiveViewViewerMessage::Signal { signal }) => {
            if let Some((state, ctx)) = webrtc {
                state.handle_signal(viewing, signal, ctx).await;
            }
            None
        }
        Ok(LiveViewViewerMessage::Control { act }) => viewing.control(act, role).await,
        Ok(LiveViewViewerMessage::Input { input }) => {
            viewing.input(input, role).await;
            None
        }
        Ok(LiveViewViewerMessage::Pause { answer }) => viewing
            .answer_pause(answer, person.to_owned(), role)
            .await
            .err(),
        Ok(LiveViewViewerMessage::Open { .. }) => Some(CallError::protocol(
            ProtocolFailure::InvalidRequest,
            "the channel is open already",
        )),
        Ok(other) => Some(CallError::protocol(
            ProtocolFailure::MethodNotFound,
            format!(
                "this engine's Live view does not carry `{}` yet",
                kind(&other)
            ),
        )),
        Err((failure, reason)) => Some(CallError::protocol(failure, reason)),
    }
}

/// A viewer's message `bytes`, or the failure it is and why.
fn read(bytes: &[u8]) -> Result<LiveViewViewerMessage, (ProtocolFailure, String)> {
    let value: Value = serde_json::from_slice(bytes).map_err(|error| {
        (
            ProtocolFailure::ParseError,
            format!("a Live view message is no JSON: {error}"),
        )
    })?;
    serde_json::from_value(value).map_err(|error| {
        (
            ProtocolFailure::InvalidRequest,
            format!("no Live view message: {error}"),
        )
    })
}

/// `message`'s `kind`.
fn kind(message: &LiveViewViewerMessage) -> &'static str {
    match message {
        LiveViewViewerMessage::Open { .. } => "open",
        LiveViewViewerMessage::Screen { .. } => "screen",
        LiveViewViewerMessage::Acknowledge { .. } => "acknowledge",
        LiveViewViewerMessage::Signal { .. } => "signal",
        LiveViewViewerMessage::Input { .. } => "input",
        LiveViewViewerMessage::Control { .. } => "control",
        LiveViewViewerMessage::Tab { .. } => "tab",
        LiveViewViewerMessage::Dialog { .. } => "dialog",
        LiveViewViewerMessage::Files { .. } => "files",
        LiveViewViewerMessage::Clipboard { .. } => "clipboard",
        LiveViewViewerMessage::Pause { .. } => "pause",
    }
}

/// Sends `message`, masked, as one text message.
async fn send<S>(
    sink: &mut SplitSink<S, Message>,
    masks: &Masks,
    message: &LiveViewEngineMessage,
) -> Result<(), Error>
where
    S: Sink<Message, Error = Error>,
{
    let line = serde_json::to_vec(message).expect("invariant: an engine message encodes");
    let line = masks.apply_json_line(line, Scope::Returned);
    let text = String::from_utf8(line).expect("invariant: a masked message is JSON");
    sink.send(Message::text(text)).await
}

/// A viewer's frames, sent on its channel.
struct Output<'a, S>(&'a mut SplitSink<S, Message>);

impl<S> VideoOutput for Output<'_, S>
where
    S: Sink<Message, Error = Error> + Send,
{
    fn send<'a>(&'a mut self, frame: &'a Frame) -> Watching<'a, Result<(), WatchFailure>> {
        Box::pin(async move {
            self.0
                .send(Message::Text(frame.text()))
                .await
                .map_err(|_| WatchFailure::ViewerGone)
        })
    }
}

/// Ends the channel: sends `last`, masked, if any, closes, then reads and
/// drops what the viewer still sends until it closes too, for at most
/// `linger` in all.
async fn end<S>(
    sink: &mut SplitSink<S, Message>,
    stream: &mut futures_util::stream::SplitStream<S>,
    clock: Clock,
    linger: Duration,
    last: Option<(LiveViewEngineMessage, &Masks)>,
) where
    S: Stream<Item = Result<Message, Error>> + Sink<Message, Error = Error> + Unpin,
{
    let ending = async {
        if let Some((last, masks)) = last {
            let _ = send(sink, masks, &last).await;
        }
        let _ = sink.close().await;
        while let Some(Ok(_)) = stream.next().await {}
    };
    tokio::select! {
        () = ending => {}
        () = clock.sleep(linger) => {}
    }
}

/// Sleeps on `clock` until `deadline`, or for ever when there is none.
async fn sleep_until(clock: Clock, deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => clock.sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Routes a Live view channel for a Session owned by another Group member:
/// sends `Redirect` with a single-use token when the owner advertises a URL,
/// or relays frames over the peer link otherwise (ADRs 0055 and 0149).
async fn serve_remote_group_session<S>(
    channel: &Channel,
    session: &SessionId,
    screen: LiveViewScreen,
    sink: &mut SplitSink<S, Message>,
    stream: &mut futures_util::stream::SplitStream<S>,
    closing: impl Future<Output = ()>,
) where
    S: Stream<Item = Result<Message, Error>> + Sink<Message, Error = Error> + Unpin,
{
    if let Some(router) = &channel.group_router {
        match router.route_live_view(session.clone()).await {
            Ok(LiveViewRoute::Redirect { url, token, owner }) => {
                let redirect = LiveViewEngineMessage::Redirect { url, token, owner };
                end(
                    sink,
                    stream,
                    channel.clock,
                    channel.linger,
                    Some((redirect, &channel.masks)),
                )
                .await;
                return;
            }
            Ok(LiveViewRoute::Relay {
                owner,
                peer_address,
            }) => match router
                .open_live_view_relay(owner, peer_address, session.clone(), screen)
                .await
            {
                Ok(relay) => {
                    relay_websocket(relay, sink, stream, &channel.masks, closing).await;
                    return;
                }
                Err(error) if error.code() == RUN_MOVED.name => {
                    let last = error_message(&error);
                    end(
                        sink,
                        stream,
                        channel.clock,
                        channel.linger,
                        Some((last, &channel.masks)),
                    )
                    .await;
                    return;
                }
                Err(error) => {
                    tracing::warn!(
                        session = %session.0,
                        %error,
                        "failed to open remote Live view relay"
                    );
                }
            },
            Ok(LiveViewRoute::Local) => {}
            Err(error) if error.code() == RUN_MOVED.name => {
                let last = error_message(&error);
                end(
                    sink,
                    stream,
                    channel.clock,
                    channel.linger,
                    Some((last, &channel.masks)),
                )
                .await;
                return;
            }
            Err(error) => {
                tracing::warn!(
                    session = %session.0,
                    %error,
                    "failed to route remote Live view session"
                );
            }
        }
    }
    let last = refusal(NotWatched::UnknownSession, session, &channel.admission);
    end(
        sink,
        stream,
        channel.clock,
        channel.linger,
        Some((last, &channel.masks)),
    )
    .await;
}

/// Bridges a viewer WebSocket with a peer-link [`LiveViewRelay`] when the
/// owning Group member has no `daemon.advertise_url` (ADR 0055).
async fn relay_websocket<S>(
    mut relay: LiveViewRelay,
    sink: &mut SplitSink<S, Message>,
    stream: &mut futures_util::stream::SplitStream<S>,
    masks: &Masks,
    closing: impl Future<Output = ()>,
) where
    S: Stream<Item = Result<Message, Error>> + Sink<Message, Error = Error> + Unpin,
{
    tokio::pin!(closing);
    loop {
        tokio::select! {
            biased;
            () = &mut closing => {
                let last = LiveViewEngineMessage::Ended {
                    reason: LiveViewEnd::DaemonStopping,
                };
                let _ = send(sink, masks, &last).await;
                let _ = sink.close().await;
                return;
            }
            from_owner = relay.from_owner.recv() => if let Some(text) = from_owner {
                if sink.send(Message::text(text)).await.is_err() {
                    return;
                }
            } else {
                let _ = sink.close().await;
                return;
            },
            from_viewer = stream.next() => match from_viewer {
                Some(Ok(Message::Text(text))) => {
                    if relay.to_owner.send(text.to_string()).await.is_err() {
                        return;
                    }
                }
                Some(Ok(Message::Binary(bytes))) => {
                    let Ok(text) = String::from_utf8(bytes.to_vec()) else {
                        return;
                    };
                    if relay.to_owner.send(text).await.is_err() {
                        return;
                    }
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
            }
        }
    }
}

mod relayed;
pub(crate) use relayed::{RelayedChannel, serve_relayed};

/// The fuzz target's body (ADR 0067): reads `data` as a viewer's first
/// message under both a fixed Daemon token and a seeded Live view grant, and
/// as a later message; a message read must encode and read back. It panics
/// only on a bug.
pub fn fuzz_viewer_message(data: &[u8]) {
    let now = Clock::system().now();
    let mut table = GrantTable::default();
    table.seed_fuzz_grant(
        "fuzz-grant-token",
        SessionId("s1".to_owned()),
        "https://app.example".to_owned(),
        now,
    );
    let _ = open_frame(
        data,
        "fuzz-token",
        true,
        None,
        None,
        |given, session, ok| table.try_open(given, session, None, now, ok),
    );
    let _ = open_frame(
        data,
        "fuzz-token",
        false,
        Some("https://app.example"),
        None,
        |given, session, ok| table.try_open(given, session, Some("https://app.example"), now, ok),
    );
    let Ok(message) = read(data) else {
        return;
    };
    let text = serde_json::to_vec(&message).expect("invariant: a read message encodes");
    let again = read(&text).expect("invariant: a message read reads back once encoded");
    assert_eq!(kind(&again), kind(&message), "a message keeps its kind");
}
