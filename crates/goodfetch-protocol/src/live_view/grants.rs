//! Live view Audit log kinds, short-lived grants, and `session.focus_window`
//! contracts (ADRs 0031 and 0149).

use std::time::{Duration, SystemTime};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{ARRIVED_IN, LiveViewTier};
use crate::catalog::{
    Operation, OperationClass, OperationKind, Reach, SharedType, SharedTypeValue, Stability,
    schema_of,
};
use crate::daemon::DaemonToken;
use crate::milliseconds::Milliseconds;
use crate::page::session::SessionParams;
use crate::page::{PageId, SessionId};
use crate::point_in_time::PointInTime;

/// Audit log kind: a person took or forced control of a Session (ADR 0031).
pub const LIVE_VIEW_CONTROL_TAKEN: SharedTypeValue = SharedTypeValue {
    shared_type: SharedType::AuditKind,
    name: "live_view_control_taken",
    description: "A person took or forced control of a Session through the Live view or `session focus-window` (ADR 0031).",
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

/// What `session.focus_window` answers once the headful browser window is brought
/// to the front (ADR 0031, `window` tier).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionWindowFocused {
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

/// `session.focus_window`.
pub const SESSION_FOCUS_WINDOW: Operation = Operation {
    name: "session.focus_window",
    description: "Brings a headful desktop browser Session's real window to the front (the Live view `window` tier, ADR 0031) and records the takeover in the Audit log. Refused on a headless Session or a Session with no open page.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<SessionParams>,
    result: schema_of::<SessionWindowFocused>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};
