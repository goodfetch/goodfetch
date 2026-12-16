//! Indexed batch execution (`batch.start`, `batch.append`, `batch.deliver`,
//! `batch.snapshot`, `batch.retry`, spec #4753, #4819, #4820): runs a batch of
//! inputs with distinct typed identities (`InputPosition`, `CrawlRequestId`,
//! `DatasetSequence`, `DeliveryCursor`), proven Frontier duplicate correlation,
//! delivery-order streaming, and pinned position-ordered snapshots. Foxhound's
//! own.

use std::collections::BTreeMap;
use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::catalog::{
    Entries, ErrorCodeDefinition, ErrorGroup, Operation, OperationClass, OperationKind,
    ProtocolVersion, Reach, Stability, schema_of,
};
use crate::foxhound::crawl::{CrawlExtraction, LabelDeclaration};
use crate::foxhound::dataset::DatasetDeclaration;
use crate::foxhound::frontier::{HttpBody, HttpMethod, NotAddedReason};
use crate::foxhound::hook::CrawlHookDeclaration;
use crate::foxhound::outcomes::CrawlRequestOutcome;
use crate::run::{RUN_ID_PATTERN, Recording, RunId, RunLimit, Tags};
use crate::settings::ProjectSettings;

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// Default page limit for `batch.deliver` and `batch.snapshot`.
pub const BATCH_DEFAULT_PAGE_LIMIT: u32 = 256;

/// Maximum page limit for `batch.deliver` and `batch.snapshot`.
pub const BATCH_MAX_PAGE_LIMIT: u32 = 1024;

/// Default serialized byte cap per page for `batch.deliver` and `batch.snapshot`.
pub const BATCH_DEFAULT_MAX_BYTES: u64 = 1_048_576;

/// Maximum inputs accepted in one `batch.append` call.
pub const BATCH_APPEND_MAX_INPUTS: usize = 1024;

/// Maximum serialized bytes accepted in one `batch.append` call.
pub const BATCH_APPEND_MAX_BYTES: usize = 4 * 1024 * 1024;

/// `cursor_invalid`: a delivery cursor is malformed, belongs to another Run,
/// or no longer matches the Run's committed delivery history.
pub const CURSOR_INVALID: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "cursor_invalid",
    description: "The delivery cursor is malformed, belongs to a different Run, or no longer matches the Run's committed delivery history (for example after a Checkpoint rollback replaced a committed delivery).",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// Details carried by `cursor_invalid`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CursorInvalidDetails {
    /// The Run whose delivery history rejected the cursor.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Why the cursor was rejected.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: String,
}

/// Zero-based immutable slot assigned to each accepted input in a batch.
/// Explicit retries update a position's latest outcome without creating a new
/// position.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(transparent)]
pub struct InputPosition(pub u64);

impl InputPosition {
    /// Returns the numeric zero-based input position.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl From<u64> for InputPosition {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl fmt::Display for InputPosition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Frontier work-item identifier, distinct from [`InputPosition`]: multiple
/// duplicate input positions may correlate to one proven crawl request ID.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct CrawlRequestId(pub String);

impl CrawlRequestId {
    /// Returns the crawl request ID as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for CrawlRequestId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for CrawlRequestId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl fmt::Display for CrawlRequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Per-Dataset committed Record sequence number (0, 1, or many per position).
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(transparent)]
pub struct DatasetSequence(pub u64);

impl DatasetSequence {
    /// Returns the numeric Record sequence number.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl From<u64> for DatasetSequence {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl fmt::Display for DatasetSequence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Opaque delivery-order continuity cursor bound to a Run's committed delivery
/// sequence and history chain digest (invariant across clean writer-epoch moves,
/// invalidated by Checkpoint rollback replacing committed history).
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct DeliveryCursor(pub String);

impl DeliveryCursor {
    /// Returns the opaque cursor string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for DeliveryCursor {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for DeliveryCursor {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl fmt::Display for DeliveryCursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Reference to one committed Record kept in a Dataset (never embeds deleted
/// payloads in continuity evidence).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DatasetRecordRef {
    /// Dataset name holding the committed Record.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub dataset: String,
    /// Sequence number of the committed Record within `dataset`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sequence: DatasetSequence,
}

fn is_zero_i64(value: &i64) -> bool {
    *value == 0
}

/// One input in a batch envelope or append call. Even invalid URLs, refused
/// inputs, and duplicates receive an immutable [`InputPosition`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchInput {
    /// Input URL as submitted.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// Optional Label; defaults to `page` in code-free batches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub label: Option<String>,
    /// Optional Payload checked against the Label's schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub payload: Option<Value>,
    /// Request priority within its domain.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub priority: i64,
    /// Place this request ahead of pending requests for its domain.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub forefront: bool,
    /// HTTP method; defaults to `GET`.
    #[serde(default, skip_serializing_if = "HttpMethod::is_get")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub method: HttpMethod,
    /// Extra request headers.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub headers: BTreeMap<String, String>,
    /// Optional request body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub body: Option<HttpBody>,
    /// Optional Frontier identity key overriding URL-derived deduplication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub key: Option<String>,
}

impl BatchInput {
    /// Creates a plain GET batch input for `url`.
    #[must_use]
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            label: None,
            payload: None,
            priority: 0,
            forefront: false,
            method: HttpMethod::default(),
            headers: BTreeMap::new(),
            body: None,
            key: None,
        }
    }
}

