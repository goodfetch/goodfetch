//! Structural candidate selector generation for [`super::suggest_related`]:
//! repeating containers with relative paths, direct repeating siblings, and
//! subtree/landmark-scoped broad candidates.

use std::collections::HashSet;

use dom_query::{NodeId, NodeRef};
use goodfetch_counted_work::CountedWork;

use super::super::DocumentSnapshot;
use super::super::css::{
    STABLE_ATTRS, class_list, escape_css_ident, is_valid_tag_name, nth_of_type, semantic_segment,
    synthesize_unique_selector, tag_name, usable_id,
};
use super::super::locate::{LocateTextBounds, MatchSelector};
use super::{CandidateProposal, MAX_GROUP_CLASSES, ResolvedScope, SuggestRelatedBounds};

struct ProposalCollector {
    proposals: Vec<CandidateProposal>,
    seen: HashSet<String>,
}

impl ProposalCollector {
    fn new() -> Self {
        Self {
            proposals: Vec::new(),
            seen: HashSet::new(),
        }
    }

    fn push(&mut self, selector: String, expected_members: Option<Vec<NodeId>>, priority: u8) {
        let selector = if selector.trim().len() == selector.len() {
            selector
        } else {
            selector.trim().to_owned()
        };
        if !selector.is_empty() && self.seen.insert(selector.clone()) {
            self.proposals.push(CandidateProposal {
                selector,
                expected_members,
                priority,
            });
        }
    }

    fn into_vec(self) -> Vec<CandidateProposal> {
        self.proposals
    }
}

/// Synthesizes ordered candidate proposals around `example` within optional
/// `scope` and `bounds`.
pub(super) fn generate_candidates<'a>(
    snapshot: &DocumentSnapshot<'a>,
    example: &NodeRef<'a>,
    scope: Option<&ResolvedScope<'a>>,
    bounds: SuggestRelatedBounds,
    work: &CountedWork,
) -> Vec<CandidateProposal> {
    let example_tag = tag_name(example);
    if !is_valid_tag_name(&example_tag) {
        return Vec::new();
    }

    let mut collector = ProposalCollector::new();
    push_repeating_container_candidates(snapshot, example, scope, bounds, work, &mut collector);
    push_direct_sibling_candidates(snapshot, example, &example_tag, scope, work, &mut collector);
    push_scoped_broad_candidates(snapshot, example, &example_tag, scope, work, &mut collector);
    collector.into_vec()
}

