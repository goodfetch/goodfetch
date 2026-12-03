//! The Live view's contracts (ADRs 0031 and 0149): the channel a person
//! watches one Session through, its settings and its Error code.
//!
//! The channel is a WebSocket on a Daemon's `daemon.address`, selected by
//! its handshake's path ([`CHANNEL_PATH`]), one per viewer of a Session and
//! separate from the protocol's Connections and their events. Each text
//! message is one JSON object, tagged by its `kind`: the viewer's
//! [`LiveViewViewerMessage`], of which the first is `open`, and the
//! engine's [`LiveViewEngineMessage`]. The bundle's `live_view` holds both.
//!
//! Frames are newest-wins under acknowledgement: the engine sends a frame
//! only once the viewer acknowledged the one before, and then the newest.
//! Everything else is in the order it was sent, and nothing of it is
//! dropped. This engine answers a kind it does not carry yet with an
//! `error` naming it, and the channel goes on.
//!
//! Each field records the protocol minor that added it, as `arrived_in` in
//! its schema (ADR 0096).
//!
//! Size: one concern — the Live view channel messages, settings, control lock
//! types, short-lived grants, Audit kinds, and catalog entries belong to one
//! protocol module.

use std::time::{Duration, SystemTime};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::{
    Authority, Entries, ErrorCodeDefinition, ErrorGroup, Operation, OperationClass, OperationKind,
    ProtocolVersion, Reach, Setting, SharedType, SharedTypeValue, Stability, ValueKind, schema_of,
};
use crate::daemon::DaemonToken;
use crate::jsonrpc::ErrorObject;
use crate::milliseconds::Milliseconds;
use crate::page::session::SessionParams;
use crate::page::{PageId, SessionId};
use crate::point_in_time::PointInTime;
use crate::run::PauseOrigin;
use crate::settings::SettingLimit;

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// The path of a channel's WebSocket handshake on `daemon.address`.
pub const CHANNEL_PATH: &str = "/live-view";

fn on() -> serde_json::Value {
    serde_json::Value::Bool(true)
}

