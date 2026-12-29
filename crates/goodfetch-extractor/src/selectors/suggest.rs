//! Example-based related-node selector suggestion over one immutable
//! [`DocumentSnapshot`] within a declared subtree boundary (Spec #4756,
//! ticket #4863).

mod candidates;
mod types;

use std::collections::{BTreeSet, HashMap, HashSet};

use dom_query::{Matcher, NodeId, NodeRef};
use goodfetch_counted_work::{CountedWork, Row};

use super::css::{assign_element_indices, bounded_element_text, class_list, tag_name};
use super::{DocumentSnapshot, ElementIndex, SnapshotRevision, VerifiedGroupSelector};
use candidates::generate_candidates;

pub use types::{
    AmbiguityReason, ExampleLocator, ExampleTarget, RelatedNode, RelatedSuggestion,
    RelatedSuggestionReport, SuggestRelatedBounds, SuggestRelatedError, SuggestRelatedRequest,
    SuggestTruncation, SuggestionAmbiguity,
};

/// Maximum classes used in one container/item selector segment.
pub(super) const MAX_GROUP_CLASSES: usize = 2;

pub(super) struct CandidateProposal {
    pub(super) selector: String,
    pub(super) expected_members: Option<Vec<NodeId>>,
    pub(super) priority: u8,
}

struct VerifiedCandidate<'a> {
    selector: VerifiedGroupSelector,
    nodes: Vec<NodeRef<'a>>,
    node_ids: Vec<NodeId>,
    heterogeneous_parents: bool,
    container_signatures: Vec<String>,
    priority: u8,
}

pub(super) struct ResolvedScope<'a> {
    pub(super) raw: String,
    pub(super) enclosing_root: NodeRef<'a>,
    pub(super) root_ids: HashSet<NodeId>,
}

impl ResolvedScope<'_> {
    /// Checks exact subtree containment in O(depth) without truncating large
    /// subtrees or falsely rejecting valid in-subtree elements.
    pub(super) fn contains(&self, node: &NodeRef<'_>) -> bool {
        is_inside_any(node, &self.root_ids)
    }
}

/// Independently verifies that `selector` reproduces `expected_elements` in
/// exact document order on `snapshot`, staying strictly inside optional
/// `subtree_scope`. Returns `None` if invalid or unreproducible.
#[must_use]
pub fn verify_group_selector(
    snapshot: &DocumentSnapshot<'_>,
    selector: &str,
    expected_elements: &[ElementIndex],
    subtree_scope: Option<&str>,
    work: &CountedWork,
) -> Option<VerifiedGroupSelector> {
    let trimmed = selector.trim();
    if trimmed.is_empty() || expected_elements.is_empty() {
        return None;
    }
    let matcher = work.selector(Row::PageSelectorCompilations, trimmed)?;
    let pass1 = snapshot.tree().select_matcher(&matcher).nodes().to_vec();
    if pass1.len() != expected_elements.len() {
        return None;
    }

    if let Some(scope) = subtree_scope {
        let scope_trimmed = scope.trim();
        let scope_matcher = work.selector(Row::PageSelectorCompilations, scope_trimmed)?;
        let scope_roots: HashSet<NodeId> = snapshot
            .tree()
            .select_matcher(&scope_matcher)
            .nodes()
            .iter()
            .map(|n| n.id)
            .collect();
        if scope_roots.is_empty() || pass1.iter().any(|n| !is_inside_any(n, &scope_roots)) {
            return None;
        }
    }

    let target_ids: HashSet<NodeId> = pass1.iter().map(|n| n.id).collect();
    let indices = assign_element_indices(snapshot.tree(), &target_ids);
    let actual_indices: Vec<ElementIndex> = pass1
        .iter()
        .filter_map(|n| indices.get(&n.id).copied())
        .collect();
    if actual_indices != expected_elements {
        return None;
    }

    // Second independent selection on the same snapshot confirms determinism.
    let pass2: Vec<NodeId> = snapshot
        .tree()
        .select_matcher(&matcher)
        .nodes()
        .iter()
        .map(|n| n.id)
        .collect();
    let pass1_ids: Vec<NodeId> = pass1.iter().map(|n| n.id).collect();
    if pass1_ids != pass2 {
        return None;
    }

    Some(VerifiedGroupSelector::from_verified(trimmed.to_owned()))
}