fn push_repeating_container_candidates<'a>(
    snapshot: &DocumentSnapshot<'a>,
    example: &NodeRef<'a>,
    scope: Option<&ResolvedScope<'a>>,
    bounds: SuggestRelatedBounds,
    work: &CountedWork,
    collector: &mut ProposalCollector,
) {
    let scope_hint = scope.map(|s| s.raw.as_str());
    let scope_root_id = scope.map(|s| s.enclosing_root.id);
    let mut path_from_example: Vec<NodeRef<'a>> = vec![*example];
    let mut cursor = example.parent();

    while path_from_example.len() <= bounds.max_ancestor_depth {
        let Some(item) = cursor else {
            break;
        };
        if !item.is_element() {
            break;
        }
        let Some(container) = item.parent().filter(NodeRef::is_element) else {
            break;
        };

        let item_tag = tag_name(&item);
        let container_inside_scope = scope.is_none_or(|s| s.allowed_ids.contains(&container.id));
        if container_inside_scope && is_valid_tag_name(&item_tag) {
            emit_container_level_proposals(
                snapshot,
                &container,
                &item,
                &item_tag,
                &path_from_example,
                scope_hint,
                work,
                collector,
            );
        }

        if scope_root_id == Some(item.id) {
            break;
        }
        path_from_example.push(item);
        cursor = item.parent();
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper passing borrowed snapshot, container/item nodes, path, scope, work, and collector"
)]
fn emit_container_level_proposals<'a>(
    snapshot: &DocumentSnapshot<'a>,
    container: &NodeRef<'a>,
    item: &NodeRef<'a>,
    item_tag: &str,
    path_from_example: &[NodeRef<'a>],
    scope_hint: Option<&str>,
    work: &CountedWork,
    collector: &mut ProposalCollector,
) {
    let matching_siblings: Vec<NodeRef<'a>> = container
        .element_children()
        .into_iter()
        .filter(|child| tag_name(child) == item_tag)
        .collect();
    if matching_siblings.len() < 2 {
        return;
    }

    let rel_semantic = build_relative_path(path_from_example, false);
    let rel_positional = build_relative_path(path_from_example, true);
    let item_with_classes = tag_with_classes(item, MAX_GROUP_CLASSES);
    let container_anchor = unique_anchor_for(snapshot, container, scope_hint, work);

    let item_classes = class_list(item);
    let class_siblings: Vec<NodeRef<'a>> = if item_classes.is_empty() {
        matching_siblings.clone()
    } else {
        matching_siblings
            .iter()
            .copied()
            .filter(|sib| {
                let sib_classes = class_list(sib);
                item_classes
                    .iter()
                    .take(MAX_GROUP_CLASSES)
                    .all(|c| sib_classes.contains(c))
            })
            .collect()
    };

    if let Some(anchor) = &container_anchor {
        let expected_class = expected_descendants(&class_siblings, path_from_example, false);
        collector.push(
            format!("{anchor} > {item_with_classes} > {rel_semantic}"),
            expected_class,
            0,
        );
        if item_with_classes != item_tag {
            let expected_tag = expected_descendants(&matching_siblings, path_from_example, false);
            collector.push(
                format!("{anchor} > {item_tag} > {rel_semantic}"),
                expected_tag,
                1,
            );
        }
        if rel_positional != rel_semantic {
            let expected_pos = expected_descendants(&matching_siblings, path_from_example, true);
            collector.push(
                format!("{anchor} > {item_tag} > {rel_positional}"),
                expected_pos,
                1,
            );
        }
    } else {
        // Unanchored repeating container candidate: routed through the verifier
        // so boundary-leaking candidates are explicitly omitted and counted.
        let container_seg = semantic_segment(container);
        collector.push(
            format!("{container_seg} > {item_with_classes} > {rel_semantic}"),
            None,
            1,
        );
    }

    if let Some(scope_sel) = scope_hint {
        collector.push(
            format!("{scope_sel} {item_with_classes} > {rel_semantic}"),
            None,
            1,
        );
    }
}

fn push_direct_sibling_candidates<'a>(
    snapshot: &DocumentSnapshot<'a>,
    example: &NodeRef<'a>,
    example_tag: &str,
    scope: Option<&ResolvedScope<'a>>,
    work: &CountedWork,
    collector: &mut ProposalCollector,
) {
    let Some(parent) = example.parent().filter(NodeRef::is_element) else {
        return;
    };
    if !scope.is_none_or(|s| s.allowed_ids.contains(&parent.id)) {
        return;
    }
    let same_tag_siblings: Vec<NodeRef<'a>> = parent
        .element_children()
        .into_iter()
        .filter(|child| tag_name(child) == example_tag)
        .collect();
    if same_tag_siblings.len() < 2 {
        return;
    }
    let scope_hint = scope.map(|s| s.raw.as_str());
    let Some(parent_anchor) = unique_anchor_for(snapshot, &parent, scope_hint, work) else {
        return;
    };

    let ex_classes = tag_with_classes(example, MAX_GROUP_CLASSES);
    if ex_classes != example_tag {
        let classes = class_list(example);
        let expected: Vec<NodeId> = same_tag_siblings
            .iter()
            .filter(|sib| {
                let sib_classes = class_list(sib);
                classes
                    .iter()
                    .take(MAX_GROUP_CLASSES)
                    .all(|c| sib_classes.contains(c))
            })
            .map(|n| n.id)
            .collect();
        collector.push(format!("{parent_anchor} > {ex_classes}"), Some(expected), 0);
    }
    let expected_all: Vec<NodeId> = same_tag_siblings.iter().map(|n| n.id).collect();
    collector.push(
        format!("{parent_anchor} > {example_tag}"),
        Some(expected_all),
        1,
    );
}