/// `live_view.enabled` (ADRs 0031 and 0049).
pub const ENABLED: Setting = Setting {
    name: "live_view.enabled",
    description: "Whether a person may watch this machine's Sessions through a Daemon: on by default. A Daemon then accepts Live view channels on the loopback WebSocket of `daemon.address`, which it opens for them where nothing else did. Off, no channel opens, the Daemon listens there for none, and nothing is captured. A running Daemon reads it again for each channel, so turning it off through that Daemon refuses new viewers at once, while a hand edit of the files, or a write through another engine, is seen at the Daemon's next read of them; a listener it did not open at its start opens only at its next start, such as `daemon restart`. Set in user configuration or an Operator policy only.",
    kind: ValueKind::Boolean,
    default: on,
    clearable: false,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// The values of `live_view.tier`.
pub const TIERS: &[&str] = &["auto", "screencast"];

fn auto() -> serde_json::Value {
    serde_json::Value::String("auto".to_owned())
}

/// `live_view.tier` (ADR 0031).
pub const TIER: Setting = Setting {
    name: "live_view.tier",
    description: "How a Live view captures its Session: `auto` (the default) takes the best tier the Session's browser offers, `screencast` for a headless one, and falls back to the next when one fails; `screencast` takes the browser's own screencast of the shown page, JPEG frames sized to the largest screen watching. Set in user configuration or an Operator policy only.",
    kind: ValueKind::Choice(TIERS),
    default: auto,
    clearable: false,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

fn ten() -> serde_json::Value {
    serde_json::json!(10)
}

/// `live_view.max_viewers` (ADR 0031).
pub const MAX_VIEWERS: Setting = Setting {
    name: "live_view.max_viewers",
    description: "How many viewers may watch one Session at once: 10. The next one's channel is refused with `live_view_viewer_limit`. Set in user configuration or an Operator policy only.",
    kind: ValueKind::CountFromOne,
    default: ten,
    clearable: false,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

fn two_minutes() -> serde_json::Value {
    serde_json::json!(2_u64 * 60 * 1000)
}

/// `live_view.control.idle_warning` (ADR 0031).
pub const CONTROL_IDLE_WARNING: Setting = Setting {
    name: "live_view.control.idle_warning",
    description: "How long a person in control of a Session may go without sending input before the Live view sends an `idle_warning`: 2 minutes. Settable at every layer.",
    kind: ValueKind::Duration,
    default: two_minutes,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

fn three_minutes() -> serde_json::Value {
    serde_json::json!(3_u64 * 60 * 1000)
}

/// `live_view.control.idle_release` (ADR 0031).
pub const CONTROL_IDLE_RELEASE: Setting = Setting {
    name: "live_view.control.idle_release",
    description: "How long a person in control of a Session may go without sending input before losing control back to `waiting`, never to `automation`: 3 minutes. Settable at every layer.",
    kind: ValueKind::Duration,
    default: three_minutes,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

fn thirty_seconds() -> serde_json::Value {
    serde_json::json!(30_u64 * 1000)
}

/// `live_view.control.request_timeout` (ADR 0031).
pub const CONTROL_REQUEST_TIMEOUT: Setting = Setting {
    name: "live_view.control.request_timeout",
    description: "How long a queued control request waits for the current holder's answer before control passes to the requester automatically: 30 seconds. Settable at every layer.",
    kind: ValueKind::Duration,
    default: thirty_seconds,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

fn one_hour() -> serde_json::Value {
    serde_json::json!(60_u64 * 60 * 1000)
}

/// `live_view.grant.max_ttl` (ADR 0031, issue 1014).
pub const GRANT_MAX_TTL: Setting = Setting {
    name: "live_view.grant.max_ttl",
    description: "Maximum lifetime of a Live view grant issued by `session.grant_live_view`: 1 hour (3,600,000 ms). Requests past this ceiling are refused. Set in user configuration or an Operator policy only.",
    kind: ValueKind::Duration,
    default: one_hour,
    clearable: false,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// One viewer more than `live_view.max_viewers`.
pub const LIVE_VIEW_VIEWER_LIMIT: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "live_view_viewer_limit",
    description: "As many viewers as `live_view.max_viewers` allows already watch the Session, so the channel opened none. `limit` names the setting, its value and the layer that set it. Open the channel again once a viewer leaves, or raise the setting.",
    group: ErrorGroup::Refused,
    retryable: true,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// What `live_view_viewer_limit` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LiveViewViewerLimitDetails {
    /// `live_view.max_viewers`, its value and its layer.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub limit: SettingLimit,
}

/// Why a Live view grant was refused (ADRs 0031, 0128 and 0149; issue 1014).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LiveViewGrantRefusalReason {
    /// The channel's `Origin` header is not in the grant's allowed origins
    /// (or an `Origin` was sent for a grant that admits none).
    Origin,
    /// The single-use grant was already used to open a channel.
    Used,
    /// The grant was revoked (by `session.revoke_live_view` or Session end).
    Revoked,
    /// The grant's TTL elapsed.
    Expired,
}

/// A Live view grant was refused: wrong `Origin`, already used, revoked or
/// expired (ADRs 0031, 0128 and 0149; issue 1014).
pub const LIVE_VIEW_GRANT_INVALID: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "live_view_grant_invalid",
    description: "The Live view grant cannot open this channel: `reason` names `origin`, `used`, `revoked` or `expired`. Mint a fresh grant for the Session and allowed origins.",
    group: ErrorGroup::Refused,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// What `live_view_grant_invalid` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LiveViewGrantInvalidDetails {
    /// Why the grant was refused (`origin`, `used`, `revoked` or `expired`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: LiveViewGrantRefusalReason,
}

/// A viewer's screen: the area its Live view fills.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LiveViewScreen {
    /// Its width, in CSS pixels.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub width: u32,
    /// Its height, in CSS pixels.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub height: u32,
    /// The device pixels of one of its CSS pixels, as the browser's
    /// `devicePixelRatio`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub device_pixel_ratio: f64,
}

/// One step of a channel's WebRTC negotiation, either way.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum LiveViewSignal {
    /// A session description that offers video.
    Offer {
        /// The description, as SDP.
        #[schemars(extend("arrived_in" = "0.1"))]
        sdp: String,
    },
    /// The session description that answers an offer.
    Answer {
        /// The description, as SDP.
        #[schemars(extend("arrived_in" = "0.1"))]
        sdp: String,
    },
    /// An ICE candidate.
    Candidate {
        /// The candidate, as its `candidate:` line.
        #[schemars(extend("arrived_in" = "0.1"))]
        candidate: String,
    },
}

/// What a pointer or a key did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LiveViewPress {
    /// It was pressed.
    Down,
    /// It was released.
    Up,
    /// The pointer moved.
    Move,
}

/// A viewer's input in the shown page, in the order it happened. A point is
/// in the shown page's CSS pixels.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "device", rename_all = "snake_case")]
pub enum LiveViewInput {
    /// The mouse or a pen.
    Pointer {
        /// What it did.
        #[schemars(extend("arrived_in" = "0.1"))]
        press: LiveViewPress,
        /// Where, from the left.
        #[schemars(extend("arrived_in" = "0.1"))]
        x: f64,
        /// Where, from the top.
        #[schemars(extend("arrived_in" = "0.1"))]
        y: f64,
        /// The button, as `MouseEvent.button`; none for a move.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        button: Option<u8>,
        /// Which of a run of clicks it is, from 1.
        #[schemars(extend("arrived_in" = "0.1"))]
        click: u32,
        /// The modifier keys held.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[schemars(extend("arrived_in" = "0.1"))]
        modifiers: Vec<LiveViewModifier>,
    },
    /// The wheel.
    Wheel {
        /// Where, from the left.
        #[schemars(extend("arrived_in" = "0.1"))]
        x: f64,
        /// Where, from the top.
        #[schemars(extend("arrived_in" = "0.1"))]
        y: f64,
        /// How far it scrolls right.
        #[schemars(extend("arrived_in" = "0.1"))]
        delta_x: f64,
        /// How far it scrolls down.
        #[schemars(extend("arrived_in" = "0.1"))]
        delta_y: f64,
    },
    /// The keyboard.
    Key {
        /// What it did: pressed or released.
        #[schemars(extend("arrived_in" = "0.1"))]
        press: LiveViewPress,
        /// The physical key, as `KeyboardEvent.code`.
        #[schemars(extend("arrived_in" = "0.1"))]
        code: String,
        /// What it types under the person's layout, as `KeyboardEvent.key`.
        #[schemars(extend("arrived_in" = "0.1"))]
        key: String,
        /// The modifier keys held.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[schemars(extend("arrived_in" = "0.1"))]
        modifiers: Vec<LiveViewModifier>,
    },
    /// An input method's composition, as it stands.
    Composition {
        /// Its text.
        #[schemars(extend("arrived_in" = "0.1"))]
        text: String,
        /// Whether it ended, which inserts the text.
        #[schemars(extend("arrived_in" = "0.1"))]
        ended: bool,
    },
    /// The touch screen.
    Touch {
        /// What the fingers did.
        #[schemars(extend("arrived_in" = "0.1"))]
        press: LiveViewPress,
        /// Where each finger still on the screen is; none once the last
        /// left.
        #[schemars(extend("arrived_in" = "0.1"))]
        points: Vec<LiveViewPoint>,
    },
}

/// A modifier key held during an input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LiveViewModifier {
    /// Alt, or Option.
    Alt,
    /// Control.
    Control,
    /// Meta: Command, or the Windows key.
    Meta,
    /// Shift.
    Shift,
}

