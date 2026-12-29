//! Public data model for example-based related-node selector suggestion
//! (Spec #4756, ticket #4863).

use super::super::{ElementIndex, SnapshotRevision, VerifiedGroupSelector};

/// How an example node is identified on a [`crate::selectors::DocumentSnapshot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExampleLocator {
    /// A CSS selector expected to resolve to exactly one example element.
    Selector(String),
    /// A 0-based document-order element index from an earlier query on the
    /// same snapshot.
    Element(ElementIndex),
}

/// Supplied example node pinned to the [`SnapshotRevision`] it was observed on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExampleTarget {
    /// Snapshot revision where the example was observed. Must match the
    /// current snapshot or the request is refused as stale.
    pub revision: SnapshotRevision,
    /// Locator identifying the single example node on that snapshot.
    pub locator: ExampleLocator,
}

/// Traversal, candidate, suggestion, and member bounds for
/// [`super::suggest_related`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SuggestRelatedBounds {
    /// Maximum elements inspected while indexing the declared subtree or
    /// resolving an [`ExampleLocator::Element`].
    pub max_nodes_visited: usize,
    /// Maximum verified suggestions returned.
    pub max_suggestions: usize,
    /// Maximum matched member nodes serialized per returned suggestion.
    pub max_members_per_suggestion: usize,
    /// Maximum candidate selectors evaluated against the snapshot.
    pub max_candidates_evaluated: usize,
    /// Maximum ancestor levels walked from the example when discovering
    /// repeating containers.
    pub max_ancestor_depth: usize,
    /// Maximum text bytes captured per [`RelatedNode`] preview.
    pub max_node_text_bytes: usize,
    /// Whether single-node suggestions (only the example itself) are allowed.
    /// Defaults to `false` so related suggestions represent groups of >= 2.
    pub include_singleton: bool,
}

impl SuggestRelatedBounds {
    /// Hard safety ceiling on visited elements regardless of caller input.
    pub const HARD_MAX_NODES_VISITED: usize = 100_000;
    /// Hard safety ceiling on returned suggestions regardless of caller input.
    pub const HARD_MAX_SUGGESTIONS: usize = 50;
    /// Hard safety ceiling on serialized members per suggestion regardless of caller input.
    pub const HARD_MAX_MEMBERS_PER_SUGGESTION: usize = 2_000;
    /// Hard safety ceiling on evaluated candidate selectors regardless of caller input.
    pub const HARD_MAX_CANDIDATES_EVALUATED: usize = 128;
    /// Hard safety ceiling on ancestor depth regardless of caller input.
    pub const HARD_MAX_ANCESTOR_DEPTH: usize = 32;
    /// Hard safety ceiling on captured text bytes per member regardless of caller input.
    pub const HARD_MAX_NODE_TEXT_BYTES: usize = 64 * 1024;

    /// Clamps every bound to the hard safety ceilings so oversized caller
    /// inputs (such as `u32::MAX`) cannot trigger unbounded work or allocation.
    #[must_use]
    pub const fn clamp_to_hard_limits(self) -> Self {
        const fn cap(value: usize, max: usize) -> usize {
            if value > max { max } else { value }
        }
        Self {
            max_nodes_visited: cap(self.max_nodes_visited, Self::HARD_MAX_NODES_VISITED),
            max_suggestions: cap(self.max_suggestions, Self::HARD_MAX_SUGGESTIONS),
            max_members_per_suggestion: cap(
                self.max_members_per_suggestion,
                Self::HARD_MAX_MEMBERS_PER_SUGGESTION,
            ),
            max_candidates_evaluated: cap(
                self.max_candidates_evaluated,
                Self::HARD_MAX_CANDIDATES_EVALUATED,
            ),
            max_ancestor_depth: cap(self.max_ancestor_depth, Self::HARD_MAX_ANCESTOR_DEPTH),
            max_node_text_bytes: cap(self.max_node_text_bytes, Self::HARD_MAX_NODE_TEXT_BYTES),
            include_singleton: self.include_singleton,
        }
    }
}

impl Default for SuggestRelatedBounds {
    fn default() -> Self {
        Self {
            max_nodes_visited: 10_000,
            max_suggestions: 5,
            max_members_per_suggestion: 200,
            max_candidates_evaluated: 24,
            max_ancestor_depth: 8,
            max_node_text_bytes: 4 * 1024,
            include_singleton: false,
        }
    }
}

/// Input parameters for [`super::suggest_related`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SuggestRelatedRequest {
    /// Example node pinned to its observation revision.
    pub example: ExampleTarget,
    /// Optional CSS selector declaring the subtree boundary. When set, the
    /// example must lie inside a matched subtree and every suggested group
    /// must match exclusively inside that declared subtree.
    pub subtree_scope: Option<String>,
    /// Applied traversal, candidate, and output bounds.
    pub bounds: SuggestRelatedBounds,
}