fn push_scoped_broad_candidates<'a>(
    snapshot: &DocumentSnapshot<'a>,
    example: &NodeRef<'a>,
    example_tag: &str,
    scope: Option<&ResolvedScope<'a>>,
    work: &CountedWork,
    collector: &mut ProposalCollector,
) {
    let broad_prefix = scope.map(|s| s.raw.clone()).or_else(|| {
        find_landmark_ancestor(example)
            .and_then(|landmark| unique_anchor_for(snapshot, &landmark, None, work))
    });

    let ex_classes = class_list(example);
    if let Some(prefix) = &broad_prefix {
        if !ex_classes.is_empty() {
            collector.push(
                format!("{prefix} {}", tag_with_classes(example, MAX_GROUP_CLASSES)),
                None,
                2,
            );
            if ex_classes.len() > 1 {
                collector.push(
                    format!(
                        "{prefix} {example_tag}.{}",
                        escape_css_ident(&ex_classes[0])
                    ),
                    None,
                    2,
                );
            }
        }
        for &attr in STABLE_ATTRS {
            if example.attr(attr).is_some() {
                collector.push(
                    format!("{prefix} {example_tag}[{}]", escape_css_ident(attr)),
                    None,
                    2,
                );
                break;
            }
        }
        collector.push(format!("{prefix} {example_tag}"), None, 3);
    } else if !ex_classes.is_empty() {
        collector.push(tag_with_classes(example, MAX_GROUP_CLASSES), None, 3);
    }
}

fn tag_with_classes(node: &NodeRef<'_>, max_classes: usize) -> String {
    let tag = tag_name(node);
    let classes = class_list(node);
    if classes.is_empty() || max_classes == 0 {
        return tag;
    }
    let mut out = tag;
    for cls in classes.iter().take(max_classes) {
        out.push('.');
        out.push_str(&escape_css_ident(cls));
    }
    out
}

fn unique_anchor_for(
    snapshot: &DocumentSnapshot<'_>,
    node: &NodeRef<'_>,
    scope_hint: Option<&str>,
    work: &CountedWork,
) -> Option<String> {
    let bounds = LocateTextBounds {
        max_selector_depth: 6,
        max_selector_candidates: 8,
        allow_positional_selectors: true,
        ..LocateTextBounds::default()
    };
    match synthesize_unique_selector(snapshot, node, scope_hint, &bounds, work) {
        MatchSelector::Unique(verified) => Some(verified.as_str().to_owned()),
        MatchSelector::NotUnique(_) => None,
    }
}

fn build_relative_path(path_from_example: &[NodeRef<'_>], positional: bool) -> String {
    let mut segments = Vec::with_capacity(path_from_example.len());
    for node in path_from_example.iter().rev() {
        if positional {
            let tag = tag_name(node);
            let (pos, has_siblings) = nth_of_type(node, &tag);
            if has_siblings {
                segments.push(format!("{tag}:nth-of-type({pos})"));
            } else {
                segments.push(tag);
            }
        } else {
            segments.push(tag_with_classes(node, MAX_GROUP_CLASSES));
        }
    }
    segments.join(" > ")
}

/// Computes the expected descendant `NodeId`s across `siblings` by following
/// the exact child steps mirrored from `path_from_example` (reverse order).
fn expected_descendants(
    siblings: &[NodeRef<'_>],
    path_from_example: &[NodeRef<'_>],
    positional: bool,
) -> Option<Vec<NodeId>> {
    let mut current: Vec<NodeRef<'_>> = siblings.to_vec();
    for step_node in path_from_example.iter().rev() {
        let step_tag = tag_name(step_node);
        let step_classes = class_list(step_node);
        let (step_pos, step_has_siblings) = nth_of_type(step_node, &step_tag);
        let mut next = Vec::new();
        for parent in current {
            let mut same_tag_index = 0usize;
            for child in parent.element_children() {
                if tag_name(&child) != step_tag {
                    continue;
                }
                same_tag_index += 1;
                let matches = if positional {
                    !step_has_siblings || same_tag_index == step_pos
                } else if step_classes.is_empty() {
                    true
                } else {
                    let child_classes = class_list(&child);
                    step_classes
                        .iter()
                        .take(MAX_GROUP_CLASSES)
                        .all(|c| child_classes.contains(c))
                };
                if matches {
                    next.push(child);
                }
            }
        }
        current = next;
    }
    let ids: Vec<NodeId> = current.into_iter().map(|n| n.id).collect();
    if ids.is_empty() { None } else { Some(ids) }
}

fn find_landmark_ancestor<'a>(node: &NodeRef<'a>) -> Option<NodeRef<'a>> {
    let mut cursor = node.parent();
    while let Some(ancestor) = cursor {
        if !ancestor.is_element() {
            break;
        }
        let tag = tag_name(&ancestor);
        if usable_id(&ancestor).is_some()
            || matches!(
                tag.as_str(),
                "main" | "article" | "section" | "table" | "ul" | "ol" | "form"
            )
        {
            return Some(ancestor);
        }
        cursor = ancestor.parent();
    }
    None
}