/// One finger's place on the shown page.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LiveViewPoint {
    /// The finger, the same number while it stays on the screen.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub id: u32,
    /// Where, from the left.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub x: f64,
    /// Where, from the top.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub y: f64,
}

/// What a viewer does with the control of a Session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LiveViewControlAct {
    /// Takes control, or queues a request when another viewer holds it.
    Take,
    /// Hands control back.
    HandBack,
    /// Forces control as an operator, releasing any current holder and
    /// dropping any pending request.
    Force,
    /// Grants a pending control request (sent by the current holder).
    Grant,
    /// Denies a pending control request (sent by the current holder).
    Deny,
}

/// The value returned by a viewer's `take` control act (ADR 0079): taking
/// control returns a value, never an error, when another viewer holds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LiveViewControlOutcome {
    /// Control is held by this viewer.
    Granted,
    /// Another viewer holds control; this viewer's request is queued (or
    /// another request is already pending).
    Queued {
        /// The principal currently holding control.
        #[schemars(extend("arrived_in" = "0.1"))]
        holder: String,
        /// The principal of an already-pending request, if another viewer
        /// requested control before this one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        pending_requester: Option<String>,
    },
}

/// Why a viewer lost control of a Session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LiveViewReleaseReason {
    /// No input arrived before `live_view.control.idle_release`.
    Idle,
    /// An operator forced control.
    Forced,
    /// Control passed to a requester (granted by holder or after
    /// `live_view.control.request_timeout`).
    Granted,
    /// The Session's Human pause resolved.
    PauseResolved,
}

