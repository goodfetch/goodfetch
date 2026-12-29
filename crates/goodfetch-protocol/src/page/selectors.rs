//! Read-only bounded text location (`page.locate_text`, #4862) and
//! example-based related selector suggestion (`page.suggest_related`, #4863)
//! over one immutable Page observation (spec #4756).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::PageId;
use crate::catalog::{
    ErrorCodeDefinition, ErrorGroup, Operation, OperationClass, OperationKind, ProtocolVersion,
    Reach, Stability, schema_of,
};

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// `snapshot_stale`: supplied observation revision no longer matches the page.
pub const SNAPSHOT_STALE: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "snapshot_stale",
    description: "The expected snapshot or example revision no longer matches the page's current document observation.",
    group: ErrorGroup::Page,
    retryable: true,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// Typed details for [`SNAPSHOT_STALE`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SnapshotStaleDetails {
    /// Expected observation revision.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub expected: String,
    /// Current observation revision.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub actual: String,
    /// Remediation guidance.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fix: String,
}

/// `text_pattern_invalid`: empty or invalid literal/regex pattern for `page.locate_text`.
pub const TEXT_PATTERN_INVALID: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "text_pattern_invalid",
    description: "The literal or regular expression pattern passed to `page.locate_text` is empty or failed to compile.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// Typed details for [`TEXT_PATTERN_INVALID`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TextPatternInvalidDetails {
    /// Rejected pattern string.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub pattern: String,
    /// Why the pattern was rejected.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: String,
    /// Remediation guidance.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fix: String,
}

/// Why an example or subtree scope was rejected by `page.suggest_related`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SuggestionExampleInvalidReason {
    /// Example locator matched zero elements.
    ExampleNotFound,
    /// Example CSS selector matched more than one element.
    AmbiguousExample,
    /// Declared subtree scope matched zero elements.
    ScopeNotFound,
    /// Example lies outside the declared subtree boundary.
    ExampleOutsideSubtree,
}

/// `suggestion_example_invalid`: example or subtree boundary could not be resolved uniquely.
pub const SUGGESTION_EXAMPLE_INVALID: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "suggestion_example_invalid",
    description: "The example or declared subtree scope for `page.suggest_related` could not be resolved uniquely (missing example, ambiguous example, missing scope, or example outside subtree).",
    group: ErrorGroup::Page,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// Typed details for [`SUGGESTION_EXAMPLE_INVALID`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SuggestionExampleInvalidDetails {
    /// Structured rejection reason.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: SuggestionExampleInvalidReason,
    /// Rejected example selector when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String", extend("arrived_in" = "0.1"))]
    pub selector: Option<String>,
    /// Declared subtree scope when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String", extend("arrived_in" = "0.1"))]
    pub scope: Option<String>,
    /// Match count for an ambiguous example selector.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub match_count: Option<u32>,
    /// Remediation guidance.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fix: String,
}

// ---------------------------------------------------------------------------
// page.locate_text (#4862)
// ---------------------------------------------------------------------------

/// Literal or regex query.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TextQuery {
    /// Literal substring match.
    Literal {
        /// Non-empty literal text.
        #[schemars(extend("arrived_in" = "0.1"))]
        needle: String,
        /// Case-sensitive match.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[schemars(extend("arrived_in" = "0.1"))]
        case_sensitive: bool,
    },
    /// Regular expression match.
    Regex {
        /// Non-empty regex pattern.
        #[schemars(extend("arrived_in" = "0.1"))]
        pattern: String,
    },
}

/// Parameters for `page.locate_text`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LocateTextParams {
    /// The page.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page_id: PageId,
    /// Text query.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub query: TextQuery,
    /// Optional CSS scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String", extend("arrived_in" = "0.1"))]
    pub scope: Option<String>,
    /// Expected snapshot revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String", extend("arrived_in" = "0.1"))]
    pub expected_revision: Option<String>,
    /// Max elements visited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub max_nodes_visited: Option<u32>,
    /// Max traversal depth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub max_depth: Option<u32>,
    /// Max matches returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub max_matches: Option<u32>,
    /// Max node text bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub max_node_text_bytes: Option<u32>,
    /// Max selector depth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub max_selector_depth: Option<u32>,
    /// Max selector candidates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub max_selector_candidates: Option<u32>,
    /// Allow positional selectors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub allow_positional_selectors: Option<bool>,
}

/// Applied bounds echoed by `page.locate_text`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct LocateTextLimits {
    /// Maximum elements visited.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_nodes_visited: u32,
    /// Maximum traversal depth below each scope root.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_depth: u32,
    /// Maximum deepest matches returned.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_matches: u32,
    /// Maximum text bytes accumulated per element.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_node_text_bytes: u32,
    /// Maximum ancestor hops during selector synthesis.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_selector_depth: u32,
    /// Maximum candidate selectors verified per match.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_selector_candidates: u32,
    /// Whether positional `:nth-of-type(...)` steps were allowed.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub allow_positional_selectors: bool,
}

