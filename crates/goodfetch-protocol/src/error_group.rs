//! Failure grouping across Runs (`error_group.list`, ADR 0037 / RT-16, #1059,
//! #4761): groups failed calls (and Foxhound crawl request outcomes, #1238) by
//! Error code, canonical operation, canonical target, and normalized page
//! address pattern, carrying each group's count, first and last Run, newest
//! available authorized example with verified frame and DOM snapshot handles,
//! and an explicit availability reason when the newest occurrence's example is
//! unavailable or unauthorized.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::{
    Entries, Operation, OperationClass, OperationKind, ProtocolVersion, Reach, Stability, schema_of,
};
use crate::open_value::UnknownValue;
use crate::run::{RunId, RunListParams};
use crate::run_trace::{TimelineArtifact, TimelineException};

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// Maximum number of Runs scanned per `error_group.list` call (#1059).
pub const ERROR_GROUP_RUN_CAP: u32 = 1_000;

/// Why a failure group's newest occurrence example (or its frame / DOM
/// snapshot artifacts) is available, fell back, or absent (#1059, #4761).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("open" = true), transform = crate::open_value::known_members)]
#[non_exhaustive]
pub enum ErrorGroupAvailabilityReason {
    /// The newest occurrence is authorized and its verified artifacts are served.
    Available,
    /// The newest occurrence's Run kept no trace (`trace.keep: never` or
    /// `no_trace`).
    NoTrace,
    /// The newest occurrence's trace segment or artifacts were evicted by
    /// retention or the trace size cap.
    RetentionEvicted,
    /// The newest occurrence's Run or trace expired, went missing, or was
    /// erased.
    Expired,
    /// The caller is not authorized to read the newest occurrence's trace
    /// artifacts.
    Unauthorized,
    /// The newest occurrence's stored trace artifact failed SHA-256 digest
    /// verification.
    Unverifiable,
    /// The newest occurrence is authorized and readable on the Timeline, but
    /// captured neither a frame nor a DOM snapshot.
    NotCaptured,
    /// Unknown availability reason from a newer engine.
    #[serde(untagged)]
    #[schemars(skip)]
    Unknown(UnknownValue),
}

impl ErrorGroupAvailabilityReason {
    /// Known availability reasons in declaration order.
    pub const ALL: [Self; 7] = [
        Self::Available,
        Self::NoTrace,
        Self::RetentionEvicted,
        Self::Expired,
        Self::Unauthorized,
        Self::Unverifiable,
        Self::NotCaptured,
    ];

    /// Its wire name.
    #[must_use]
    pub const fn as_str(&self) -> &str {
        match self {
            Self::Available => "available",
            Self::NoTrace => "no_trace",
            Self::RetentionEvicted => "retention_evicted",
            Self::Expired => "expired",
            Self::Unauthorized => "unauthorized",
            Self::Unverifiable => "unverifiable",
            Self::NotCaptured => "not_captured",
            Self::Unknown(value) => value.as_str(),
        }
    }
}

/// Representative authorized example step for one failure group, pointing
/// directly to a Timeline position readable via `run.timeline`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ErrorGroupExample {
    /// Run ID containing the representative step.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Monotonic Timeline step position readable with
    /// `run.timeline({ run_id, after: step_id - 1, limit: 1 })`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub step_id: u64,
    /// RFC 3339 UTC timestamp of the representative step.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub timestamp: String,
    /// Page URL observed on this authorized example, if recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: Option<String>,
    /// Concise error message recorded on this authorized example.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub message: Option<String>,
    /// Program exception type and message if a handler, Hook, Agent tool, or
    /// Success check failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub exception: Option<TimelineException>,
    /// Verified visual frame artifact handle, if available and authorized.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub frame: Option<TimelineArtifact>,
    /// Verified DOM snapshot artifact handle, if available and authorized.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub dom_snapshot: Option<TimelineArtifact>,
}

/// One failure group aggregated across the Runs selected in a page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ErrorGroup {
    /// Canonical Error code shared by every failure in this group.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub error_code: String,
    /// Canonical catalog operation name (never a Client spelling).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub operation: String,
    /// Canonical target (for example a canonical locator or a crawl Label).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub target: Option<String>,
    /// Normalized page address pattern (`scheme://host/path`, query/fragment
    /// and userinfo stripped, numeric/hex/UUID path segments collapsed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url_pattern: Option<String>,
    /// Number of matching failure occurrences across the scanned Runs.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub count: u64,
    /// Run ID of the earliest matching failure occurrence.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub first_run: RunId,
    /// Run ID of the newest matching failure occurrence.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub last_run: RunId,
    /// RFC 3339 UTC timestamp of the earliest matching failure occurrence.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub first_seen: String,
    /// RFC 3339 UTC timestamp of the newest matching failure occurrence.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub last_seen: String,
    /// Newest available authorized example step and verified artifact handles,
    /// or `None` (with zero hidden data) when no authorized example is
    /// available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub example: Option<ErrorGroupExample>,
    /// Explicit availability reason for the newest occurrence's example.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub availability_reason: ErrorGroupAvailabilityReason,
}

/// Parameters for `error_group.list`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ErrorGroupListParams {
    /// Run index filter selecting which Runs to scan (at most 1,000 per call).
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub runs: RunListParams,
    /// Opaque Run cursor from a prior page's `next_after`; resumes strictly
    /// after that Run in the selected order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub after: Option<String>,
}

/// Result of `error_group.list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ErrorGroupListResult {
    /// Failure groups ordered by descending count, then descending `last_seen`,
    /// then key order.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub groups: Vec<ErrorGroup>,
    /// Number of Runs scanned in this page (at most [`ERROR_GROUP_RUN_CAP`]).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub runs_scanned: u32,
    /// Cursor to pass as `after` for the next page of Runs, when more remain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub next_after: Option<String>,
    /// True when no further Runs remain to scan for `runs`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub ended: bool,
}

/// `error_group.list`.
pub const ERROR_GROUP_LIST: Operation = Operation {
    name: "error_group.list",
    description: "Groups failed calls across Runs selected by `runs` (at most 1,000 Runs per call, paged by `after`) by Error code, canonical operation, canonical target, and normalized page address pattern (ADR 0037 / RT-16). Each group carries its count, first and last Run, newest available authorized example step readable on `run.timeline`, verified visual frame and DOM snapshot handles, and an explicit availability reason with zero hidden data when the newest occurrence's example is unavailable, retention-evicted, expired, `no_trace`, unverifiable, or unauthorized.",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<ErrorGroupListParams>,
    result: schema_of::<ErrorGroupListResult>,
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
    operations: &[ERROR_GROUP_LIST],
    events: &[],
    handler_requests: &[],
    error_codes: &[],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[],
    hook_stages: &[],
    shared_type_values: &[],
};
