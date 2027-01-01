//! A Run's trace copy and Timeline (ADRs 0031, 0102 and 0116): `run.trace`,
//! `trace.save_as`, `trace.stream`, `run.timeline`, `trace.step_artifact`,
//! and the trace settings `trace.keep` and `trace.frame_interval`.

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

use crate::catalog::{
    Authority, Entries, Form, Operation, OperationClass, OperationKind, ProtocolVersion, Reach,
    Setting, Stability, ValueKind, schema_of,
};
use crate::connection::CallCancelledDetails;
use crate::open_value::UnknownValue;
use crate::run::{RunId, RunParams};
use crate::settings::SettingsLayer;

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// Default page size for `run.timeline`.
pub const TIMELINE_PAGE_DEFAULT: u32 = 100;

/// Maximum page size for `run.timeline`.
pub const TIMELINE_PAGE_MAX: u32 = 500;

/// Retention policy for a Run's trace (`trace.keep`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TraceKeep {
    /// Keep traces when needed for review or inspection.
    WhenNeeded,
    /// Always keep traces.
    Always,
    /// Record no trace and mark the Run `no_trace`.
    Never,
}

impl TraceKeep {
    /// Every value, in declaration order.
    pub const ALL: [Self; 3] = [Self::WhenNeeded, Self::Always, Self::Never];

    /// Its wire name in settings.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        crate::wire_name::of(&self)
    }

    /// Parses a `trace.keep` wire name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.as_str() == name)
    }
}

/// The choices of `trace.keep`.
pub const TRACE_KEEP_MODES: &[&str] = &["when_needed", "always", "never"];

fn when_needed() -> serde_json::Value {
    serde_json::Value::String("when_needed".to_owned())
}

fn is_never(value: &serde_json::Value) -> bool {
    value.as_str() == Some("never")
}