/// Distinct request-level refusal errors returned by [`super::suggest_related`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SuggestRelatedError {
    /// The example's revision does not match the current snapshot.
    #[error("stale example: expected revision `{}`, actual `{}`", expected.as_str(), actual.as_str())]
    StaleExample {
        /// Revision pinned on the example.
        expected: SnapshotRevision,
        /// Revision of the supplied snapshot.
        actual: SnapshotRevision,
    },
    /// The example CSS selector is empty or invalid syntax.
    #[error("invalid example selector `{selector}`: {reason}")]
    InvalidExampleSelector {
        /// Rejected selector text.
        selector: String,
        /// Human-readable reason.
        reason: String,
    },
    /// The example locator matched zero elements on the snapshot.
    #[error("example not found: {reason}")]
    ExampleNotFound {
        /// Human-readable reason.
        reason: String,
    },
    /// The example CSS selector matched more than one element.
    #[error("ambiguous example selector `{selector}` matched {match_count} nodes (expected 1)")]
    AmbiguousExample {
        /// Ambiguous selector text.
        selector: String,
        /// Number of elements matched on the snapshot.
        match_count: usize,
    },
    /// The declared subtree scope CSS selector is empty or invalid syntax.
    #[error("invalid subtree scope `{selector}`: {reason}")]
    InvalidScope {
        /// Rejected scope selector text.
        selector: String,
        /// Human-readable reason.
        reason: String,
    },
    /// The declared subtree scope matched zero elements on the snapshot.
    #[error("subtree scope `{selector}` matched no elements")]
    ScopeNotFound {
        /// Scope selector that matched nothing.
        selector: String,
    },
    /// The example node lies outside the declared subtree boundary.
    #[error("example lies outside declared subtree `{scope}`")]
    ExampleOutsideSubtree {
        /// Declared subtree scope selector.
        scope: String,
    },
}

/// One node belonging to a verified suggested group (or the example itself).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelatedNode {
    /// 0-based document-order element index within the snapshot.
    pub element_index: ElementIndex,
    /// Lowercase local tag name.
    pub tag: String,
    /// Collapsed visible text preview (bounded by `max_node_text_bytes`).
    pub text: String,
    /// Whether this member is the supplied example element.
    pub is_example: bool,
}

/// Evidence explaining ambiguity among or within returned suggestions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AmbiguityReason {
    /// Multiple reproducible candidate selectors yield distinct member groups.
    MultipleCandidateGroups {
        /// Number of distinct reproducible member sets found.
        distinct_group_count: usize,
    },
    /// One candidate group mixes members from structurally different parent
    /// containers (for example a card list mixed with an unrelated promo).
    MixedContainersInCandidate {
        /// Verified selector exhibiting mixed containers.
        selector: String,
        /// Distinct parent container signatures present in the matched group.
        container_signatures: Vec<String>,
    },
}

/// Summary of ambiguity detected for a [`super::suggest_related`] response.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SuggestionAmbiguity {
    /// `true` when multiple distinct groups or mixed-container groups exist.
    pub is_ambiguous: bool,
    /// Count of distinct reproducible member sets found (before `max_suggestions` truncation).
    pub distinct_group_count: usize,
    /// Structured evidence explaining why the result is ambiguous.
    pub reasons: Vec<AmbiguityReason>,
}

/// Which bound stopped candidate evaluation, traversal, or output early.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuggestTruncation {
    /// Stopped indexing the declared subtree after `limit` elements.
    MaxNodesVisited {
        /// Configured `max_nodes_visited` limit.
        limit: usize,
    },
    /// Stopped evaluating candidates after `limit` selectors.
    MaxCandidatesEvaluated {
        /// Configured `max_candidates_evaluated` limit.
        limit: usize,
    },
    /// Capped returned suggestions at `limit`.
    MaxSuggestions {
        /// Configured `max_suggestions` limit.
        limit: usize,
    },
    /// Capped a suggestion's serialized `members` list at `limit`.
    MaxMembersPerSuggestion {
        /// Configured `max_members_per_suggestion` limit.
        limit: usize,
    },
}

/// One same-snapshot-verified related-node selector suggestion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelatedSuggestion {
    /// Verified CSS selector reproducing the exact group on this snapshot.
    pub selector: VerifiedGroupSelector,
    /// Total number of elements matched by `selector` on the snapshot.
    pub total_matched: usize,
    /// Matched member nodes in document order (capped by `max_members_per_suggestion`).
    pub members: Vec<RelatedNode>,
    /// `true` when `total_matched > members.len()`.
    pub members_truncated: bool,
    /// `true` when matched members have more than one distinct parent container
    /// signature.
    pub heterogeneous_parents: bool,
    /// Sorted deduplicated parent container signatures for the matched group.
    pub container_signatures: Vec<String>,
}

/// Result of [`super::suggest_related`] on one [`crate::selectors::DocumentSnapshot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelatedSuggestionReport {
    /// Revision of the snapshot that was analyzed.
    pub revision: SnapshotRevision,
    /// Resolved example node.
    pub example: RelatedNode,
    /// Reproducible verified suggestions ordered most specific/coherent first.
    pub suggestions: Vec<RelatedSuggestion>,
    /// Ambiguity evidence across and within returned suggestions.
    pub ambiguity: SuggestionAmbiguity,
    /// Number of candidate selectors evaluated against the snapshot.
    pub candidates_evaluated: usize,
    /// Number of candidates omitted because they failed exact reproduction or
    /// crossed the declared subtree boundary.
    pub omitted_unreproducible: usize,
    /// Explicit truncation indicator when any limit was reached.
    pub truncation: Option<SuggestTruncation>,
    /// Applied bounds.
    pub limits: SuggestRelatedBounds,
}
