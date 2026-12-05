//! Single-Hook test execution (`crawl.run_hook`, ADRs 0104 and 0105): runs one
//! of a crawl's Hooks in code by the name it carries, alone, on a stage
//! context built from the input (request fields, `tier`, `previous_error`,
//! `response`, `recording`, and `dataset` with `record` for the Record stage),
//! and returns how the Hook ended (`answered` with its change, `skipped`,
//! `retry_requested`, `dropped`, `rejected`, `blocked`, or `failed`). An
//! unknown Hook name fails with `hook_unknown` naming the closest.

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
use crate::foxhound::frontier::{HttpBody, HttpMethod};
use crate::foxhound::hook::{CrawlHookDeclaration, CrawlHookStage};
use crate::foxhound::outcomes::{AttemptError, SkipReason};
use crate::foxhound::record::RecordData;
use crate::foxhound::run_handler::{AttemptEndError, SavedResponse};
use crate::open_value::UnknownMember;
use crate::page::request::SecretHeader;
use crate::run::{Recording, RunUsage};

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// How a `crawl.run_hook` call ended (ADRs 0079, 0104 and 0105).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[schemars(extend("open" = true), transform = crate::open_value::known_members)]
#[non_exhaustive]
pub enum HookEnd {
    /// The Hook returned normally, with its stage-specific change (if any).
    Answered {
        /// Rewritten URL returned by a `before_request` Hook, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        url: Option<String>,
        /// Plain header edits returned by a `before_request` Hook, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        headers: Option<BTreeMap<String, Option<String>>>,
        /// Secret placeholder headers returned by a `before_request` Hook, if
        /// any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        secret_headers: Option<BTreeMap<String, SecretHeader>>,
        /// Replacement response body returned by an `after_response` Hook, if
        /// any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        body: Option<HttpBody>,
        /// Replacement Record returned by a `before_record_commit` Hook, if
        /// any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        record: Option<Value>,
    },
    /// A `before_request` Hook called `skip(message)` or rewrote the URL out
    /// of scope or domain policy.
    Skipped {
        /// Why it was skipped (`hook`, `out_of_scope`, or `domain_policy`).
        #[schemars(extend("arrived_in" = "0.1"))]
        reason: SkipReason,
        /// The Hook's own message, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        message: Option<String>,
    },
    /// An `after_response` Hook called `retry(message)`.
    RetryRequested {
        /// The Hook's own message, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        message: Option<String>,
    },
    /// A `before_record_commit` Hook called `drop(reason)`.
    Dropped {
        /// Why the Hook dropped the Record.
        #[schemars(extend("arrived_in" = "0.1"))]
        reason: String,
    },
    /// A `before_record_commit` Hook called `reject(reason)`, or returned a
    /// replacement Record that failed its Dataset's schema.
    Rejected {
        /// Why the Record was rejected.
        #[schemars(extend("arrived_in" = "0.1"))]
        reason: String,
    },
    /// An `after_response` Hook called `block(cause, message?)`.
    Blocked {
        /// The Block cause the Hook diagnosed.
        #[schemars(extend("arrived_in" = "0.1"))]
        cause: BlockCause,
        /// Optional diagnostic message.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        message: Option<String>,
    },
    /// The Hook failed (its own exception or a Goodfetch error wrapped in
    /// `hook_failed`, or `deadline_exceeded`).
    Failed {
        /// The failure details.
        #[schemars(extend("arrived_in" = "0.1"))]
        error: AttemptEndError,
    },
    /// An ending kind a newer engine gives that this reader does not know,
    /// kept as received with its tag (ADR 0079).
    #[serde(untagged, deserialize_with = "HookEnd::read_unknown")]
    #[schemars(skip)]
    Unknown(UnknownMember),
}

impl HookEnd {
    /// The tags of the endings this reader knows, in declaration order.
    const KNOWN_TAGS: [&str; 7] = [
        "answered",
        "skipped",
        "retry_requested",
        "dropped",
        "rejected",
        "blocked",
        "failed",
    ];

    /// Its kind tag on the wire.
    pub fn kind(&self) -> &str {
        match self {
            Self::Answered { .. } => "answered",
            Self::Skipped { .. } => "skipped",
            Self::RetryRequested { .. } => "retry_requested",
            Self::Dropped { .. } => "dropped",
            Self::Rejected { .. } => "rejected",
            Self::Blocked { .. } => "blocked",
            Self::Failed { .. } => "failed",
            Self::Unknown(member) => member.tag(),
        }
    }

    fn read_unknown<'de, D: Deserializer<'de>>(deserializer: D) -> Result<UnknownMember, D::Error> {
        UnknownMember::read_unknown(deserializer, &Self::KNOWN_TAGS)
    }
}