/// Why a requester's pending control request ended without granting control.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LiveViewControlRequestEnd {
    /// The holder denied the request.
    Denied,
    /// The request was dropped (the holder handed back, an operator forced
    /// control, or the pause resolved).
    Dropped,
}

/// A viewer's answer to a native dialog or a basic-auth prompt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "answer", rename_all = "snake_case")]
pub enum LiveViewDialogAnswer {
    /// Accepts it.
    Accept {
        /// What a `prompt` is answered with.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        text: Option<String>,
    },
    /// Dismisses it.
    Dismiss,
    /// Signs in to a basic-auth prompt.
    SignIn {
        /// The user name.
        #[schemars(extend("arrived_in" = "0.1"))]
        user_name: String,
        /// The password.
        #[schemars(extend("arrived_in" = "0.1"))]
        password: String,
    },
}

/// A file a viewer gives the page's file chooser.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LiveViewFile {
    /// Its name, with no folder.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub name: String,
    /// Its bytes, in base64.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub data: String,
}

/// An explicit clipboard transfer, never made without a person's gesture.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "transfer", rename_all = "snake_case")]
pub enum LiveViewClipboard {
    /// Pastes this text in the shown page.
    Paste {
        /// The text.
        #[schemars(extend("arrived_in" = "0.1"))]
        text: String,
    },
    /// Copies the shown page's selection out; the engine's message of this
    /// transfer answers it.
    Copy,
}

/// A viewer's answer to the Human pause the Session waits in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "answer", rename_all = "snake_case")]
pub enum LiveViewPauseAnswer {
    /// The person is done.
    Done,
    /// The person declines.
    Decline {
        /// Why, for the program.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        note: Option<String>,
    },
}

/// A message a viewer sends on its channel.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LiveViewViewerMessage {
    /// Opens the channel, as its first message: within `timeout.hello`.
    Open {
        /// The Daemon's token.
        #[schemars(extend("arrived_in" = "0.1"))]
        token: DaemonToken,
        /// The Session to watch.
        #[schemars(extend("arrived_in" = "0.1"))]
        session: SessionId,
        /// The viewer's screen.
        #[schemars(extend("arrived_in" = "0.1"))]
        screen: LiveViewScreen,
    },
    /// The viewer's screen changed.
    Screen {
        /// Its screen now.
        #[schemars(extend("arrived_in" = "0.1"))]
        screen: LiveViewScreen,
    },
    /// The viewer drew a frame and takes the next one.
    Acknowledge {
        /// The frame's number.
        #[schemars(extend("arrived_in" = "0.1"))]
        frame: u64,
    },
    /// A step of the WebRTC negotiation.
    Signal {
        /// The step.
        #[schemars(extend("arrived_in" = "0.1"))]
        signal: LiveViewSignal,
    },
    /// Input in the shown page.
    Input {
        /// The input.
        #[schemars(extend("arrived_in" = "0.1"))]
        input: LiveViewInput,
    },
    /// Takes the Session's control or hands it back.
    Control {
        /// What it does.
        #[schemars(extend("arrived_in" = "0.1"))]
        act: LiveViewControlAct,
    },
    /// Shows another tab.
    Tab {
        /// The tab's page.
        #[schemars(extend("arrived_in" = "0.1"))]
        page: PageId,
    },
    /// Answers a dialog.
    Dialog {
        /// The dialog.
        #[schemars(extend("arrived_in" = "0.1"))]
        dialog: String,
        /// The answer.
        #[schemars(extend("arrived_in" = "0.1"))]
        answer: LiveViewDialogAnswer,
    },
    /// Gives a file chooser its files; none cancels it.
    Files {
        /// The file chooser.
        #[schemars(extend("arrived_in" = "0.1"))]
        chooser: String,
        /// The files.
        #[schemars(extend("arrived_in" = "0.1"))]
        files: Vec<LiveViewFile>,
    },
    /// A clipboard transfer the person asked for.
    Clipboard {
        /// The transfer.
        #[schemars(extend("arrived_in" = "0.1"))]
        clipboard: LiveViewClipboard,
    },
    /// Answers the Human pause the Session waits in.
    Pause {
        /// The answer.
        #[schemars(extend("arrived_in" = "0.1"))]
        answer: LiveViewPauseAnswer,
    },
}