/// Why no unique CSS selector could be verified for a matched element.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UniqueSelectorFailureReason {
    /// Every bounded candidate matched multiple nodes on this snapshot.
    AmbiguousWithinBounds,
    /// Candidate verification budget was exhausted before finding a unique selector.
    CandidateBudgetExhausted,
    /// Matched element could not be targeted by any valid CSS selector.
    UnselectableNode,
}

/// Outcome of same-snapshot unique CSS selector synthesis for one match.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MatchSelector {
    /// Verified CSS selector matching exclusively this node on the snapshot.
    Unique {
        /// Independently round-trip verified CSS selector.
        #[schemars(extend("arrived_in" = "0.1"))]
        selector: String,
    },
    /// No unique CSS selector could be verified within bounds.
    NotUnique {
        /// Structured failure reason.
        #[schemars(extend("arrived_in" = "0.1"))]
        reason: UniqueSelectorFailureReason,
        /// Smallest match count (> 1) observed among valid candidates, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
        smallest_match_count: Option<u32>,
        /// Number of candidate selectors verified against the snapshot.
        #[schemars(extend("arrived_in" = "0.1"))]
        candidates_tried: u32,
    },
}

/// One deepest matching element in document order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TextLocationMatch {
    /// 0-based document-order element index within this snapshot.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub element_index: u32,
    /// Lowercase element tag name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub tag: String,
    /// Bounded collapsed text of the matched element.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub text: String,
    /// Exact matched substring from the element's collapsed text.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub matched_text: String,
    /// Verified unique CSS selector or explicit failure evidence.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub selector: MatchSelector,
}

/// Which bound stopped `page.locate_text` early.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SearchTruncation {
    /// Stopped walking after visiting `limit` elements.
    MaxNodesVisited {
        /// Configured `max_nodes_visited` limit.
        #[schemars(extend("arrived_in" = "0.1"))]
        limit: u32,
    },
    /// Stopped collecting matches after `limit` deepest matches.
    MaxMatches {
        /// Configured `max_matches` limit.
        #[schemars(extend("arrived_in" = "0.1"))]
        limit: u32,
    },
    /// Skipped descendants deeper than `limit` below a scope root.
    MaxDepth {
        /// Configured `max_depth` limit.
        #[schemars(extend("arrived_in" = "0.1"))]
        limit: u32,
    },
}

/// Result of `page.locate_text`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LocateTextResult {
    /// Revision token of the immutable snapshot searched.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub revision: String,
    /// Deepest matches in document order, once each.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub matches: Vec<TextLocationMatch>,
    /// Number of elements visited during traversal.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub nodes_visited: u32,
    /// Truncation indicator when a bound stopped search or output early.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "SearchTruncation", extend("arrived_in" = "0.1"))]
    pub truncation: Option<SearchTruncation>,
    /// Applied traversal, result, and selector limits.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub limits: LocateTextLimits,
}

/// `page.locate_text`.
pub const PAGE_LOCATE_TEXT: Operation = Operation {
    name: "page.locate_text",
    description: "Locates deepest literal or regex text matches on one immutable page snapshot with round-trip verified unique CSS selectors.",
    class: OperationClass::Read,
    kind: OperationKind::Query,
    reach: Reach::AllSurfaces,
    params: schema_of::<LocateTextParams>,
    result: schema_of::<LocateTextResult>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

// ---------------------------------------------------------------------------
// page.suggest_related (#4863)
// ---------------------------------------------------------------------------

/// Example node locator.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExampleLocator {
    /// Unique CSS selector.
    Selector {
        /// CSS selector string.
        #[schemars(extend("arrived_in" = "0.1"))]
        selector: String,
    },
    /// Snapshot element index.
    Element {
        /// 0-based element index.
        #[schemars(extend("arrived_in" = "0.1"))]
        element_index: u32,
    },
}

/// Pinned example node.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExampleTarget {
    /// Observed snapshot revision.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub revision: String,
    /// Example node locator.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub locator: ExampleLocator,
}

/// Parameters for `page.suggest_related`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SuggestRelatedParams {
    /// The page.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page_id: PageId,
    /// Pinned example node.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub example: ExampleTarget,
    /// Subtree boundary CSS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String", extend("arrived_in" = "0.1"))]
    pub subtree_scope: Option<String>,
    /// Max elements visited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub max_nodes_visited: Option<u32>,
    /// Max suggestions returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub max_suggestions: Option<u32>,
    /// Max members per suggestion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub max_members_per_suggestion: Option<u32>,
    /// Max candidates evaluated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub max_candidates_evaluated: Option<u32>,
    /// Max ancestor depth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub max_ancestor_depth: Option<u32>,
    /// Max node text bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub max_node_text_bytes: Option<u32>,
    /// Allow singleton groups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub include_singleton: Option<bool>,
}

