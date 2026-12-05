//! Single-handler test execution (`crawl.run_handler`, ADR 0105): runs one
//! Label's handler on a saved document or a Response recording in a Run of its
//! own, with no Frontier, no Hooks, no commit, and no fetch (so neither
//! robots.txt nor Politeness applies, while ADR 0093's status rules do), and
//! returns how the attempt ended together with everything it staged.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::catalog::{
    Entries, Operation, OperationClass, OperationKind, ProtocolVersion, Reach, Stability, schema_of,
};
use crate::foxhound::block::BlockCause;
use crate::foxhound::crawl::LabelDeclaration;
use crate::foxhound::dataset::DatasetDeclaration;
use crate::foxhound::fetch::FetchTier;
use crate::foxhound::frontier::{Enqueued, EnqueuedLink};
use crate::foxhound::outcomes::SkipReason;
use crate::open_value::UnknownMember;
use crate::run::{Recording, RunUsage};

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// A saved HTTP response handed directly to `crawl.run_handler` (ADR 0105),
/// shaped like `route.fulfill`: no request leaves the engine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SavedResponse {
    /// The HTTP status code; 200 when omitted.
    #[serde(default = "default_status")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub status: u16,
    /// Response headers as name-value pairs.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub headers: BTreeMap<String, String>,
    /// Convenience `Content-Type` header value when not already in `headers`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub content_type: Option<String>,
    /// UTF-8 response body text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub body: Option<String>,
    /// Base64-encoded raw response body bytes (used for binary or file reads).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub body_base64: Option<String>,
}

fn default_status() -> u16 {
    200
}

impl Default for SavedResponse {
    fn default() -> Self {
        Self {
            status: default_status(),
            headers: BTreeMap::new(),
            content_type: None,
            body: None,
            body_base64: None,
        }
    }
}

/// A prior Effect journal answer seeded before a `crawl.run_handler` attempt
/// runs (ADRs 0105 and 0106).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PriorEffectAnswer {
    /// Previously committed output from the Effect journal.
    Journal {
        /// The committed JSON output.
        #[schemars(extend("arrived_in" = "0.1"))]
        output: Value,
    },
    /// Previously reconciled by a person as having happened.
    Reconciled,
    /// Previously left uncertain.
    Uncertain {
        /// Why it is uncertain (`failed_after_send`, `interrupted`, or
        /// `journal_incomplete`).
        #[schemars(extend("arrived_in" = "0.1"))]
        reason: String,
    },
}

/// The error carried by [`AttemptEnd::Failed`] (ADR 0105).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AttemptEndError {
    /// The Error code (`handler_failed`, `response_not_ok`,
    /// `response_unavailable`, `browser_required`, `record_invalid`, etc.).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub code: String,
    /// The human-readable error message.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub message: String,
    /// Whether the error is retryable.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub retryable: bool,
    /// The error's typed details map.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub details: Map<String, Value>,
}

/// How a `crawl.run_handler` attempt ended (ADRs 0079 and 0105).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[schemars(extend("open" = true), transform = crate::open_value::known_members)]
#[non_exhaustive]
pub enum AttemptEnd {
    /// The handler returned normally.
    Returned,
    /// The attempt ended skipped (by handler or site rule).
    Skipped {
        /// Why it was skipped.
        #[schemars(extend("arrived_in" = "0.1"))]
        reason: SkipReason,
        /// The handler's own message, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        message: Option<String>,
    },
    /// The handler requested a retry via `ctx.retry(...)`.
    RetryRequested {
        /// The handler's own message, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        message: Option<String>,
    },
    /// A browser-only call escalated the attempt under `fetch.tier: auto`.
    Escalated {
        /// The call name that triggered escalation (e.g. `screenshot`).
        #[schemars(extend("arrived_in" = "0.1"))]
        call: String,
    },
    /// The document or handler ended blocked with a Block cause.
    Blocked {
        /// Why the site refused it.
        #[schemars(extend("arrived_in" = "0.1"))]
        cause: BlockCause,
    },
    /// The attempt failed with a typed error.
    Failed {
        /// The failure details.
        #[schemars(extend("arrived_in" = "0.1"))]
        error: AttemptEndError,
    },
    /// An ending kind a newer engine gives that this reader does not know,
    /// kept as received with its tag (ADR 0079).
    #[serde(untagged, deserialize_with = "AttemptEnd::read_unknown")]
    #[schemars(skip)]
    Unknown(UnknownMember),
}

impl AttemptEnd {
    /// The tags of the endings this reader knows, in declaration order.
    const KNOWN_TAGS: [&str; 6] = [
        "returned",
        "skipped",
        "retry_requested",
        "escalated",
        "blocked",
        "failed",
    ];

    /// Its kind tag on the wire.
    pub fn kind(&self) -> &str {
        match self {
            Self::Returned => "returned",
            Self::Skipped { .. } => "skipped",
            Self::RetryRequested { .. } => "retry_requested",
            Self::Escalated { .. } => "escalated",
            Self::Blocked { .. } => "blocked",
            Self::Failed { .. } => "failed",
            Self::Unknown(member) => member.tag(),
        }
    }

    fn read_unknown<'de, D: Deserializer<'de>>(deserializer: D) -> Result<UnknownMember, D::Error> {
        UnknownMember::read_unknown(deserializer, &Self::KNOWN_TAGS)
    }
}

/// One enqueue or `enqueueLinks` entry recorded during a `crawl.run_handler`
/// attempt (ADR 0105).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StagedEnqueue {
    /// The Frontier's answer (`added`, `not_added`, `no_link`, or
    /// `skipped_by_payload`).
    #[serde(flatten)]
    pub answer: EnqueuedLink,
    /// Target Label name, when given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub label: Option<String>,
    /// Target Payload JSON value, when given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub payload: Option<Value>,
    /// HTTP method when specified (e.g. `POST`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub method: Option<String>,
}