/// One tab of a Session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LiveViewTab {
    /// Its page.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page: PageId,
    /// Whether a Human pause holds this page, so the Live view offers "Done"
    /// and "Decline" and never closes it (ADR 0113).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub paused: bool,
}

/// A tier a Session is captured by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LiveViewTier {
    /// The real desktop browser window brought to the front (`session control`).
    Window,
    /// The browser's own screencast of the shown page.
    Screencast,
}

/// Who holds a Session's control.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LiveViewControl {
    /// The program.
    Automation,
    /// Nobody: the Session waits for a person.
    Waiting,
    /// This viewer.
    You,
    /// Another viewer.
    Another,
}

/// What a native dialog asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LiveViewDialogType {
    /// `alert`.
    Alert,
    /// `confirm`.
    Confirm,
    /// `prompt`.
    Prompt,
    /// Whether to leave the page.
    Beforeunload,
    /// A basic-auth prompt.
    BasicAuth,
}

/// Why a channel ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LiveViewEnd {
    /// The Session closed.
    SessionClosed,
    /// No tier could capture the Session any longer.
    CaptureLost,
    /// The Daemon is stopping.
    DaemonStopping,
    /// The channel's Live view grant expired.
    GrantExpired,
    /// The channel's Live view grant was revoked.
    GrantRevoked,
}