/// Frontier admission-identity evidence proving why one input position
/// correlates with an earlier crawl request (never URL-only joins).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AdmissionIdentityProof {
    /// Canonical Frontier identity key matched during admission.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub matched_identity: String,
}

/// How an accepted [`InputPosition`] correlated with Frontier admission.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PositionCorrelation {
    /// Admitted as its own Frontier crawl request.
    Admitted {
        /// The admitted Frontier work-item ID.
        #[schemars(extend("arrived_in" = "0.1"))]
        crawl_request_id: CrawlRequestId,
    },
    /// Proven duplicate of an already admitted Frontier work item within the
    /// caller's authority.
    DuplicateOf {
        /// The original Frontier work-item ID.
        #[schemars(extend("arrived_in" = "0.1"))]
        original_crawl_request_id: CrawlRequestId,
        /// The original input's position when it belongs to this batch.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        original_position: Option<InputPosition>,
        /// Frontier admission-identity proof for the duplicate correlation.
        #[schemars(extend("arrived_in" = "0.1"))]
        proof: AdmissionIdentityProof,
    },
    /// Refused by Frontier scope, policy, bounds, or duplicate without an
    /// authorized/available original.
    Refused {
        /// Why the Frontier did not admit the input.
        #[schemars(extend("arrived_in" = "0.1"))]
        reason: NotAddedReason,
    },
    /// Rejected locally as an invalid input (for example malformed URL or
    /// invalid per-input label/payload).
    InvalidInput {
        /// Why the input was invalid.
        #[schemars(extend("arrived_in" = "0.1"))]
        reason: String,
    },
}

/// Per-input admission receipt returned by `batch.start` and `batch.append`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BatchInputReceipt {
    /// Immutable zero-based input position.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub position: InputPosition,
    /// Input URL as submitted.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub input_url: String,
    /// Frontier admission correlation for this position.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub correlation: PositionCorrelation,
}

/// Classification of one committed delivery event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BatchDeliveryKind {
    /// The position's crawl request (or proven original) reached a terminal outcome.
    Outcome,
    /// The input was refused at admission without an authorized original crawl request.
    Refused,
    /// The input was rejected locally as invalid.
    InvalidInput,
}

/// What `batch.start` takes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchStartParams {
    /// Non-empty list of inputs to start the batch with.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub inputs: Vec<BatchInput>,
    /// Optional Run ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1", "pattern" = RUN_ID_PATTERN))]
    pub run_id: Option<String>,
    /// Optional Checkpoint path to resume from (requires `run_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub checkpoint: Option<String>,
    /// Opaque Run tags.
    #[serde(default, skip_serializing_if = "Tags::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub tags: Tags,
    /// Code-free extraction settings; defaults to Markdown with `follow: "none"`
    /// when omitted and no `labels` or `datasets` are declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub extraction: Option<CrawlExtraction>,
    /// Declared Labels for handler-served batches (SDK only; omitted on MCP).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub labels: BTreeMap<String, LabelDeclaration>,
    /// Declared Datasets for handler-served batches (SDK only; omitted on MCP).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub datasets: Vec<DatasetDeclaration>,
    /// Hooks in code for SDK batches (SDK only; omitted on MCP).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub hooks: Vec<CrawlHookDeclaration>,
    /// Run-layer settings.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub settings: Map<String, Value>,
    /// Project configuration layer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub project: Option<ProjectSettings>,
    /// Run Limits.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub limits: Vec<RunLimit>,
    /// Run lifetime timeout in milliseconds (`null` for unbounded).
    #[serde(
        default,
        deserialize_with = "crate::settings::present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(extend("arrived_in" = "0.1", "setting" = "timeout.run"))]
    pub timeout: Option<Option<u64>>,
    /// Response recording configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub recording: Option<Recording>,
    /// Base64 replay recording bytes from the client machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub recording_bytes: Option<String>,
    /// Detach on an eligible Daemon for an autonomous code-free batch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub detached: bool,
}