pub(super) enum PreparedExampleLocator {
    Selector { raw: String, matcher: Matcher },
    Element(ElementIndex),
}

pub(super) struct PreparedSuggest {
    scope: Option<(String, String, Matcher)>,
    example: PreparedExampleLocator,
}

pub(super) fn prepare_suggest(
    revision: &SnapshotRevision,
    request: &SuggestRelatedRequest,
    work: &CountedWork,
) -> Result<PreparedSuggest, SuggestRelatedError> {
    // 1. Refuse stale examples before any compilation or HTML parse.
    if &request.example.revision != revision {
        return Err(SuggestRelatedError::StaleExample {
            expected: request.example.revision.clone(),
            actual: revision.clone(),
        });
    }

    // 2. Compile optional subtree scope before parsing HTML.
    let scope = match request.subtree_scope.as_deref() {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(SuggestRelatedError::InvalidScope {
                    selector: raw.to_owned(),
                    reason: "subtree scope selector must not be empty".to_owned(),
                });
            }
            let Some(matcher) = work.selector(Row::PageSelectorCompilations, trimmed) else {
                return Err(SuggestRelatedError::InvalidScope {
                    selector: raw.to_owned(),
                    reason: "invalid CSS selector syntax".to_owned(),
                });
            };
            Some((raw.to_owned(), trimmed.to_owned(), matcher))
        }
    };

    // 3. Compile example CSS selector before parsing HTML.
    let example = match &request.example.locator {
        ExampleLocator::Selector(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(SuggestRelatedError::InvalidExampleSelector {
                    selector: raw.clone(),
                    reason: "example selector must not be empty".to_owned(),
                });
            }
            let Some(matcher) = work.selector(Row::PageSelectorCompilations, trimmed) else {
                return Err(SuggestRelatedError::InvalidExampleSelector {
                    selector: raw.clone(),
                    reason: "invalid CSS selector syntax".to_owned(),
                });
            };
            PreparedExampleLocator::Selector {
                raw: raw.clone(),
                matcher,
            }
        }
        ExampleLocator::Element(idx) => PreparedExampleLocator::Element(*idx),
    };

    Ok(PreparedSuggest { scope, example })
}

/// Suggests reproducible related-node CSS selectors from one supplied example
/// on `snapshot` within its declared subtree boundary.
///
/// # Errors
///
/// Refuses stale examples, invalid or ambiguous example selectors, missing
/// examples, invalid or missing subtree scopes, and examples outside the
/// declared subtree.
pub fn suggest_related(
    snapshot: &DocumentSnapshot<'_>,
    request: &SuggestRelatedRequest,
    work: &CountedWork,
) -> Result<RelatedSuggestionReport, SuggestRelatedError> {
    let prepared = prepare_suggest(snapshot.revision(), request, work)?;
    suggest_related_prepared(snapshot, request, &prepared, work)
}

pub(super) fn suggest_related_prepared(
    snapshot: &DocumentSnapshot<'_>,
    request: &SuggestRelatedRequest,
    prepared: &PreparedSuggest,
    work: &CountedWork,
) -> Result<RelatedSuggestionReport, SuggestRelatedError> {
    let bounds = request.bounds.clamp_to_hard_limits();

    // Resolve optional subtree scope and the single unambiguous example.
    let scope_roots = match &prepared.scope {
        Some((raw, trimmed, matcher)) => {
            let nodes = snapshot.tree().select_matcher(matcher).nodes().to_vec();
            if nodes.is_empty() {
                return Err(SuggestRelatedError::ScopeNotFound {
                    selector: raw.clone(),
                });
            }
            Some((trimmed.clone(), nodes))
        }
        None => None,
    };
    let example_node = resolve_example(snapshot, &prepared.example, bounds)?;

    // Enforce subtree containment and check whether the declared subtree
    // exceeds `max_nodes_visited`.
    let mut truncation = None;
    let resolved_scope = build_resolved_scope(
        scope_roots,
        &example_node,
        bounds.max_nodes_visited,
        &mut truncation,
    )?;

    // Synthesize and same-snapshot-verify candidate proposals, strictly
    // honoring `max_candidates_evaluated` (including 0) before any anchor
    // selector compilations.
    let EvaluatedProposals {
        mut verified,
        candidates_evaluated,
        omitted_unreproducible,
    } = if bounds.max_candidates_evaluated == 0 {
        truncation.get_or_insert(SuggestTruncation::MaxCandidatesEvaluated { limit: 0 });
        EvaluatedProposals {
            verified: Vec::new(),
            candidates_evaluated: 0,
            omitted_unreproducible: 0,
        }
    } else {
        let proposals = generate_candidates(
            snapshot,
            &example_node,
            resolved_scope.as_ref(),
            bounds,
            work,
            &mut truncation,
        );
        evaluate_proposals(
            snapshot,
            example_node.id,
            &proposals,
            resolved_scope.as_ref(),
            bounds,
            work,
            &mut truncation,
        )
    };

    verified.sort_by_key(|c| (c.heterogeneous_parents, c.priority, c.node_ids.len()));
    let total_distinct_groups = verified.len();
    if verified.len() > bounds.max_suggestions {
        verified.truncate(bounds.max_suggestions);
        truncation.get_or_insert(SuggestTruncation::MaxSuggestions {
            limit: bounds.max_suggestions,
        });
    }

    let (example_report, suggestions) =
        materialize_report(snapshot, &example_node, verified, bounds, &mut truncation);
    let ambiguity = summarize_ambiguity(total_distinct_groups, &suggestions);

    Ok(RelatedSuggestionReport {
        revision: snapshot.revision().clone(),
        example: example_report,
        suggestions,
        ambiguity,
        candidates_evaluated,
        omitted_unreproducible,
        truncation,
        limits: bounds,
    })
}