/// A message the engine sends on a channel.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LiveViewEngineMessage {
    /// The channel is open: the answer to `open`.
    Opened {
        /// The Session it watches.
        #[schemars(extend("arrived_in" = "0.1"))]
        session: SessionId,
        /// The tier that captures it.
        #[schemars(extend("arrived_in" = "0.1"))]
        tier: LiveViewTier,
    },
    /// The tier that captures the Session from now on, the one before having
    /// failed.
    Tier {
        /// The tier.
        #[schemars(extend("arrived_in" = "0.1"))]
        tier: LiveViewTier,
    },
    /// The newest frame, sent once the viewer acknowledged the one before.
    Frame {
        /// Its number, larger than every earlier one of the channel.
        #[schemars(extend("arrived_in" = "0.1"))]
        frame: u64,
        /// The page it shows.
        #[schemars(extend("arrived_in" = "0.1"))]
        page: PageId,
        /// The shown page's width, in its CSS pixels.
        #[schemars(extend("arrived_in" = "0.1"))]
        width: f64,
        /// The shown page's height, in its CSS pixels.
        #[schemars(extend("arrived_in" = "0.1"))]
        height: f64,
        /// The frame, a JPEG in base64.
        #[schemars(extend("arrived_in" = "0.1"))]
        data: String,
    },
    /// The Session's tabs: after `opened`, and after each change.
    Tabs {
        /// The tabs, oldest first.
        #[schemars(extend("arrived_in" = "0.1"))]
        tabs: Vec<LiveViewTab>,
        /// The page shown; none when the Session has no tab.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        shown: Option<PageId>,
    },
    /// A step of the WebRTC negotiation.
    Signal {
        /// The step.
        #[schemars(extend("arrived_in" = "0.1"))]
        signal: LiveViewSignal,
    },
    /// Who holds the Session's control: after each change.
    Control {
        /// The holder.
        #[schemars(extend("arrived_in" = "0.1"))]
        holder: LiveViewControl,
        /// The holder's principal name when `holder` is `another` or `you`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        holder_name: Option<String>,
    },
    /// The value returned for a viewer's `take` control act (`granted` or
    /// `queued`, never an error, ADR 0079).
    ControlResult {
        /// Whether control was granted or queued.
        #[schemars(extend("arrived_in" = "0.1"))]
        outcome: LiveViewControlOutcome,
    },
    /// Shown to the current holder when another viewer requests control.
    ControlRequest {
        /// The principal requesting control.
        #[schemars(extend("arrived_in" = "0.1"))]
        requester: String,
    },
    /// Sent to a pending requester when their request was denied or dropped.
    ControlRequestEnded {
        /// Why the request ended.
        #[schemars(extend("arrived_in" = "0.1"))]
        reason: LiveViewControlRequestEnd,
    },
    /// Sent to the current holder after `live_view.control.idle_warning`
    /// without input.
    IdleWarning,
    /// Sent to the former holder when they lose control.
    Released {
        /// Why control was released.
        #[schemars(extend("arrived_in" = "0.1"))]
        reason: LiveViewReleaseReason,
    },
    /// A native dialog or a basic-auth prompt opened in the shown page.
    Dialog {
        /// The dialog, which its answer names.
        #[schemars(extend("arrived_in" = "0.1"))]
        dialog: String,
        /// What it asks.
        #[schemars(extend("arrived_in" = "0.1"))]
        asks: LiveViewDialogType,
        /// Its text.
        #[schemars(extend("arrived_in" = "0.1"))]
        message: String,
    },
    /// The shown page asks for files.
    FileChooser {
        /// The file chooser, which its answer names.
        #[schemars(extend("arrived_in" = "0.1"))]
        chooser: String,
        /// Whether it takes several files.
        #[schemars(extend("arrived_in" = "0.1"))]
        multiple: bool,
    },
    /// A download of the Session, which a Client fetches by its handle.
    Download {
        /// The download's handle.
        #[schemars(extend("arrived_in" = "0.1"))]
        download: String,
        /// The file name the site gave it.
        #[schemars(extend("arrived_in" = "0.1"))]
        name: String,
    },
    /// What the viewer asked to copy out.
    Clipboard {
        /// The text.
        #[schemars(extend("arrived_in" = "0.1"))]
        text: String,
    },
    /// The Human pause the Session waits in; `pause` is absent once it ended.
    Pause {
        /// The waiting pause's ID from `needs_you.list`; absent once no pause
        /// waits on the Session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        pause: Option<String>,
        /// The paused page.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        page: Option<PageId>,
        /// Why it waits.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        reason: Option<String>,
        /// Its `until` condition, as text, when it has one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        until: Option<String>,
        /// Who raised the pause.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        raised_by: Option<PauseOrigin>,
        /// Since when it waits.
        #[serde(
            with = "crate::point_in_time::nullable",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "Option<PointInTime>", extend("arrived_in" = "0.1"))]
        since: Option<SystemTime>,
        /// When it ends unanswered, if bounded.
        #[serde(
            with = "crate::point_in_time::nullable",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "Option<PointInTime>", extend("arrived_in" = "0.1"))]
        deadline: Option<SystemTime>,
    },
    /// The Session is owned by another Group member that advertises a
    /// reachable URL (ADRs 0055 and 0149): open a Live view channel at `url`
    /// with the single-use channel `token`, then this channel ends.
    Redirect {
        /// The owning Group member's `daemon.advertise_url`.
        #[schemars(extend("arrived_in" = "0.1"))]
        url: String,
        /// The single-use channel token minted in the owning Group member's
        /// memory for this Session.
        #[schemars(extend("arrived_in" = "0.1"))]
        token: DaemonToken,
        /// The owning Group member's name.
        #[schemars(extend("arrived_in" = "0.1"))]
        owner: String,
    },
    /// A message of the viewer's that the engine refused. When it answers
    /// `open`, the channel ends.
    Error {
        /// Why, as a call's error.
        #[schemars(extend("arrived_in" = "0.1"))]
        error: ErrorObject,
    },
    /// The channel ends, as its last message.
    Ended {
        /// Why.
        #[schemars(extend("arrived_in" = "0.1"))]
        reason: LiveViewEnd,
    },
}

/// Audit log kind: a person took or forced control of a Session (ADR 0031).
pub const LIVE_VIEW_CONTROL_TAKEN: SharedTypeValue = SharedTypeValue {
    shared_type: SharedType::AuditKind,
    name: "live_view_control_taken",
    description: "A person took or forced control of a Session through the Live view or `session control` (ADR 0031).",
    arrived_in: ARRIVED_IN,
};

