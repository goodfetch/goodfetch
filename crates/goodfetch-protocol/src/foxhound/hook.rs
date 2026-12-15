//! A crawl's Hooks in code (ADR 0104): how `crawl.start` declares them,
//! the `crawl_hook.handle` request that asks the program to run one, and
//! the Error codes they fail with (ADRs 0104 and 0105). A Hook is named by
//! the name it carries, `addToken` or `before_request#2`, and its stage by
//! the catalog's stage name, such as `before_request`. Foxhound's own; a
//! Hook that raises fails with Collie's `hook_failed` ([`crate::hook`]),
//! since a Collie Run's Script Hook does too (ADR 0051).

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

use crate::catalog::{
    Entries, ErrorCodeDefinition, ErrorGroup, HandlerRequest, ProtocolVersion, Stability, schema_of,
};
use crate::connection::WaitedFor;
use crate::foxhound::block::BlockCause;
use crate::foxhound::fetch::FetchTier;
use crate::foxhound::frontier::{CrawlRequest, HttpBody};
use crate::foxhound::outcomes::AttemptError;
use crate::foxhound::record::{PushedRecord, RecordData};
use crate::hook::ReportedHookStage;
use crate::open_value::UnknownValue;
use crate::page::request::SecretHeader;
use crate::page::{PageId, PageResponse, SessionId};
use crate::run::RunId;

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// A stage whose answer changes the work, where a crawl's Hooks in code
/// run (ADR 0104), by the catalog's name. The observe-only stages reach
/// Plugins and Script Hooks only.
#[derive(
    Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("open" = true), transform = crate::open_value::known_members)]
#[non_exhaustive]
pub enum CrawlHookStage {
    /// Before each fetch of a request, its retries included.
    BeforeRequest,
    /// After the request's final response, redirects followed.
    AfterResponse,
    /// Before a navigation to the request's URL, on the tiers that
    /// navigate.
    BeforeNavigation,
    /// After that navigation.
    AfterNavigation,
    /// Just before the handler, with its page, on every tier.
    PageReady,
    /// Before each Record the attempt staged commits.
    BeforeRecordCommit,
    /// A stage a newer engine asks a Hook at that this reader does not
    /// know, kept as received (ADR 0079). A declaration refuses it.
    #[serde(untagged)]
    #[schemars(skip)]
    Unknown(UnknownValue),
}

impl CrawlHookStage {
    /// The stages this reader knows, in declaration order.
    pub const ALL: [Self; 6] = [
        Self::BeforeRequest,
        Self::AfterResponse,
        Self::BeforeNavigation,
        Self::AfterNavigation,
        Self::PageReady,
        Self::BeforeRecordCommit,
    ];

    /// Its name in the catalog, on the wire and in `hook_failed`.
    pub const fn as_str(&self) -> &str {
        match self {
            Self::BeforeRequest => "before_request",
            Self::AfterResponse => "after_response",
            Self::BeforeNavigation => "before_navigation",
            Self::AfterNavigation => "after_navigation",
            Self::PageReady => "page_ready",
            Self::BeforeRecordCommit => "before_record_commit",
            Self::Unknown(stage) => stage.as_str(),
        }
    }

    /// What a call to one of its Hooks past `timeout.hook` waited for, as
    /// `deadline_exceeded` names it: the answer of a Hook at this stage.
    pub const fn waited_for(&self) -> WaitedFor {
        WaitedFor::named(match self {
            Self::BeforeRequest => "answer of a `before_request` Hook",
            Self::AfterResponse => "answer of an `after_response` Hook",
            Self::BeforeNavigation => "answer of a `before_navigation` Hook",
            Self::AfterNavigation => "answer of an `after_navigation` Hook",
            Self::PageReady => "answer of a `page_ready` Hook",
            Self::BeforeRecordCommit => "answer of a `before_record_commit` Hook",
            Self::Unknown(_) => "answer of a Hook",
        })
    }
}