fn build_resolved_scope<'a>(
    scope_roots: Option<(String, Vec<NodeRef<'a>>)>,
    example_node: &NodeRef<'a>,
    max_nodes_visited: usize,
    truncation: &mut Option<SuggestTruncation>,
) -> Result<Option<ResolvedScope<'a>>, SuggestRelatedError> {
    let Some((raw, roots)) = scope_roots else {
        return Ok(None);
    };
    let root_ids: HashSet<NodeId> = roots.iter().map(|n| n.id).collect();
    let Some(enclosing_root) = find_enclosing_root(example_node, &root_ids) else {
        return Err(SuggestRelatedError::ExampleOutsideSubtree { scope: raw });
    };
    if subtree_exceeds_node_limit(&roots, &root_ids, max_nodes_visited) {
        truncation.get_or_insert(SuggestTruncation::MaxNodesVisited {
            limit: max_nodes_visited,
        });
    }
    Ok(Some(ResolvedScope {
        raw,
        enclosing_root,
        root_ids,
    }))
}

struct EvaluatedProposals<'a> {
    verified: Vec<VerifiedCandidate<'a>>,
    candidates_evaluated: usize,
    omitted_unreproducible: usize,
}

fn evaluate_proposals<'a>(
    snapshot: &DocumentSnapshot<'a>,
    example_id: NodeId,
    proposals: &[CandidateProposal],
    scope: Option<&ResolvedScope<'a>>,
    bounds: SuggestRelatedBounds,
    work: &CountedWork,
    truncation: &mut Option<SuggestTruncation>,
) -> EvaluatedProposals<'a> {
    let mut candidates_evaluated = 0usize;
    let mut omitted_unreproducible = 0usize;
    let mut seen_groups: HashSet<Vec<NodeId>> = HashSet::new();
    let mut verified = Vec::new();

    for proposal in proposals {
        if candidates_evaluated >= bounds.max_candidates_evaluated {
            truncation.get_or_insert(SuggestTruncation::MaxCandidatesEvaluated {
                limit: bounds.max_candidates_evaluated,
            });
            break;
        }
        candidates_evaluated += 1;
        match verify_candidate(snapshot, example_id, proposal, scope, bounds, work) {
            CandidateVerdict::Verified(candidate) => {
                if seen_groups.insert(candidate.node_ids.clone()) {
                    verified.push(candidate);
                }
            }
            CandidateVerdict::BelowMinCardinality => {}
            CandidateVerdict::Unreproducible => {
                omitted_unreproducible += 1;
            }
        }
    }

    EvaluatedProposals {
        verified,
        candidates_evaluated,
        omitted_unreproducible,
    }
}

