//! A Run's trace copy and Timeline (ADRs 0031, 0102, 0116 and 0122): `run.trace`,
//! `trace.save_as`, `trace.stream`, `run.timeline`, `trace.step_artifact`,
//! and the trace settings `trace.keep`, `trace.max_size`, and `trace.frame_interval`.

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

use crate::catalog::{
    Authority, Entries, Operation, OperationClass, OperationKind, ProtocolVersion, Reach, Setting,
    Stability, ValueKind, schema_of,
};
use crate::open_value::UnknownValue;
use crate::run::{RunId, RunParams};

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// Current format version of the registered `run-trace` archive contract
/// (ADRs 0031, 0066 and 0102).
pub const RUN_TRACE_FORMAT_VERSION: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// Capture-time masking status of a registered `run-trace` archive
/// (ADRs 0014, 0016, 0031 and 0092).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TraceMaskingStatus {
    /// Every diagnostic entry, DOM snapshot, and artifact in this trace was
    /// masked at capture time under `Scope::KeptOutput` (`security.redaction = true`).
    CaptureMasked,
    /// Raw retention (`security.redaction = false`) was active when recorded;
    /// this representation is not proven masked for post-restart delivery.
    UnmaskedRaw,
}

impl TraceMaskingStatus {
    /// Wire name of this masking status.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CaptureMasked => "capture_masked",
            Self::UnmaskedRaw => "unmasked_raw",
        }
    }
}

/// Durable masking provenance carried by a registered `run-trace` manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TraceMasking {
    /// Capture-time masking status of the recorded diagnostic trace.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub status: TraceMaskingStatus,
    /// Whether `security.redaction` was enabled for the Run.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub redaction_enabled: bool,
    /// Lowercase SHA-256 hex digest of the canonical sorted `(path, sha256, size)`
    /// member mapping attested as masked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub mapping_digest: Option<String>,
}

/// One Timeline segment listed in a registered `run-trace` manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TraceSegmentEntry {
    /// 1-based monotonic segment number.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub segment_id: u64,
    /// Archive-relative POSIX path (`segment-000001.jsonl`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub file: String,
    /// First Timeline sequence number in this segment.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub first_seq: u64,
    /// Last Timeline sequence number in this segment.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub last_seq: u64,
    /// Number of records in this segment.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub entry_count: u64,
    /// Exact byte length of this segment file.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub bytes: u64,
    /// Lowercase SHA-256 hex digest of the segment file bytes.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub digest: String,
    /// Whether this segment contains visual frame steps or frame artifacts.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub has_frames: bool,
}

/// One member file inside a registered `run-trace` archive (excluding `manifest.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TraceArchiveFile {
    /// Archive-relative POSIX path (for example `segment-000001.jsonl` or `trace.har`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub path: String,
    /// Exact byte length of the member file.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub size: u64,
    /// Lowercase SHA-256 hex digest of the member bytes.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub digest: String,
}

/// Registered `run-trace` contract format manifest (`manifest.json`, ADRs 0031,
/// 0066 and 0102): packaged inside every Run trace archive `run.trace` writes
/// and read before any step or artifact bytes are delivered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunTraceManifest {
    /// The `run-trace` format version this archive was written in.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub format_version: ProtocolVersion,
    /// The Run's ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Capture-time masking provenance and verified member-mapping digest.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub masking: TraceMasking,
    /// Whether the Run had ended when this trace archive was captured.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub ended: bool,
    /// Whether this archive carries only required Plan evidence (`plan.json`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub plan_only: bool,
    /// Ordered Timeline segments included in this archive.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub segments: Vec<TraceSegmentEntry>,
    /// Every archive member file (excluding `manifest.json`), sorted by path.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub files: Vec<TraceArchiveFile>,
    /// Declared missing or degraded Timeline ranges for this trace.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub gaps: Vec<TraceGap>,
    /// Optional `no_trace` stop mark (for example `storage_critical` or `write_failed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub no_trace: Option<NoTraceMark>,
    /// Archive-relative path to the synthesized HAR 1.2 log (`trace.har`), when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub har_file: Option<String>,
    /// Archive-relative path to the request log (`requests.jsonl`), when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub requests_file: Option<String>,
}

impl RunTraceManifest {
    /// Reads `format_version` from raw `manifest.json` bytes before full
    /// deserialization so a reader refuses newer or incompatible versions with
    /// `format_version_unsupported` even when a newer version adds fields
    /// (ADRs 0030 and 0066).
    ///
    /// # Errors
    ///
    /// Returns a JSON decoding error when `bytes` is malformed or lacks a valid
    /// `format_version`.
    pub fn version_of(bytes: &[u8]) -> Result<ProtocolVersion, serde_json::Error> {
        #[derive(Deserialize)]
        struct Header {
            format_version: ProtocolVersion,
        }
        serde_json::from_slice::<Header>(bytes).map(|header| header.format_version)
    }
}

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