impl From<&CrawlHookStage> for ReportedHookStage {
    /// The stage as `hook_failed` reports it.
    fn from(stage: &CrawlHookStage) -> Self {
        match stage {
            CrawlHookStage::BeforeRequest => Self::BeforeRequest,
            CrawlHookStage::AfterResponse => Self::AfterResponse,
            CrawlHookStage::BeforeNavigation => Self::BeforeNavigation,
            CrawlHookStage::AfterNavigation => Self::AfterNavigation,
            CrawlHookStage::PageReady => Self::PageReady,
            CrawlHookStage::BeforeRecordCommit => Self::BeforeRecordCommit,
            CrawlHookStage::Unknown(stage) => Self::Unknown(stage.clone()),
        }
    }
}

/// Reads a declared Hook's stage, refusing a stage this reader does not
/// know: a declaration is a request, which ADR 0079's keeping of a newer
/// engine's values does not cover, so an engine answers it with an error
/// instead of declaring a Hook that never runs.
fn known_stage<'de, D: Deserializer<'de>>(deserializer: D) -> Result<CrawlHookStage, D::Error> {
    match CrawlHookStage::deserialize(deserializer)? {
        CrawlHookStage::Unknown(stage) => Err(stage.refused(
            "Hook stage",
            &CrawlHookStage::ALL.each_ref().map(CrawlHookStage::as_str),
        )),
        known => Ok(known),
    }
}

/// One Hook in code a crawl declares, in `crawl.start`'s `hooks`, which
/// list them in the order declared: per stage, they run in that order,
/// after the Hooks named in settings (ADR 0104).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CrawlHookDeclaration {
    /// Its name, which `crawl_hook.handle` and `hook_failed` carry.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub name: String,
    /// The stage it runs at.
    #[serde(deserialize_with = "known_stage")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub stage: CrawlHookStage,
    /// The Labels whose requests it runs for; absent for every Label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub labels: Option<Vec<String>>,
    /// At `before_record_commit`, the Datasets whose Records it runs for;
    /// absent for every Dataset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub datasets: Option<Vec<String>>,
}

/// The page and owning Session passed to a Hook call that operates on a
/// page (`after_response`, `before_navigation`, `after_navigation`, and
/// `page_ready`; ADR 0104).
///
/// Pairing `page_id` and `session_id` in one struct keeps a page reference
/// from reaching a Hook without its Session so `page.session()` always names
/// the real Session without an extra RPC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HookPageRef {
    /// Collie's page ID for this attempt.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page_id: PageId,
    /// The Session that owns the page.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub session_id: SessionId,
}

/// What `crawl_hook.handle` gives the program: one call of one Hook, for
/// one attempt of a work item, under its lease.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CrawlHookHandleParams {
    /// The crawl's Run.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// The Hook's name, as the crawl declared it.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub hook: String,
    /// The stage it runs at.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub stage: CrawlHookStage,
    /// The work item.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub crawl_request: CrawlRequest,
    /// Which attempt this is, from 1.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub attempt: u32,
    /// The lease's epoch, which only goes up (ADR 0003).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lease_epoch: u64,
    /// At `before_record_commit`, the Record about to commit and its
    /// Dataset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub record: Option<PushedRecord>,
    /// At `before_request`, the headers earlier `before_request` Hooks set
    /// whose values hold Secret placeholders (ADRs 0092 and 0104): each
    /// carries only its placeholder, never its resolved value.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub secret_headers: BTreeMap<String, SecretHeader>,
    /// The Fetch tier running this attempt (`before_request`, and the page
    /// stages when known; ADR 0104).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub tier: Option<FetchTier>,
    /// At `before_request`, the error of the attempt before; absent on the
    /// first attempt (ADR 0104).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub previous_error: Option<AttemptError>,
    /// At `after_response`, the final response after redirects (ADR 0104).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub response: Option<PageResponse>,
    /// At `after_response`, `before_navigation`, `after_navigation` and
    /// `page_ready`, Collie's page and owning Session for this attempt
    /// (ADR 0104).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page: Option<HookPageRef>,
}