/// `trace.keep` (ADR 0031, ADR 0140).
pub const TRACE_KEEP: Setting = Setting {
    name: "trace.keep",
    description: "Controls Run trace retention (`when_needed`, `always`, `never`).",
    kind: ValueKind::Choice(TRACE_KEEP_MODES),
    default: when_needed,
    clearable: false,
    authority: Authority::Every,
    weakens: Some(is_never),
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

fn one_second() -> serde_json::Value {
    serde_json::json!(1_000_u64)
}

/// `trace.frame_interval` (ADR 0031).
pub const TRACE_FRAME_INTERVAL: Setting = Setting {
    name: "trace.frame_interval",
    description: "Interval between periodic trace frames in milliseconds (0 disables).",
    kind: ValueKind::Duration,
    default: one_second,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// Kind of step recorded on a Run's Timeline.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("open" = true), transform = crate::open_value::known_members)]
#[non_exhaustive]
pub enum TimelineKind {
    /// Browser action step.
    Action,
    /// Declared Effect step.
    Effect,
    /// Periodic visual frame.
    Frame,
    /// Network request or response.
    Network,
    /// Browser console message.
    Console,
    /// Client operation call.
    Call,
    /// Human pause step.
    HumanPause,
    /// Hook call step.
    Hook,
    /// Failed program handler.
    Handler,
    /// Failed Agent tool call.
    AgentTool,
    /// Failed Success check.
    SuccessCheck,
    /// Consent answer from a Decision provider.
    Consent,
    /// Setting changed on resume.
    SettingChanged,
    /// Lent page attach lifecycle.
    LentPage,
    /// Refused CDP command.
    RefusedCommand,
    /// Navigation during a call.
    Navigation,
    /// Unknown step kind from newer engine.
    #[serde(untagged)]
    #[schemars(skip)]
    Unknown(UnknownValue),
}

impl TimelineKind {
    /// Known kinds in declaration order.
    pub const ALL: [Self; 16] = [
        Self::Action,
        Self::Effect,
        Self::Frame,
        Self::Network,
        Self::Console,
        Self::Call,
        Self::HumanPause,
        Self::Hook,
        Self::Handler,
        Self::AgentTool,
        Self::SuccessCheck,
        Self::Consent,
        Self::SettingChanged,
        Self::LentPage,
        Self::RefusedCommand,
        Self::Navigation,
    ];

    /// Its wire name.
    #[must_use]
    pub const fn as_str(&self) -> &str {
        match self {
            Self::Action => "action",
            Self::Effect => "effect",
            Self::Frame => "frame",
            Self::Network => "network",
            Self::Console => "console",
            Self::Call => "call",
            Self::HumanPause => "human_pause",
            Self::Hook => "hook",
            Self::Handler => "handler",
            Self::AgentTool => "agent_tool",
            Self::SuccessCheck => "success_check",
            Self::Consent => "consent",
            Self::SettingChanged => "setting_changed",
            Self::LentPage => "lent_page",
            Self::RefusedCommand => "refused_command",
            Self::Navigation => "navigation",
            Self::Unknown(kind) => kind.as_str(),
        }
    }
}

/// How a Human pause on the Timeline ended (ADRs 0102 and 0113).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("open" = true), transform = crate::open_value::known_members)]
#[non_exhaustive]
pub enum TimelinePauseEnded {
    /// Its `until` condition held.
    Condition,
    /// A person answered "Done".
    Done,
    /// A person handed control back.
    HandBack,
    /// A person declined the pause.
    Declined,
    /// Its timeout expired.
    Timeout,
    /// The program cancelled its own call with `$/cancel`.
    Cancelled,
    /// Another party or a closed parent ended the call (`call_cancelled`).
    CallCancelled,
    /// Unknown ending from a newer engine.
    #[serde(untagged)]
    #[schemars(skip)]
    Unknown(UnknownValue),
}

impl TimelinePauseEnded {
    /// Known endings in declaration order.
    pub const ALL: [Self; 7] = [
        Self::Condition,
        Self::Done,
        Self::HandBack,
        Self::Declined,
        Self::Timeout,
        Self::Cancelled,
        Self::CallCancelled,
    ];

    /// Its wire name.
    #[must_use]
    pub const fn as_str(&self) -> &str {
        match self {
            Self::Condition => "condition",
            Self::Done => "done",
            Self::HandBack => "hand_back",
            Self::Declined => "declined",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::CallCancelled => "call_cancelled",
            Self::Unknown(value) => value.as_str(),
        }
    }
}

/// Exception type and message raised by a program's handler, Hook, Agent tool,
/// or Success check (ADRs 0079, 0080, 0100, 0102, 0104).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TimelineException {
    /// Program exception or error type name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub exception_type: String,
    /// Program exception or error message.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub message: String,
}

fn known_timeline_kinds<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<TimelineKind>>, D::Error> {
    let kinds = Option::<Vec<TimelineKind>>::deserialize(deserializer)?;
    let unknown = kinds.iter().flatten().find_map(|kind| match kind {
        TimelineKind::Unknown(kind) => Some(kind),
        _ => None,
    });
    match unknown {
        Some(kind) => Err(kind.refused(
            "timeline kind",
            &TimelineKind::ALL.each_ref().map(TimelineKind::as_str),
        )),
        None => Ok(kinds),
    }
}

/// Mark indicating a Run kept no trace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NoTraceMark {
    /// Constant mark (`"no_trace"`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub mark: String,
    /// Why no trace was kept.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: String,
    /// Optional trace folder path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub folder: Option<String>,
    /// Optional RFC 3339 stop time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub stopped_at: Option<String>,
}

/// Content-bound artifact handle on a Timeline step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TimelineArtifact {
    /// Artifact handle ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub handle_id: String,
    /// Artifact kind (`"frame"` or `"dom_snapshot"`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kind: String,
    /// MIME content type.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub content_type: String,
    /// Byte length.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub size: u64,
    /// SHA-256 hex digest.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub digest: String,
}