/// Audit log kind: a person handed back or lost control of a Session (ADR 0031).
pub const LIVE_VIEW_CONTROL_HANDED_BACK: SharedTypeValue = SharedTypeValue {
    shared_type: SharedType::AuditKind,
    name: "live_view_control_handed_back",
    description: "A person handed back or lost control of a Session in the Live view (ADR 0031).",
    arrived_in: ARRIVED_IN,
};

/// Audit log kind: a person started sending input to a controlled Session
/// (never recording keystrokes or typed text, ADRs 0031 and 0113).
pub const LIVE_VIEW_INPUT_STARTED: SharedTypeValue = SharedTypeValue {
    shared_type: SharedType::AuditKind,
    name: "live_view_input_started",
    description: "A person in control of a Session sent their first input event; keystrokes and typed text are never recorded (ADRs 0031 and 0113).",
    arrived_in: ARRIVED_IN,
};

/// Audit log kind: a person's input session on a controlled Session ended
/// (never recording keystrokes or typed text, ADRs 0031 and 0113).
pub const LIVE_VIEW_INPUT_ENDED: SharedTypeValue = SharedTypeValue {
    shared_type: SharedType::AuditKind,
    name: "live_view_input_ended",
    description: "A person's input on a controlled Session ended when control was released or the Session ended; keystrokes and typed text are never recorded (ADRs 0031 and 0113).",
    arrived_in: ARRIVED_IN,
};

/// Audit log kind: a Live view grant was issued for a Session (ADRs 0031 and
/// 0149; issue 1014). Never records the grant token.
pub const LIVE_VIEW_GRANT_ISSUED: SharedTypeValue = SharedTypeValue {
    shared_type: SharedType::AuditKind,
    name: "live_view_grant_issued",
    description: "A short-lived Live view grant was issued for a Session; the grant token is never recorded (ADRs 0031 and 0149).",
    arrived_in: ARRIVED_IN,
};

/// Audit log kind: a Live view grant opened a Live view channel (ADRs 0031 and
/// 0149; issue 1014).
pub const LIVE_VIEW_GRANT_OPENED: SharedTypeValue = SharedTypeValue {
    shared_type: SharedType::AuditKind,
    name: "live_view_grant_opened",
    description: "A viewer opened a Live view channel using a Live view grant (ADRs 0031 and 0149).",
    arrived_in: ARRIVED_IN,
};

/// Audit log kind: a Live view grant ended by revocation, Session end, expiry
/// or completion (ADRs 0031 and 0149; issue 1014).
pub const LIVE_VIEW_GRANT_REVOKED: SharedTypeValue = SharedTypeValue {
    shared_type: SharedType::AuditKind,
    name: "live_view_grant_revoked",
    description: "A Live view grant was revoked, expired, or ended with its Session (ADRs 0031 and 0149).",
    arrived_in: ARRIVED_IN,
};

/// A Live view grant's identifier (ADR 0031; issue 1014).
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub struct LiveViewGrantId(pub String);

/// What a Live view grant allows its holder to do (ADR 0031; issue 1014).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LiveViewGrantMode {
    /// Watch frames only; the engine drops every input event and refuses control.
    View,
    /// Watch and take control to act in the page; Human pauses resolve only
    /// through `until` or a Page check, never by "Done", confirmation or
    /// reconciliation.
    Control,
}

/// What `session.grant_live_view` takes (ADRs 0031 and 0149; issue 1014).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionGrantLiveViewParams {
    /// The Session the grant is scoped to.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub session_id: SessionId,
    /// Whether the grant holder may only view (`view`) or also take control
    /// (`control`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub mode: LiveViewGrantMode,
    /// How long the grant stays valid, in milliseconds; must be positive and
    /// at most `live_view.grant.max_ttl`.
    #[serde(with = "crate::milliseconds")]
    #[schemars(with = "Milliseconds", extend("arrived_in" = "0.1"))]
    pub ttl: Duration,
    /// The origins admitted on the channel WebSocket handshake's `Origin`
    /// header; an empty list admits only a viewer that sends no `Origin`.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub origins: Vec<String>,
}