/// How a Hook ended the work with a non-returning call in place of returning
/// a change (ADRs 0103, 0104 and 0109).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CrawlHookEnding {
    /// A `before_request` Hook's `skip(message)`: ends the request `skipped`
    /// with reason `hook`.
    Skip {
        /// Why the Hook skipped the request.
        #[schemars(extend("arrived_in" = "0.1"))]
        message: String,
    },
    /// An `after_response` Hook's `block(cause, message?)`: ends the attempt
    /// `blocked` with that Block cause.
    Block {
        /// The Block cause the Hook diagnosed.
        #[schemars(extend("arrived_in" = "0.1"))]
        cause: BlockCause,
        /// Optional diagnostic message.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        message: Option<String>,
    },
    /// An `after_response` Hook's `retry(message)`: ends the attempt with
    /// `retry_requested`.
    Retry {
        /// Why the Hook asked to retry the attempt.
        #[schemars(extend("arrived_in" = "0.1"))]
        message: String,
    },
    /// A `before_record_commit` Hook's `drop(reason)`: drops the Record,
    /// counted by reason in the outcome and Run report, never stored.
    Drop {
        /// Why the Hook dropped the Record.
        #[schemars(extend("arrived_in" = "0.1"))]
        reason: String,
    },
    /// A `before_record_commit` Hook's `reject(reason)`: writes the Record
    /// into the Dataset's rejection table naming this Hook and `reason`.
    Reject {
        /// Why the Hook rejected the Record.
        #[schemars(extend("arrived_in" = "0.1"))]
        reason: String,
    },
}

/// What a Hook answers once it returned or called an ending call (ADRs 0092,
/// 0103 and 0104): at `before_request`, optional `url`, plain `headers`
/// (`null` removes a header), Secret-placeholder `secret_headers`, or `skip`;
/// at `after_response`, optional replacement `body`, or `block`/`retry`; at
/// `before_record_commit`, optional replacement `record`, or `drop`/`reject`;
/// at page stages, empty.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CrawlHookHandled {
    /// A rewritten URL returned by a `before_request` Hook (ADR 0104): checked
    /// against the crawl's scope and the Run's domain policy; leaving them
    /// ends the request `skipped` (`out_of_scope` or `domain_policy`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: Option<String>,
    /// Plain headers a `before_request` Hook adds, sets, or removes (`null`)
    /// on the request, matched without regard to case; a header already
    /// claimed by an earlier Hook's `secret_headers` is never overwritten or
    /// removed (ADR 0104).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub headers: Option<BTreeMap<String, Option<String>>>,
    /// Headers a `before_request` Hook sets whose values hold Secret
    /// placeholders (ADRs 0092 and 0104): the engine resolves them after the
    /// last `before_request` Hook, checks them against the request's URL at
    /// every hop (failing with `secret_domain_not_allowed` on a hop outside
    /// their bound domains so no value reaches another domain), and passes
    /// only the placeholder to later Hooks, which cannot read or overwrite an
    /// earlier Hook's secret header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub secret_headers: Option<BTreeMap<String, SecretHeader>>,
    /// Replacement response body returned by an `after_response` Hook, in
    /// Base64 (ADR 0104).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub body: Option<HttpBody>,
    /// Replacement Record returned by a `before_record_commit` Hook (ADRs 0103
    /// and 0104): re-checked against its Dataset's schema, and rejected into
    /// the Dataset's rejection table if it no longer fits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub record: Option<RecordData>,
    /// How the Hook ended the work with a non-returning call (`skip`, `block`,
    /// `retry`, `drop`, `reject`) in place of returning a change (ADR 0104).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub ending: Option<CrawlHookEnding>,
}

