//! Attended Sessions (ADR 0151): turn-taking between a person and the
//! program's Automation calls on one Session, through the Session's single
//! Control lock.
//!
//! `session.attended.enabled` enables turn-taking for a Session (off by default,
//! zero-cost off state per ADR 0138). While control is held by a person,
//! `session.take_control` and `session.hand_back` drive the Control lock from
//! the SDKs (`Reach::SdkOnly`, never offered on agent surfaces), and
//! `session.control` reads or follows the Session's turn state (redacting
//! person identities for callers acting for a model).

use std::time::SystemTime;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::session::SessionParams;
use super::{ARRIVED_IN, SessionId};
use crate::catalog::{
    Authority, Entries, ErrorCodeDefinition, ErrorGroup, Event, EventClass, Operation,
    OperationClass, OperationKind, Reach, Setting, Stability, ValueKind, schema_of,
};
use crate::open_value::UnknownValue;
use crate::point_in_time::PointInTime;

fn off() -> Value {
    Value::Bool(false)
}

fn one_hour() -> Value {
    Value::from(3_600_000_u64)
}

/// `session.attended.enabled` (ADR 0151).
pub const SESSION_ATTENDED: Setting = Setting {
    name: "session.attended.enabled",
    description: "Whether this Session is an Attended Session, where a person and the program's Automation calls take turns through the Session's Control lock (ADR 0151): off by default, with zero overhead when off. Fixed when the Session opens and unchanging across a resume; refused with `setting_not_applicable` on a crawl's Session pool. Settable at every layer.",
    kind: ValueKind::Boolean,
    default: off,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `session.attended.unwatched_stop` (ADR 0151).
pub const SESSION_ATTENDED_UNWATCHED_STOP: Setting = Setting {
    name: "session.attended.unwatched_stop",
    description: "How long a Run holding an Attended Session with no handler in the program stays live on a Daemon after its Connection drops with nobody watching and nobody holding control before it checkpoints and stops at a safe point as `run.pause` does, resumable (ADR 0151): 1 hour by default, `null` to never stop unwatched. Settable at every layer.",
    kind: ValueKind::Duration,
    default: one_hour,
    clearable: true,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// Who is currently acting on an Attended Session (ADRs 0079 and 0151).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("open" = true), transform = crate::open_value::known_members)]
#[non_exhaustive]
pub enum SessionActing {
    /// Nobody holds control and no Automation call is running.
    Waiting,
    /// A person holds the Session's Control lock.
    Person,
    /// One or more Automation calls are running.
    Automation,
    /// A value a newer engine names that this reader does not know, kept as
    /// received.
    #[serde(untagged)]
    #[schemars(skip)]
    Unknown(UnknownValue),
}

impl SessionActing {
    /// Its name on the wire.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Unknown(value) => value.as_str(),
            known => crate::wire_name::of(known),
        }
    }
}

/// Why a person lost control of an Attended Session without handing back
/// (ADR 0151).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ControlReleasedReason {
    /// No input arrived before `live_view.control.idle_release`.
    Idle,
    /// The holder's Live view channel or Connection dropped.
    Lost,
}

/// What `session.control` takes: the Session and an optional position to wait
/// after (ADRs 0102 and 0151).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionControlParams {
    /// The Session.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub session_id: SessionId,
    /// The position of the value the reader last read: the answer is the
    /// latest value after it, once one comes. Absent, the current state at
    /// once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub after: Option<u64>,
}

/// The turn and Control lock state of an Attended Session (ADR 0151): what
/// `session.control` answers and the `session.control` telemetry event carries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionControlState {
    /// The Session.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub session_id: SessionId,
    /// Its place among the Session's control states, which only goes up:
    /// `session.control`'s `after` takes it.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub position: u64,
    /// Who is acting now (`waiting`, `person`, or `automation`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub acting: SessionActing,
    /// The principal holding control when `acting` is `person`; omitted for
    /// callers acting for a model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub holder: Option<String>,
    /// When the current holder took control; absent when nobody holds it.
    #[serde(
        with = "crate::point_in_time::nullable",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<PointInTime>", extend("arrived_in" = "0.1"))]
    pub since: Option<SystemTime>,
    /// The principal of a pending control request, if any; omitted for callers
    /// acting for a model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub pending_request: Option<String>,
    /// How many Automation calls are currently stopping at their next safe
    /// point.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub stopping: u64,
    /// How many Human pauses are currently waiting on pages of this Session.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub pauses: u64,
    /// Principals currently watching the Session through Live view; empty for
    /// callers acting for a model.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub watchers: Vec<String>,
    /// Whether this is the sequence's last value: the Session closed, so no
    /// newer state will follow.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub last: bool,
}