fn materialize_report(
    snapshot: &DocumentSnapshot<'_>,
    example_node: &NodeRef<'_>,
    verified: Vec<VerifiedCandidate<'_>>,
    bounds: SuggestRelatedBounds,
    truncation: &mut Option<SuggestTruncation>,
) -> (RelatedNode, Vec<RelatedSuggestion>) {
    let mut needed_ids = HashSet::new();
    needed_ids.insert(example_node.id);
    for candidate in &verified {
        for node in candidate
            .nodes
            .iter()
            .take(bounds.max_members_per_suggestion)
        {
            needed_ids.insert(node.id);
        }
    }
    let indices: HashMap<NodeId, ElementIndex> =
        assign_element_indices(snapshot.tree(), &needed_ids);

    let example_report = RelatedNode {
        element_index: indices
            .get(&example_node.id)
            .copied()
            .unwrap_or(ElementIndex(0)),
        tag: tag_name(example_node),
        text: bounded_element_text(example_node, bounds.max_node_text_bytes),
        is_example: true,
    };

    let mut suggestions = Vec::with_capacity(verified.len());
    for candidate in verified {
        let total_matched = candidate.nodes.len();
        let members_truncated = total_matched > bounds.max_members_per_suggestion;
        if members_truncated {
            truncation.get_or_insert(SuggestTruncation::MaxMembersPerSuggestion {
                limit: bounds.max_members_per_suggestion,
            });
        }
        let members = candidate
            .nodes
            .iter()
            .take(bounds.max_members_per_suggestion)
            .map(|node| RelatedNode {
                element_index: indices.get(&node.id).copied().unwrap_or(ElementIndex(0)),
                tag: tag_name(node),
                text: bounded_element_text(node, bounds.max_node_text_bytes),
                is_example: node.id == example_node.id,
            })
            .collect();
        suggestions.push(RelatedSuggestion {
            selector: candidate.selector,
            total_matched,
            members,
            members_truncated,
            heterogeneous_parents: candidate.heterogeneous_parents,
            container_signatures: candidate.container_signatures,
        });
    }
    (example_report, suggestions)
}

fn resolve_example<'a>(
    snapshot: &DocumentSnapshot<'a>,
    locator: &PreparedExampleLocator,
    bounds: SuggestRelatedBounds,
) -> Result<NodeRef<'a>, SuggestRelatedError> {
    match locator {
        PreparedExampleLocator::Selector { raw, matcher } => {
            let nodes = snapshot.tree().select_matcher(matcher).nodes().to_vec();
            match nodes.len() {
                0 => Err(SuggestRelatedError::ExampleNotFound {
                    reason: format!("selector `{raw}` matched no elements"),
                }),
                1 => Ok(nodes[0]),
                match_count => Err(SuggestRelatedError::AmbiguousExample {
                    selector: raw.clone(),
                    match_count,
                }),
            }
        }
        PreparedExampleLocator::Element(target_idx) => {
            let mut visited = 0usize;
            let mut stack: Vec<NodeRef<'a>> = snapshot.tree().root().children_it(true).collect();
            while let Some(node) = stack.pop() {
                if node.is_element() {
                    if visited >= bounds.max_nodes_visited {
                        break;
                    }
                    if visited == target_idx.0 {
                        return Ok(node);
                    }
                    visited += 1;
                    stack.extend(node.children_it(true));
                }
            }
            Err(SuggestRelatedError::ExampleNotFound {
                reason: format!("element index {} not found within bounds", target_idx.0),
            })
        }
    }
}

fn is_inside_any(node: &NodeRef<'_>, roots: &HashSet<NodeId>) -> bool {
    find_enclosing_root(node, roots).is_some()
}

fn find_enclosing_root<'a>(node: &NodeRef<'a>, roots: &HashSet<NodeId>) -> Option<NodeRef<'a>> {
    let mut cursor = Some(*node);
    while let Some(current) = cursor {
        if roots.contains(&current.id) {
            return Some(current);
        }
        cursor = current.parent();
    }
    None
}