/// One step on a Run's Timeline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TimelineStep {
    /// Monotonic step position.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub step_id: u64,
    /// Step kind.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kind: TimelineKind,
    /// RFC 3339 UTC timestamp.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub timestamp: String,
    /// Optional page ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page_id: Option<String>,
    /// Optional action or event name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub name: Option<String>,
    /// Canonical catalog operation name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub operation: Option<String>,
    /// Client form in which `name` is spelled (ADR 0099).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub client_form: Option<Form>,
    /// Optional session ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub session_id: Option<String>,
    /// Optional canonical target (for example a canonical locator or crawl Label).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub target: Option<String>,
    /// Optional associated URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: Option<String>,
    /// Optional duration in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub duration_ms: Option<u64>,
    /// Optional outcome or error code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub outcome: Option<String>,
    /// True when cancelled by the program's own `$/cancel` (ADR 0080).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub cancelled: Option<bool>,
    /// Details when ended by `call_cancelled` (`by`, `closed`, `person`; ADR 0113).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub call_cancelled: Option<CallCancelledDetails>,
    /// How a Human pause ended (ADRs 0102 and 0113).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub pause_ended: Option<TimelinePauseEnded>,
    /// Program exception type and message on handler, Hook, Agent tool, or Success check failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub exception: Option<TimelineException>,
    /// Hook stage name (ADR 0104).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub stage: Option<String>,
    /// Settings layer for a setting changed on resume (ADR 0102).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub layer: Option<SettingsLayer>,
    /// Reason for a Lent page end, refused command, pause, or consent decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: Option<String>,
    /// Person or Decision provider acting on this step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub actor: Option<String>,
    /// Destination URL of a navigation beside `page_navigated_during_call` (ADR 0114).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub navigated_to: Option<String>,
    /// True when a network request bypassed the page's Fetch gate (ADR 0089).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub ungated: Option<bool>,
    /// True when a network request came from a service worker (ADR 0121).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub service_worker: Option<bool>,
    /// Optional HTTP status code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub status: Option<u16>,
    /// Optional HTTP method.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub method: Option<String>,
    /// Optional console level or tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub level: Option<String>,
    /// Optional concise text message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub message: Option<String>,
    /// Optional frame artifact handle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub frame: Option<TimelineArtifact>,
    /// Optional DOM snapshot artifact handle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub dom_snapshot: Option<TimelineArtifact>,
}

/// Parameters for `run.timeline`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunTimelineParams {
    /// Run ID to read.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Start after this step position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub after: Option<u64>,
    /// Maximum steps to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub limit: Option<u32>,
    /// Optional step kind filter.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "known_timeline_kinds"
    )]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kinds: Option<Vec<TimelineKind>>,
}

/// Result of `run.timeline`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunTimelineResult {
    /// Present when no trace kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub no_trace: Option<NoTraceMark>,
    /// Ordered Timeline steps.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub steps: Vec<TimelineStep>,
    /// Cursor for the next page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub next_after: Option<u64>,
    /// True when no steps remain.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub ended: bool,
}

/// `run.timeline`.
pub const RUN_TIMELINE: Operation = Operation {
    name: "run.timeline",
    description: "Reads paged Run trace Timeline steps.",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<RunTimelineParams>,
    result: schema_of::<RunTimelineResult>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// Parameters for `trace.step_artifact`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TraceStepArtifactParams {
    /// Run ID owning the artifact.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Step artifact handle ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub handle_id: String,
    /// Expected SHA-256 hex digest.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub digest: String,
}

/// Answer for `trace.step_artifact`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TraceStepArtifact {
    /// MIME content type.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub content_type: String,
    /// Byte length streamed.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub size: u64,
    /// SHA-256 hex digest.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub digest: String,
}

/// `trace.step_artifact`.
pub const TRACE_STEP_ARTIFACT: Operation = Operation {
    name: "trace.step_artifact",
    description: "Streams one Timeline step artifact.",
    class: OperationClass::Read,
    kind: OperationKind::Sequence,
    reach: Reach::SdkOnly,
    params: schema_of::<TraceStepArtifactParams>,
    result: schema_of::<TraceStepArtifact>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// A Run's trace copy, kept on the engine's machine (ADRs 0102 and 0116).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunTrace {
    /// The Run's ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Where it is: the trace file's path on the engine's machine.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub location: String,
    /// Its size in bytes.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub size: u64,
    /// The SHA-256 of its bytes, in lowercase hexadecimal.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub digest: String,
}

