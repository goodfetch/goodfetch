//! Example-based related-node selector suggestion over one immutable
//! [`DocumentSnapshot`] within a declared subtree boundary (Spec #4756,
//! ticket #4863).

mod candidates;
mod types;

use std::collections::{BTreeSet, HashMap, HashSet};

use dom_query::{NodeId, NodeRef};
use goodfetch_counted_work::{CountedWork, Row};

use super::css::{assign_element_indices, bounded_element_text, class_list, tag_name};
use super::{DocumentSnapshot, ElementIndex, VerifiedGroupSelector};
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
    pub(super) allowed_ids: HashSet<NodeId>,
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
    // 1. Refuse stale examples before any compilation or traversal.
    if !snapshot.matches_revision(&request.example.revision) {
        return Err(SuggestRelatedError::StaleExample {
            expected: request.example.revision.clone(),
            actual: snapshot.revision().clone(),
        });
    }

    // 2. Resolve optional subtree scope and the single unambiguous example.
    let scope_roots = match request.subtree_scope.as_deref() {
        Some(raw) => Some((raw.trim().to_owned(), resolve_scope(snapshot, raw, work)?)),
        None => None,
    };
    let example_node = resolve_example(snapshot, &request.example.locator, request.bounds, work)?;

    // 3. Enforce subtree containment and index allowed subtree nodes.
    let mut truncation = None;
    let resolved_scope = build_resolved_scope(
        scope_roots,
        &example_node,
        request.bounds.max_nodes_visited,
        &mut truncation,
    )?;

    // 4. Synthesize and same-snapshot-verify candidate proposals.
    let proposals = generate_candidates(
        snapshot,
        &example_node,
        resolved_scope.as_ref(),
        request.bounds,
        work,
    );
    let EvaluatedProposals {
        mut verified,
        candidates_evaluated,
        omitted_unreproducible,
    } = evaluate_proposals(
        snapshot,
        example_node.id,
        &proposals,
        resolved_scope.as_ref(),
        request.bounds,
        work,
        &mut truncation,
    );

    verified.sort_by_key(|c| (c.heterogeneous_parents, c.priority, c.node_ids.len()));
    if verified.len() > request.bounds.max_suggestions {
        verified.truncate(request.bounds.max_suggestions);
        truncation.get_or_insert(SuggestTruncation::MaxSuggestions {
            limit: request.bounds.max_suggestions,
        });
    }

    let (example_report, suggestions) = materialize_report(
        snapshot,
        &example_node,
        verified,
        request.bounds,
        &mut truncation,
    );
    let ambiguity = summarize_ambiguity(&suggestions);

    Ok(RelatedSuggestionReport {
        revision: snapshot.revision().clone(),
        example: example_report,
        suggestions,
        ambiguity,
        candidates_evaluated,
        omitted_unreproducible,
        truncation,
        limits: request.bounds,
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
    let (mut allowed_ids, hit_limit) = collect_subtree_ids(&roots, max_nodes_visited);
    if hit_limit {
        truncation.get_or_insert(SuggestTruncation::MaxNodesVisited {
            limit: max_nodes_visited,
        });
    }
    allowed_ids.insert(example_node.id);
    Ok(Some(ResolvedScope {
        raw,
        enclosing_root,
        allowed_ids,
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

fn resolve_scope<'a>(
    snapshot: &DocumentSnapshot<'a>,
    raw: &str,
    work: &CountedWork,
) -> Result<Vec<NodeRef<'a>>, SuggestRelatedError> {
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
    let nodes = snapshot.tree().select_matcher(&matcher).nodes().to_vec();
    if nodes.is_empty() {
        return Err(SuggestRelatedError::ScopeNotFound {
            selector: raw.to_owned(),
        });
    }
    Ok(nodes)
}

fn resolve_example<'a>(
    snapshot: &DocumentSnapshot<'a>,
    locator: &ExampleLocator,
    bounds: SuggestRelatedBounds,
    work: &CountedWork,
) -> Result<NodeRef<'a>, SuggestRelatedError> {
    match locator {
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
            let nodes = snapshot.tree().select_matcher(&matcher).nodes().to_vec();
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
        ExampleLocator::Element(target_idx) => {
            let mut visited = 0usize;
            let mut stack: Vec<NodeRef<'a>> = snapshot.tree().root().children_it(true).collect();
            while let Some(node) = stack.pop() {
                if node.is_element() {
                    if visited == target_idx.0 {
                        return Ok(node);
                    }
                    visited += 1;
                    if visited >= bounds.max_nodes_visited {
                        break;
                    }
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

fn collect_subtree_ids(roots: &[NodeRef<'_>], max_nodes: usize) -> (HashSet<NodeId>, bool) {
    let mut ids = HashSet::new();
    let mut stack: Vec<NodeRef<'_>> = roots.iter().rev().copied().collect();
    let mut hit_limit = false;
    while let Some(node) = stack.pop() {
        if !node.is_element() || !ids.insert(node.id) {
            continue;
        }
        if ids.len() >= max_nodes {
            hit_limit = true;
            break;
        }
        for child in node.children_it(true) {
            if child.is_element() {
                stack.push(child);
            }
        }
    }
    (ids, hit_limit)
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
        && node_ids
            .iter()
            .any(|id| !resolved_scope.allowed_ids.contains(id))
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

fn summarize_ambiguity(suggestions: &[RelatedSuggestion]) -> SuggestionAmbiguity {
    let distinct_group_count = suggestions.len();
    let mut reasons = Vec::new();

    if distinct_group_count > 1 {
        reasons.push(AmbiguityReason::MultipleCandidateGroups {
            distinct_group_count,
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
        distinct_group_count,
        reasons,
    }
}