/// What `batch.start` answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BatchStarted {
    /// Run ID of the started batch.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Writer epoch of the started Run.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_epoch: u64,
    /// Number of inputs assigned immutable positions.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub accepted_positions: u64,
    /// Highest committed delivery sequence staged at start.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub initial_upper_bound: u64,
    /// Per-input admission receipts in ascending [`InputPosition`] order.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub positions: Vec<BatchInputReceipt>,
}

/// What `batch.append` takes (SDK only).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchAppendParams {
    /// Live batch Run ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Non-empty list of inputs to append while intake is open.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub inputs: Vec<BatchInput>,
}

/// What `batch.append` answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BatchAppended {
    /// Batch Run ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// First [`InputPosition`] assigned to the appended inputs.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub first_position: InputPosition,
    /// Number of newly assigned positions.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub accepted_positions: u64,
    /// Per-input receipts for the appended inputs.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub positions: Vec<BatchInputReceipt>,
}

/// What `batch.deliver` takes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchDeliverParams {
    /// Batch Run ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Opaque delivery cursor to resume after; omitted starts from delivery 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub after: Option<DeliveryCursor>,
    /// Maximum delivery items to return in this page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub limit: Option<u32>,
    /// Maximum serialized bytes for this page's items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_bytes: Option<u64>,
    /// Wait for the next committed delivery while the batch is live.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub wait: bool,
}

/// One committed delivery event returned by `batch.deliver`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BatchDeliveryItem {
    /// Monotonic 1-based delivery sequence number.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub delivery_seq: u64,
    /// Opaque continuity cursor at this delivery.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub cursor: DeliveryCursor,
    /// Immutable input position this delivery answers.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub position: InputPosition,
    /// Input URL as submitted.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub input_url: String,
    /// Delivery event classification.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kind: BatchDeliveryKind,
    /// Frontier admission correlation for this position.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub correlation: PositionCorrelation,
    /// True when this delivery supersedes an earlier delivery for the same
    /// position (for example after an explicit `batch.retry`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub attempt_superseded: bool,
    /// Committed crawl request outcome when `kind` is `outcome`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub outcome: Option<CrawlRequestOutcome>,
    /// Committed Dataset Record references produced by this attempt (0, 1, or N).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub record_refs: Vec<DatasetRecordRef>,
}

/// One page of committed deliveries answered by `batch.deliver`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BatchDeliveriesPage {
    /// Batch Run ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Committed delivery items in strict ascending `delivery_seq` order.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub items: Vec<BatchDeliveryItem>,
    /// Cursor to pass as `after` on the next call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub next: Option<DeliveryCursor>,
    /// True when the batch has ended and no further committed deliveries remain.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub ended: bool,
}

/// What `batch.snapshot` takes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchSnapshotParams {
    /// Batch Run ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Pinned delivery upper bound returned by page 1; omitted opens a fresh view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub through_delivery: Option<u64>,
    /// Hex continuity digest at `through_delivery` returned by page 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub through_digest: Option<String>,
    /// Pinned position count returned by page 1 so concurrent appends stay invisible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub through_positions: Option<u64>,
    /// Return entries with `position > after_position`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub after_position: Option<InputPosition>,
    /// Maximum entries to return in this page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub limit: Option<u32>,
    /// Maximum serialized bytes for this page's entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_bytes: Option<u64>,
}