/// A short-lived, single-use Live view grant returned by
/// `session.grant_live_view` (ADRs 0031 and 0149; issue 1014).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LiveViewGrant {
    /// The grant's identifier, passed to `session.revoke_live_view`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub id: LiveViewGrantId,
    /// The Session this grant opens, passed as `session` to `<goodfetch-live-view>`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub session_id: SessionId,
    /// The single-use secret token sent in the channel's `open` message.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub token: DaemonToken,
    /// The WebSocket address of the Live view channel (never carrying a token).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// When the grant expires and closes any open channel it authorized.
    #[serde(with = "crate::point_in_time")]
    #[schemars(with = "PointInTime", extend("arrived_in" = "0.1"))]
    pub expires_at: SystemTime,
}

/// What `session.revoke_live_view` takes (ADR 0031; issue 1014).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionRevokeLiveViewParams {
    /// The Session the grant was issued for.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub session_id: SessionId,
    /// The grant to revoke.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub grant_id: LiveViewGrantId,
}

/// What `session.revoke_live_view` answers (ADR 0031; issue 1014).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LiveViewGrantRevoked {
    /// The grant identifier.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub id: LiveViewGrantId,
    /// Whether an active grant was revoked; `false` when it had already ended.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub revoked: bool,
}

/// `session.grant_live_view`.
pub const SESSION_GRANT_LIVE_VIEW: Operation = Operation {
    name: "session.grant_live_view",
    description: "Issues a short-lived, single-use Live view grant scoped to one Session and its allowed origins (ADRs 0031 and 0149). View-only is enforced by the engine; a control grant resolves a Human pause only through `until` or a Page check, never by \"Done\", confirmation or reconciliation. Refused past `live_view.grant.max_ttl`, and kept off MCP, Framework adapters, Integrations, skills and Code mode.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<SessionGrantLiveViewParams>,
    result: schema_of::<LiveViewGrant>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `session.revoke_live_view`.
pub const SESSION_REVOKE_LIVE_VIEW: Operation = Operation {
    name: "session.revoke_live_view",
    description: "Revokes a Live view grant issued for a Session, closing its open channel if one is active (ADR 0031). Idempotent when the grant has already ended, and kept off MCP, Framework adapters, Integrations, skills and Code mode.",
    class: OperationClass::IdempotentWrite,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<SessionRevokeLiveViewParams>,
    result: schema_of::<LiveViewGrantRevoked>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// What `session.control` answers once the headful browser window is brought
/// to the front (ADR 0031, `window` tier).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionControlled {
    /// The Session whose window was brought to the front.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub session_id: SessionId,
    /// The tab brought to the front.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page_id: PageId,
    /// The Live view tier used (`window`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub tier: LiveViewTier,
}

/// `session.control`.
pub const SESSION_CONTROL: Operation = Operation {
    name: "session.control",
    description: "Brings a headful desktop browser Session's real window to the front (the Live view `window` tier, ADR 0031) and records the takeover in the Audit log. Refused on a headless Session or a Session with no open page.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<SessionParams>,
    result: schema_of::<SessionControlled>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// The Live view's entries.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[
        SESSION_CONTROL,
        SESSION_GRANT_LIVE_VIEW,
        SESSION_REVOKE_LIVE_VIEW,
    ],
    events: &[],
    handler_requests: &[],
    error_codes: &[LIVE_VIEW_VIEWER_LIMIT, LIVE_VIEW_GRANT_INVALID],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[
        ENABLED,
        TIER,
        MAX_VIEWERS,
        CONTROL_IDLE_WARNING,
        CONTROL_IDLE_RELEASE,
        CONTROL_REQUEST_TIMEOUT,
        GRANT_MAX_TTL,
    ],
    hook_stages: &[],
    shared_type_values: &[
        LIVE_VIEW_CONTROL_TAKEN,
        LIVE_VIEW_CONTROL_HANDED_BACK,
        LIVE_VIEW_INPUT_STARTED,
        LIVE_VIEW_INPUT_ENDED,
        LIVE_VIEW_GRANT_ISSUED,
        LIVE_VIEW_GRANT_OPENED,
        LIVE_VIEW_GRANT_REVOKED,
    ],
};