/// One live seed (`addSeed` / `addSeeds`) recorded during a `crawl.run_handler`
/// attempt (ADR 0105).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StagedSeed {
    /// The Frontier's answer (`added` or `not_added`).
    #[serde(flatten)]
    pub answer: Enqueued,
    /// Target Label name, when given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub label: Option<String>,
    /// Target Payload JSON value, when given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub payload: Option<Value>,
}

/// One Key-value store write staged during a `crawl.run_handler` attempt
/// (ADR 0105).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StagedKeyValueWrite {
    /// A JSON value write (`set`).
    Set {
        /// The key.
        #[schemars(extend("arrived_in" = "0.1"))]
        key: String,
        /// The JSON value written.
        #[schemars(extend("arrived_in" = "0.1"))]
        value: Value,
    },
    /// A raw byte write (`setBytes`).
    SetBytes {
        /// The key.
        #[schemars(extend("arrived_in" = "0.1"))]
        key: String,
        /// Its content type.
        #[schemars(extend("arrived_in" = "0.1"))]
        content_type: String,
        /// Base64-encoded bytes.
        #[schemars(extend("arrived_in" = "0.1"))]
        content_base64: String,
    },
    /// A deletion (`delete`).
    Delete {
        /// The key.
        #[schemars(extend("arrived_in" = "0.1"))]
        key: String,
    },
}

/// One declared Effect observed during a `crawl.run_handler` attempt
/// (ADRs 0105 and 0106).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AttemptEffect {
    /// The Effect key.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub key: String,
    /// How the declaration was answered (`performed`, `journal`, `reconciled`,
    /// `uncertain`, or `not_performed`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub state: String,
    /// Whether the Effect's body sent anything.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sent: bool,
    /// Its committed output, when `performed` or `journal`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub output: Option<Value>,
    /// Its uncertainty reason, when `uncertain`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: Option<String>,
}

/// What `crawl.run_handler` takes (ADR 0105).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CrawlRunHandlerParams {
    /// The crawl's declared Labels, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub labels: BTreeMap<String, LabelDeclaration>,
    /// The crawl's declared Datasets, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub datasets: BTreeMap<String, DatasetDeclaration>,
    /// The target Label whose handler runs.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub label: String,
    /// The request URL.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// The request Payload, required when the Label declares a payload schema
    /// and forbidden when it does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub payload: Option<Value>,
    /// Inline saved document response; when absent, the document is looked up
    /// in `recording`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub response: Option<SavedResponse>,
    /// Optional Response recording replayed for any further requests the
    /// handler makes, and for the document when `response` is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub recording: Option<Recording>,
    /// Base64 bytes of `recording` read on the program's machine (or empty
    /// string for an empty replay recording).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub recording_bytes: Option<String>,
    /// The fetch tier to serve the document on (`http` by default, or the
    /// Label's forced `fetch.tier`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub tier: Option<FetchTier>,
    /// Which attempt number this is (1 by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub attempt: Option<u32>,
    /// Request depth (0 by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub depth: Option<u32>,
    /// Prior Effect answers by Effect key (ADR 0106).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub effects: BTreeMap<String, PriorEffectAnswer>,
    /// Client-supplied correlation ID echoed in `crawl_request.id` on the
    /// `crawl_request.handle` request, so concurrent `crawl.run_handler` calls
    /// on one Connection route strictly to their own handler (ADR 0105).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub request_id: Option<String>,
    /// Optional Run settings layered beneath Label settings.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub settings: Map<String, Value>,
}

/// What `crawl.run_handler` answers (ADR 0105).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CrawlRunHandlerResult {
    /// How the attempt ended.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub ended: AttemptEnd,
    /// The fetch tier the attempt ran on.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub tier: FetchTier,
    /// Every Record staged by `ctx.push`, grouped by Dataset name, kept even
    /// when the attempt ended early.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub records: BTreeMap<String, Vec<Value>>,
    /// Every enqueue and `enqueueLinks` answer recorded during the attempt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub enqueued: Vec<StagedEnqueue>,
    /// Every live seed (`addSeed` / `addSeeds`) answer recorded during the
    /// attempt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub seeds: Vec<StagedSeed>,
    /// Every Key-value store write staged during the attempt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub key_value_writes: Vec<StagedKeyValueWrite>,
    /// Every Effect declared during the attempt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub effects: Vec<AttemptEffect>,
    /// Resource and model usage of the attempt's Run.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub usage: RunUsage,
}

/// `crawl.run_handler`.
pub const CRAWL_RUN_HANDLER: Operation = Operation {
    name: "crawl.run_handler",
    description: "Runs one Label's handler as the crawl wired it on one saved document or Response recording, in a Run of its own with one attempt, no Frontier, no Hooks, no commit and no fetch (ADR 0105). Applies ADR 0093's status rules and Label tier rules, serves `crawl_request.handle` to the calling Connection, and returns how the attempt ended together with every Record, enqueue, seed, Key-value store write, Effect and Usage the attempt staged, kept even when it ended early.",
    class: OperationClass::IdempotentWrite,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<CrawlRunHandlerParams>,
    result: schema_of::<CrawlRunHandlerResult>,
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
    operations: &[CRAWL_RUN_HANDLER],
    events: &[],
    handler_requests: &[],
    error_codes: &[],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[],
    hook_stages: &[],
    shared_type_values: &[],
};