/// What `session.take_control` answers (ADRs 0079 and 0151): taking control
/// returns a value rather than an error when another Connection holds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TakeControlOutcome {
    /// Control is held by this Connection.
    Granted,
    /// Another Connection holds control; this request is queued.
    Queued {
        /// The principal currently holding control.
        #[schemars(extend("arrived_in" = "0.1"))]
        holder: String,
    },
}

/// What `session.hand_back` answers once control is released.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionHandedBack {}

/// What `session_control_held` details (ADR 0151).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionControlHeldDetails {
    /// The principal holding control; omitted when the caller acts for a model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub holder: Option<String>,
    /// The setting governing Automation calls while control is held
    /// (`session.attended.enabled`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub setting: String,
    /// Why a waited call was released without running (`idle` or `lost`);
    /// absent when refused immediately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub released: Option<ControlReleasedReason>,
}

/// An Automation call was refused because a person holds the Session's Control
/// lock (ADR 0151).
pub const SESSION_CONTROL_HELD: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "session_control_held",
    description: "A person holds the Attended Session's Control lock, so the Automation call did not run (ADR 0151). The details name `setting` (`session.attended.enabled`), the current `holder` when the caller does not act for a model, and `released` (`idle` or `lost`) when a waited call ended without an explicit hand-back. Wait for control to be handed back and retry.",
    group: ErrorGroup::Refused,
    retryable: true,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// `session.control` telemetry event (ADR 0151).
pub const SESSION_CONTROL_EVENT: Event = Event {
    name: "session.control",
    description: "An Attended Session's turn or Control lock state changed. Telemetry: a newer value of the same Session replaces an unsent one.",
    class: EventClass::Telemetry,
    payload: schema_of::<SessionControlState>,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `session.control` operation (ADRs 0102 and 0151).
pub const SESSION_CONTROL: Operation = Operation {
    name: "session.control",
    description: "Reads an Attended Session's turn and Control lock state (ADR 0151). Without `after`, it answers at once; given `after`, the position of the value the reader last read, it waits for a change and answers the latest value, coalescing intermediate values. The value whose `last` is true ends the sequence when the Session closes. Callers acting for a model see `acting` without person identities. Refused with `setting_not_applicable` on a Session without `session.attended.enabled`.",
    class: OperationClass::Read,
    kind: OperationKind::Followed,
    reach: Reach::AllSurfaces,
    params: schema_of::<SessionControlParams>,
    result: schema_of::<SessionControlState>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `session.take_control` operation (ADR 0151).
pub const SESSION_TAKE_CONTROL: Operation = Operation {
    name: "session.take_control",
    description: "Takes the Control lock of an Attended Session for this Connection (ADR 0151). Answers `granted` when free or already held by this Connection, and `queued` naming the current holder when another Connection holds control. Kept off MCP, Framework adapters, Integrations, skills and Code mode; refused with `permission_denied` for callers acting for a model and with `setting_not_applicable` when `session.attended.enabled` is off.",
    class: OperationClass::IdempotentWrite,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<SessionParams>,
    result: schema_of::<TakeControlOutcome>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `session.hand_back` operation (ADR 0151).
pub const SESSION_HAND_BACK: Operation = Operation {
    name: "session.hand_back",
    description: "Hands back the Control lock of an Attended Session held by this Connection, returning the Session to `waiting` (ADR 0151). Fails with `permission_denied` if this Connection does not hold control or acts for a model, and with `setting_not_applicable` when `session.attended.enabled` is off. Kept off MCP, Framework adapters, Integrations, skills and Code mode.",
    class: OperationClass::IdempotentWrite,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<SessionParams>,
    result: schema_of::<SessionHandedBack>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// Attended Session entries.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[SESSION_CONTROL, SESSION_TAKE_CONTROL, SESSION_HAND_BACK],
    events: &[SESSION_CONTROL_EVENT],
    handler_requests: &[],
    error_codes: &[SESSION_CONTROL_HELD],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[SESSION_ATTENDED, SESSION_ATTENDED_UNWATCHED_STOP],
    hook_stages: &[],
    shared_type_values: &[],
};