/// What `run.trace` answers: the Run's trace copy, or none when the Run keeps
/// no trace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunTraceResult {
    /// The Run's trace copy, or null when the Run keeps no trace.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub trace: Option<RunTrace>,
}

/// `run.trace`.
pub const RUN_TRACE: Operation = Operation {
    name: "run.trace",
    description: "Reads a Run's trace copy as recorded so far, or null when the Run keeps no trace (ADRs 0102 and 0116). Returns only once the copy is whole, with its size and SHA-256 digest; a write the engine cannot make fails with `file_write_failed`, side `engine`, and leaves no unfinished file. Takes no writer lock, so a view reads a Run no program holds without resuming it. A Run ID the Run index does not list fails with `run_not_found`.",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<RunParams>,
    result: schema_of::<RunTraceResult>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// What `trace.save_as` takes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TraceSaveAsParams {
    /// The Run's ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Where the trace copy is on the engine's machine, as `run.trace` answered.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub location: String,
    /// The program's path, absolute, which an Attached engine writes
    /// itself; any other engine leaves it to the SDK and sends the file's
    /// bytes instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub path: Option<String>,
}

/// What `trace.save_as` answers once the file is whole.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TraceSaved {
    /// The file's size in bytes.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub size: u64,
    /// The SHA-256 of its bytes, in lowercase hexadecimal.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub digest: String,
    /// Whether the engine wrote the program's path itself; when not, the
    /// `$/chunk` notifications before this answer carried every byte, and
    /// the SDK writes the path.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub written: bool,
}

/// `trace.save_as`.
pub const TRACE_SAVE_AS: Operation = Operation {
    name: "trace.save_as",
    description: "Saves a Run trace's file, which the engine keeps on its machine, whole or not at all (ADRs 0102 and 0116). An Attached engine given the program's path writes it through a hidden temporary file beside it, synced and renamed over it, creating missing folders and replacing a file there; any other engine writes nothing on its own machine and sends the file in `$/chunk` notifications of at most 64 KiB, one per credit granted with `$/credit`, for the SDK to write. Answers the file's size and its SHA-256 digest. Before replacement, a path that cannot be written raises `path_not_writable` and full or failing storage `file_write_failed`, leaving the path as it was; if folder synchronization fails after replacement, raises `file_write_failed` with `replaced: true` and `durability: \"uncertain\"`.",
    class: OperationClass::IdempotentWrite,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<TraceSaveAsParams>,
    result: schema_of::<TraceSaved>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// What `trace.stream` takes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TraceStreamParams {
    /// The Run's ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Where the trace copy is on the engine's machine, as `run.trace` answered.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub location: String,
}

/// What `trace.stream` answers once it sent every byte.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TraceStreamed {
    /// The file's size in bytes.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub size: u64,
    /// The SHA-256 of its bytes, in lowercase hexadecimal.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub digest: String,
}

/// `trace.stream`.
pub const TRACE_STREAM: Operation = Operation {
    name: "trace.stream",
    description: "Sends a Run trace's bytes in order, in `$/chunk` notifications of at most 64 KiB, one per credit granted with `$/credit`, and answers its size and its SHA-256 digest once every byte is sent (ADRs 0102 and 0116). Nothing is written on either machine: a program that writes the bytes itself meets its own language's file errors.",
    class: OperationClass::Read,
    kind: OperationKind::Sequence,
    reach: Reach::SdkOnly,
    params: schema_of::<TraceStreamParams>,
    result: schema_of::<TraceStreamed>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// Every entry this module defines.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[
        RUN_TRACE,
        TRACE_SAVE_AS,
        TRACE_STREAM,
        RUN_TIMELINE,
        TRACE_STEP_ARTIFACT,
    ],
    events: &[],
    handler_requests: &[],
    error_codes: &[],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[TRACE_KEEP, TRACE_FRAME_INTERVAL],
    hook_stages: &[],
    shared_type_values: &[],
};