/// `crawl_hook.handle`.
pub const CRAWL_HOOK_HANDLE: HandlerRequest = HandlerRequest {
    name: "crawl_hook.handle",
    description: "Asks the program to run one of the crawl's Hooks in code at its stage, for one attempt of a work item under its lease; a stage none of the crawl's Hooks is scoped to sends none. Per stage, the Hooks run in the order the crawl declared them, each after the one before answered. `timeout.hook`, which a Label may set for its requests, bounds each call: past it, the engine sends `$/cancel` for the request and the attempt fails with `deadline_exceeded`, whose `limit` names `timeout.hook` and whose `waited_for` names the stage. A failure fails the attempt with `hook_failed`, naming the stage, the Hook and the request's Label, the program's exception carried as its type, message and stack, and a Goodfetch Error code raised inside as `wrapped_code`; the program's own exception is retried only under `crawl.retry.handler_failed`, a wrapped code as its retryable flag says, and both draw on `crawl.retry.max` with the handler's failures. At `before_record_commit`, a failure discards everything the attempt staged, so it commits nothing. A failure with the Error code `call_cancelled` by the program with nothing closed gives the request back, as for `crawl_request.handle`.",
    params: schema_of::<CrawlHookHandleParams>,
    result: schema_of::<CrawlHookHandled>,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

pub use crate::hook::{HOOK_DUPLICATE, HookDuplicateDetails, is_allowed_crawl_secret_header};

/// A Hook that can never run (ADR 0104).
pub const HOOK_INEFFECTIVE: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "hook_ineffective",
    description: "A Hook can never run, so nothing was done: its `labels` or `datasets` list is empty, which fails at once with no I/O, or, when the Run starts, it is a navigation Hook all of whose Labels force a tier that does not navigate (`http`, `discovered_api` or `browser_fetch`) through `fetch.tier`, so the Run was not started. The details name the Hook and its stage. Scope it to a Label or Dataset it can see, or let one of its Labels navigate.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// What `hook_ineffective` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HookIneffectiveDetails {
    /// The Hook refused.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub hook: String,
    /// Its stage.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub stage: String,
}

/// A test's `runHook` naming a Hook the crawl does not hold (ADR 0105).
pub const HOOK_UNKNOWN: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "hook_unknown",
    description: "A test's `runHook` names a Hook the crawl does not hold, so no Hook ran. The details name the Hook asked for and the closest name the crawl holds, if it holds any. Use a name the crawl's Hooks carry, which `name` sets.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// What `hook_unknown` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HookUnknownDetails {
    /// The name asked for.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub hook: String,
    /// The closest name the crawl's Hooks carry, or none when it has no
    /// Hook.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub closest: Option<String>,
}

/// The name in `candidates` closest by character edit distance to `asked`, or
/// `None` when `candidates` is empty (ADR 0105, `hook_unknown`). Ties break
/// lexicographically so the suggestion is deterministic.
pub fn closest_hook_name<'a>(
    asked: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<&'a str> {
    candidates
        .into_iter()
        .map(|candidate| (edit_distance(asked, candidate), candidate))
        .min()
        .map(|(_, candidate)| candidate)
}

fn edit_distance(left: &str, right: &str) -> usize {
    let right_chars: Vec<char> = right.chars().collect();
    let mut previous: Vec<usize> = (0..=right_chars.len()).collect();
    for (row, left_char) in left.chars().enumerate() {
        let mut current = Vec::with_capacity(right_chars.len() + 1);
        current.push(row + 1);
        for (column, right_char) in right_chars.iter().enumerate() {
            let substitution = previous[column] + usize::from(left_char != *right_char);
            let insertion = current[column] + 1;
            let deletion = previous[column + 1] + 1;
            current.push(substitution.min(insertion).min(deletion));
        }
        previous = current;
    }
    previous[right_chars.len()]
}

/// A reopen with no start of a Run whose crawl declared Hooks in code
/// (ADR 0104's note of #2912 and #3541).
pub const HOOK_UNDECLARED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "hook_undeclared",
    description: "`run.resume` or `run.retry_failed` would reopen a Run whose crawl declared Hooks in code, which run in its program and which no start under its ID declared again, so the Run was not reopened and nothing was done: its Hooks would be skipped. The details name the Run and the Hooks its run file records. Resume the Run with `crawl.start` and its Run ID (passing `checkpoint` to resume from a Checkpoint) from the program that declares them; to retry an ended Run's failures, call `crawl.start` with its Run ID first, then `run.retry_failed`.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// What `hook_undeclared` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HookUndeclaredDetails {
    /// The Run not reopened.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// The Hooks in code its run file records, as its crawl declared them:
    /// their names, stages and scopes, never their code.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub hooks: Vec<CrawlHookDeclaration>,
}

/// The request that runs a crawl's Hook in code, and the Error codes of
/// those Hooks that only a crawl raises.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[],
    events: &[],
    handler_requests: &[CRAWL_HOOK_HANDLE],
    error_codes: &[HOOK_INEFFECTIVE, HOOK_UNDECLARED, HOOK_UNKNOWN],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[],
    hook_stages: &[],
    shared_type_values: &[],
};

#[cfg(test)]
mod tests;