/// Default maximum total diagnostic Run trace bytes per Run (`trace.max_size`, 1 GiB).
pub const DEFAULT_TRACE_MAX_SIZE: u64 = 1_073_741_824;

fn one_gib() -> serde_json::Value {
    serde_json::json!(DEFAULT_TRACE_MAX_SIZE)
}

/// `trace.max_size` (ADR 0031, ADR 0140).
pub const TRACE_MAX_SIZE: Setting = Setting {
    name: "trace.max_size",
    description: "Maximum total bytes of diagnostic Run trace data retained per Run across segments, logs, and trace copies (default 1 GiB). Evicts oldest frames first, then oldest diagnostic segments, marking every gap at segment boundaries.",
    kind: ValueKind::Count,
    default: one_gib,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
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
    /// Unknown step kind from newer engine.
    #[serde(untagged)]
    #[schemars(skip)]
    Unknown(UnknownValue),
}

impl TimelineKind {
    /// Known kinds in declaration order.
    pub const ALL: [Self; 5] = [
        Self::Action,
        Self::Effect,
        Self::Frame,
        Self::Network,
        Self::Console,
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
            Self::Unknown(kind) => kind.as_str(),
        }
    }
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

/// Why a Timeline range is missing or degraded (ADRs 0031 and 0122).
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("open" = true), transform = crate::open_value::known_members)]
#[non_exhaustive]
pub enum TraceGapReason {
    /// Oldest frames were evicted under `trace.max_size` while non-frame steps stayed.
    FramesEvicted,
    /// Oldest diagnostic segments were evicted because non-video data alone exceeded `trace.max_size`.
    SegmentsEvicted,
    /// One diagnostic entry or artifact exceeded the cap and was truncated or omitted.
    OversizedEntry,
    /// Visual frames stopped at the `low` storage level while snapshots and network continued.
    LowStorage,
    /// Diagnostic tracing stopped at the `critical` storage level.
    CriticalStorage,
    /// Diagnostic tracing stopped after a storage write failure.
    WriteFailed,
    /// Unknown gap reason from a newer engine.
    #[serde(untagged)]
    #[schemars(skip)]
    Unknown(UnknownValue),
}

impl TraceGapReason {
    /// Known reasons in declaration order.
    pub const ALL: [Self; 6] = [
        Self::FramesEvicted,
        Self::SegmentsEvicted,
        Self::OversizedEntry,
        Self::LowStorage,
        Self::CriticalStorage,
        Self::WriteFailed,
    ];

    /// Its wire name.
    #[must_use]
    pub const fn as_str(&self) -> &str {
        match self {
            Self::FramesEvicted => "frames_evicted",
            Self::SegmentsEvicted => "segments_evicted",
            Self::OversizedEntry => "oversized_entry",
            Self::LowStorage => "low_storage",
            Self::CriticalStorage => "critical_storage",
            Self::WriteFailed => "write_failed",
            Self::Unknown(reason) => reason.as_str(),
        }
    }

    /// Parses a wire name into a [`TraceGapReason`], preserving unknown values.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw {
            "frames_evicted" => Self::FramesEvicted,
            "segments_evicted" => Self::SegmentsEvicted,
            "oversized_entry" => Self::OversizedEntry,
            "low_storage" => Self::LowStorage,
            "critical_storage" => Self::CriticalStorage,
            "write_failed" => Self::WriteFailed,
            other => serde_json::from_value(serde_json::Value::String(other.to_owned()))
                .unwrap_or(Self::SegmentsEvicted),
        }
    }
}

/// Missing or degraded Timeline range recorded at segment eviction, oversized
/// entry bounding, storage pressure, or diagnostic write failure (ADRs 0031 and 0122).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TraceGap {
    /// Inclusive first missing or affected Timeline sequence position.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub from_seq: u64,
    /// Inclusive last missing or affected Timeline sequence position.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub to_seq: u64,
    /// Why this range is missing or degraded.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: TraceGapReason,
    /// Optional count of dropped frames or entries in this gap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub dropped_entries: Option<u64>,
    /// Optional count of diagnostic bytes reclaimed or omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub evicted_bytes: Option<u64>,
    /// Optional RFC 3339 UTC timestamp when this gap was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub recorded_at: Option<String>,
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
    /// Missing or degraded ranges (cap eviction, oversized entry, storage pressure, write failure).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub gaps: Vec<TraceGap>,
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
    settings: &[TRACE_KEEP, TRACE_MAX_SIZE, TRACE_FRAME_INTERVAL],
    hook_stages: &[],
    shared_type_values: &[],
};