/// Applied bounds echoed by `page.suggest_related`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct SuggestRelatedLimits {
    /// Maximum elements inspected while indexing the declared subtree.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_nodes_visited: u32,
    /// Maximum verified suggestions returned.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_suggestions: u32,
    /// Maximum matched member nodes serialized per suggestion.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_members_per_suggestion: u32,
    /// Maximum candidate selectors evaluated against the snapshot.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_candidates_evaluated: u32,
    /// Maximum ancestor levels walked from the example.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_ancestor_depth: u32,
    /// Maximum text bytes captured per member preview.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_node_text_bytes: u32,
    /// Whether single-node suggestions were allowed.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub include_singleton: bool,
}

/// One node belonging to a verified suggested group (or the example itself).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RelatedNode {
    /// 0-based document-order element index within this snapshot.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub element_index: u32,
    /// Lowercase local tag name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub tag: String,
    /// Bounded collapsed visible text preview.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub text: String,
    /// Whether this member is the supplied example element.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub is_example: bool,
}

/// Evidence explaining ambiguity among or within returned suggestions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AmbiguityReason {
    /// Multiple reproducible candidate selectors yield distinct member groups.
    MultipleCandidateGroups {
        /// Number of distinct reproducible member sets found.
        #[schemars(extend("arrived_in" = "0.1"))]
        distinct_group_count: u32,
    },
    /// One candidate group mixes members from structurally different parent containers.
    MixedContainersInCandidate {
        /// Verified selector exhibiting mixed containers.
        #[schemars(extend("arrived_in" = "0.1"))]
        selector: String,
        /// Distinct parent container signatures present in the matched group.
        #[schemars(extend("arrived_in" = "0.1"))]
        container_signatures: Vec<String>,
    },
}

/// Summary of ambiguity detected for a `page.suggest_related` response.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SuggestionAmbiguity {
    /// `true` when multiple distinct groups or mixed-container groups exist.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub is_ambiguous: bool,
    /// Count of distinct reproducible member sets found before `max_suggestions` truncation.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub distinct_group_count: u32,
    /// Structured evidence explaining why the result is ambiguous.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reasons: Vec<AmbiguityReason>,
}

/// Which bound stopped `page.suggest_related` early.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SuggestTruncation {
    /// Stopped indexing the declared subtree after `limit` elements.
    MaxNodesVisited {
        /// Configured `max_nodes_visited` limit.
        #[schemars(extend("arrived_in" = "0.1"))]
        limit: u32,
    },
    /// Stopped evaluating candidates after `limit` selectors.
    MaxCandidatesEvaluated {
        /// Configured `max_candidates_evaluated` limit.
        #[schemars(extend("arrived_in" = "0.1"))]
        limit: u32,
    },
    /// Capped returned suggestions at `limit`.
    MaxSuggestions {
        /// Configured `max_suggestions` limit.
        #[schemars(extend("arrived_in" = "0.1"))]
        limit: u32,
    },
    /// Capped a suggestion's serialized `members` list at `limit`.
    MaxMembersPerSuggestion {
        /// Configured `max_members_per_suggestion` limit.
        #[schemars(extend("arrived_in" = "0.1"))]
        limit: u32,
    },
}

/// One same-snapshot-verified related-node selector suggestion.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RelatedSuggestion {
    /// Verified CSS selector reproducing the exact group on this snapshot.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub selector: String,
    /// Total number of elements matched by `selector` on the snapshot.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub total_matched: u32,
    /// Matched member nodes in document order (capped by `max_members_per_suggestion`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub members: Vec<RelatedNode>,
    /// `true` when `total_matched > members.len()`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub members_truncated: bool,
    /// `true` when matched members have more than one distinct parent container signature.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub heterogeneous_parents: bool,
    /// Sorted deduplicated parent container signatures for the matched group.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub container_signatures: Vec<String>,
}

/// Result of `page.suggest_related`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SuggestRelatedResult {
    /// Revision token of the immutable snapshot analyzed.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub revision: String,
    /// Resolved example node.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub example: RelatedNode,
    /// Reproducible verified suggestions ordered most specific/coherent first.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub suggestions: Vec<RelatedSuggestion>,
    /// Ambiguity evidence across and within returned suggestions.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub ambiguity: SuggestionAmbiguity,
    /// Number of candidate selectors evaluated against the snapshot.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub candidates_evaluated: u32,
    /// Candidates omitted because they failed exact reproduction or crossed the declared subtree boundary.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub omitted_unreproducible: u32,
    /// Truncation indicator when any bound stopped traversal, evaluation, or output early.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "SuggestTruncation", extend("arrived_in" = "0.1"))]
    pub truncation: Option<SuggestTruncation>,
    /// Applied traversal, candidate, and output bounds.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub limits: SuggestRelatedLimits,
}

/// `page.suggest_related`.
pub const PAGE_SUGGEST_RELATED: Operation = Operation {
    name: "page.suggest_related",
    description: "Suggests reproducible CSS selectors for nodes related to one pinned example within a bounded subtree on one page snapshot.",
    class: OperationClass::Read,
    kind: OperationKind::Query,
    reach: Reach::AllSurfaces,
    params: schema_of::<SuggestRelatedParams>,
    result: schema_of::<SuggestRelatedResult>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};