/// What `crawl.run_hook` takes (ADRs 0104 and 0105).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CrawlRunHookParams {
    /// The crawl's declared Labels, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub labels: BTreeMap<String, LabelDeclaration>,
    /// The crawl's declared Datasets, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub datasets: BTreeMap<String, DatasetDeclaration>,
    /// The crawl's declared Hooks in code.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub hooks: Vec<CrawlHookDeclaration>,
    /// The name of the Hook to run.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub hook: String,
    /// The target Label, one the Hook is scoped to.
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
    /// Which attempt number this is (1 by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub attempt: Option<u32>,
    /// Request depth (0 by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub depth: Option<u32>,
    /// HTTP method for `before_request` (`GET` by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub method: Option<HttpMethod>,
    /// Request headers for `before_request`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub headers: BTreeMap<String, String>,
    /// Request body for `before_request`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub body: Option<HttpBody>,
    /// Secret placeholder headers already present before a `before_request`
    /// Hook runs.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub secret_headers: BTreeMap<String, SecretHeader>,
    /// The fetch tier (`http` by default, or the Label's forced `fetch.tier`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub tier: Option<FetchTier>,
    /// Error of the previous attempt for `before_request`; absent on a first
    /// attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub previous_error: Option<AttemptError>,
    /// Inline saved document response for `after_response` and the page stages;
    /// when absent on those stages, looked up from `recording`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub response: Option<SavedResponse>,
    /// Optional Response recording replayed for anything else the Hook reaches,
    /// and for the document when `response` is absent on `after_response` or a
    /// page stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub recording: Option<Recording>,
    /// Base64 bytes of `recording` read on the program's machine (or empty
    /// string for an empty replay recording).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub recording_bytes: Option<String>,
    /// Target Dataset name for `before_record_commit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub dataset: Option<String>,
    /// Staged Record data for `before_record_commit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub record: Option<RecordData>,
    /// Client-supplied correlation ID echoed in `crawl_request.id` on the
    /// `crawl_hook.handle` request, so concurrent `crawl.run_hook` calls on
    /// one Connection route strictly to their own Hook (ADR 0105).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub request_id: Option<String>,
    /// Optional Run settings layered beneath Label settings.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub settings: Map<String, Value>,
}

/// What `crawl.run_hook` answers (ADRs 0104 and 0105).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CrawlRunHookResult {
    /// How the Hook ended, carrying any returned change or failure details.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub ended: HookEnd,
    /// The stage the Hook ran at.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub stage: CrawlHookStage,
    /// The fetch tier the Hook ran on.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub tier: FetchTier,
    /// Resource and model usage of the ephemeral Run.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub usage: RunUsage,
}

/// `crawl.run_hook`.
pub const CRAWL_RUN_HOOK: Operation = Operation {
    name: "crawl.run_hook",
    description: "Builds one Hook's stage context from its input (request fields, `tier`, `previous_error`, `response`, `recording`, and `dataset` with `record` for the Record stage), serves one `crawl_hook.handle` call to the calling Connection in an ephemeral Run, and returns how the Hook ended (`answered` with its change, `skipped`, `retry_requested`, `dropped`, `rejected`, `blocked`, or `failed`). An unknown Hook name fails with `hook_unknown` naming the closest (ADRs 0104 and 0105).",
    class: OperationClass::IdempotentWrite,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<CrawlRunHookParams>,
    result: schema_of::<CrawlRunHookResult>,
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
    operations: &[CRAWL_RUN_HOOK],
    events: &[],
    handler_requests: &[],
    error_codes: &[],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[],
    hook_stages: &[],
    shared_type_values: &[],
};

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn hook_end_round_trips_every_known_kind_and_keeps_unknown_kind() {
        let answered = HookEnd::Answered {
            url: Some("https://shop.test/next".to_owned()),
            headers: Some(BTreeMap::from([
                ("x-test".to_owned(), Some("1".to_owned())),
                ("x-old".to_owned(), None),
            ])),
            secret_headers: None,
            body: None,
            record: Some(json!({ "id": "sku-1", "price": "$12.50" })),
        };
        let encoded = serde_json::to_value(&answered).unwrap();
        assert_eq!(encoded["kind"], "answered");
        assert_eq!(
            serde_json::from_value::<HookEnd>(encoded).unwrap(),
            answered
        );

        let skipped = HookEnd::Skipped {
            reason: SkipReason::Hook,
            message: Some("skip it".to_owned()),
        };
        assert_eq!(skipped.kind(), "skipped");
        assert_eq!(
            serde_json::from_value::<HookEnd>(serde_json::to_value(&skipped).unwrap()).unwrap(),
            skipped
        );

        let unknown: HookEnd =
            serde_json::from_value(json!({ "kind": "future_end", "extra": 7 })).unwrap();
        assert_eq!(unknown.kind(), "future_end");
        assert!(matches!(unknown, HookEnd::Unknown(_)));
    }
}