/// Returns `true` strictly when the deduplicated element subtree(s) under
/// `roots` contain more than `max_nodes` elements, checking before accepting
/// each element so exact-size subtrees never report false truncation.
fn subtree_exceeds_node_limit(
    roots: &[NodeRef<'_>],
    root_ids: &HashSet<NodeId>,
    max_nodes: usize,
) -> bool {
    let mut stack: Vec<(NodeRef<'_>, bool)> = Vec::new();
    for root in roots.iter().rev() {
        // Skip nested scope roots already covered by an ancestor root.
        let mut parent = root.parent();
        let mut nested = false;
        while let Some(ancestor) = parent {
            if root_ids.contains(&ancestor.id) {
                nested = true;
                break;
            }
            parent = ancestor.parent();
        }
        if !nested && root.is_element() {
            stack.push((*root, false));
        }
    }

    let mut visited = 0usize;
    while let Some((node, walk_siblings)) = stack.pop() {
        if walk_siblings && let Some(next_sibling) = node.next_element_sibling() {
            stack.push((next_sibling, true));
        }
        if !node.is_element() {
            continue;
        }
        if visited >= max_nodes {
            return true;
        }
        visited += 1;
        if let Some(first_child) = node.first_element_child() {
            stack.push((first_child, true));
        }
    }
    false
}

enum CandidateVerdict<'a> {
    Verified(VerifiedCandidate<'a>),
    BelowMinCardinality,
    Unreproducible,
}

fn verify_candidate<'a>(
    snapshot: &DocumentSnapshot<'a>,
    example_id: NodeId,
    proposal: &CandidateProposal,
    scope: Option<&ResolvedScope<'a>>,
    bounds: SuggestRelatedBounds,
    work: &CountedWork,
) -> CandidateVerdict<'a> {
    let Some(matcher) = work.selector(Row::PageSelectorCompilations, &proposal.selector) else {
        return CandidateVerdict::Unreproducible;
    };
    let nodes = snapshot.tree().select_matcher(&matcher).nodes().to_vec();
    let node_ids: Vec<NodeId> = nodes.iter().map(|n| n.id).collect();

    if !node_ids.contains(&example_id) {
        return CandidateVerdict::Unreproducible;
    }

    if let Some(resolved_scope) = scope
        && nodes.iter().any(|node| !resolved_scope.contains(node))
    {
        return CandidateVerdict::Unreproducible;
    }

    if let Some(expected) = &proposal.expected_members
        && &node_ids != expected
    {
        return CandidateVerdict::Unreproducible;
    }

    let min_members = if bounds.include_singleton { 1 } else { 2 };
    if node_ids.len() < min_members {
        return CandidateVerdict::BelowMinCardinality;
    }

    let reselected: Vec<NodeId> = snapshot
        .tree()
        .select_matcher(&matcher)
        .nodes()
        .iter()
        .map(|n| n.id)
        .collect();
    if reselected != node_ids {
        return CandidateVerdict::Unreproducible;
    }

    let container_signatures = collect_container_signatures(&nodes);
    let heterogeneous_parents = container_signatures.len() > 1;

    CandidateVerdict::Verified(VerifiedCandidate {
        selector: VerifiedGroupSelector::from_verified(proposal.selector.clone()),
        nodes,
        node_ids,
        heterogeneous_parents,
        container_signatures,
        priority: proposal.priority,
    })
}

fn collect_container_signatures(nodes: &[NodeRef<'_>]) -> Vec<String> {
    let mut signatures = BTreeSet::new();
    for node in nodes {
        let sig = node
            .parent()
            .filter(NodeRef::is_element)
            .map_or_else(|| "<root>".to_owned(), |parent| compact_signature(&parent));
        signatures.insert(sig);
    }
    signatures.into_iter().collect()
}

fn compact_signature(node: &NodeRef<'_>) -> String {
    let tag = tag_name(node);
    let classes = class_list(node);
    if classes.is_empty() {
        tag
    } else {
        let mut out = tag;
        for cls in classes.iter().take(MAX_GROUP_CLASSES) {
            out.push('.');
            out.push_str(cls);
        }
        out
    }
}

fn summarize_ambiguity(
    total_distinct_groups: usize,
    suggestions: &[RelatedSuggestion],
) -> SuggestionAmbiguity {
    let mut reasons = Vec::new();

    if total_distinct_groups > 1 {
        reasons.push(AmbiguityReason::MultipleCandidateGroups {
            distinct_group_count: total_distinct_groups,
        });
    }

    for suggestion in suggestions {
        if suggestion.heterogeneous_parents {
            reasons.push(AmbiguityReason::MixedContainersInCandidate {
                selector: suggestion.selector.as_str().to_owned(),
                container_signatures: suggestion.container_signatures.clone(),
            });
        }
    }

    SuggestionAmbiguity {
        is_ambiguous: !reasons.is_empty(),
        distinct_group_count: total_distinct_groups,
        reasons,
    }
}