/// Latest outcome of one [`InputPosition`] as of a pinned snapshot's upper bound.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BatchSnapshotEntry {
    /// Immutable zero-based input position.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub position: InputPosition,
    /// Input URL as submitted.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub input_url: String,
    /// Frontier admission correlation for this position.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub correlation: PositionCorrelation,
    /// Latest delivery sequence `<= through_delivery`; absent while pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub delivery_seq: Option<u64>,
    /// Delivery classification; absent while pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kind: Option<BatchDeliveryKind>,
    /// True when the latest delivery as of `through_delivery` superseded an earlier one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub attempt_superseded: bool,
    /// Latest committed crawl request outcome as of `through_delivery`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub outcome: Option<CrawlRequestOutcome>,
    /// Committed Dataset Record references for the latest delivery.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub record_refs: Vec<DatasetRecordRef>,
}

/// One page of a pinned, position-ordered batch snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BatchSnapshotPage {
    /// Batch Run ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Pinned delivery upper bound for this view.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub through_delivery: u64,
    /// Hex continuity digest at `through_delivery` (`None` when `through_delivery == 0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub through_digest: Option<String>,
    /// Total positions visible in this pinned view.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub total_positions: u64,
    /// Snapshot entries in strict ascending [`InputPosition`] order.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub entries: Vec<BatchSnapshotEntry>,
    /// Pass as `after_position` alongside `through_delivery`/`through_digest`/`total_positions`
    /// to fetch the next page; absent on the final page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub next_after_position: Option<InputPosition>,
    /// True when every position in this pinned view has a committed delivery.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub complete: bool,
}

/// What `batch.retry` takes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchRetryParams {
    /// Batch Run ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Optional specific input positions to retry; when empty, retries all
    /// failed (and with `blocked: true`, blocked) requests in the batch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub positions: Vec<InputPosition>,
    /// Also retry requests whose latest outcome is `blocked`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub blocked: bool,
    /// Run-layer settings when reopening an ended batch.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub settings: Map<String, Value>,
    /// Project configuration layer when reopening an ended batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub project: Option<ProjectSettings>,
}

/// What `batch.retry` answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BatchRetried {
    /// Batch Run ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Number of crawl requests re-admitted.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub retried_requests: u64,
    /// Input positions whose underlying crawl request was re-admitted (no new
    /// input positions are created).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub retried_positions: Vec<InputPosition>,
}

/// `batch.start`.
pub const BATCH_START: Operation = Operation {
    name: "batch.start",
    description: "Starts an indexed batch Run from a list of inputs, assigning an immutable input position to every input including invalid, refused, and duplicate inputs, and returning one final outcome per input in delivery order or pinned position-ordered snapshots.",
    class: OperationClass::Effect,
    kind: OperationKind::Opener,
    reach: Reach::AllSurfaces,
    params: schema_of::<BatchStartParams>,
    result: schema_of::<BatchStarted>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `batch.append` (SDK only).
pub const BATCH_APPEND: Operation = Operation {
    name: "batch.append",
    description: "Appends additional inputs to an open live batch Run while intake is open, assigning contiguous immutable input positions without creating orphaned positions on intake closure.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<BatchAppendParams>,
    result: schema_of::<BatchAppended>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `batch.deliver`.
pub const BATCH_DELIVER: Operation = Operation {
    name: "batch.deliver",
    description: "Reads committed batch deliveries in ascending delivery order after an optional continuity cursor, bounded by count and byte limits, with optional waiting while the batch is live.",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<BatchDeliverParams>,
    result: schema_of::<BatchDeliveriesPage>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `batch.snapshot`.
pub const BATCH_SNAPSHOT: Operation = Operation {
    name: "batch.snapshot",
    description: "Reads a bounded position-ordered snapshot of a batch Run pinned to page 1's committed delivery upper bound so concurrent appends and retries stay invisible across pages.",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<BatchSnapshotParams>,
    result: schema_of::<BatchSnapshotPage>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `batch.retry`.
pub const BATCH_RETRY: Operation = Operation {
    name: "batch.retry",
    description: "Explicitly retries failed or blocked crawl requests in a batch Run, updating each affected input position's latest outcome when the retry commits without creating new input positions.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<BatchRetryParams>,
    result: schema_of::<BatchRetried>,
    events: &[],
    cancellable: false,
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
        BATCH_START,
        BATCH_APPEND,
        BATCH_DELIVER,
        BATCH_SNAPSHOT,
        BATCH_RETRY,
    ],
    events: &[],
    handler_requests: &[],
    error_codes: &[CURSOR_INVALID],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[],
    hook_stages: &[],
    shared_type_values: &[],
};
