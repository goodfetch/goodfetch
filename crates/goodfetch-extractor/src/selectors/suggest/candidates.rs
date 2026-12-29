//! Structural candidate selector generation for [`super::suggest_related`]:
//! repeating containers with relative paths, direct repeating siblings, and
//! subtree/landmark-scoped broad candidates, strictly bounded against
//! `max_candidates_evaluated` and `max_nodes_visited`.

use std::collections::HashSet;

use dom_query::{NodeId, NodeRef};
use goodfetch_counted_work::CountedWork;

use super::super::DocumentSnapshot;
use super::super::css::{
    MatchSelector, STABLE_ATTRS, UniqueSelectorBounds, class_list, escape_css_ident,
    is_valid_tag_name, nth_of_type, semantic_segment, synthesize_unique_selector_with_count,
    tag_name, usable_id,
};
use super::{
    CandidateProposal, MAX_GROUP_CLASSES, ResolvedScope, SuggestRelatedBounds, SuggestTruncation,
};

struct ProposalCollector {
    proposals: Vec<CandidateProposal>,
    seen: HashSet<String>,
    /// Keep at most `max_candidates_evaluated + 1` proposals so evaluation can
    /// fill its full budget and still detect whether further proposals existed.
    max_proposals: usize,
}

impl ProposalCollector {
    fn new(max_candidates_evaluated: usize) -> Self {
        Self {
            proposals: Vec::new(),
            seen: HashSet::new(),
            max_proposals: max_candidates_evaluated.saturating_add(1),
        }
    }

    fn is_full(&self) -> bool {
        self.proposals.len() >= self.max_proposals
    }

    fn push(&mut self, selector: String, expected_members: Option<Vec<NodeId>>, priority: u8) {
        if self.is_full() {
            return;
        }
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

struct CandidateBuilder<'a, 'b> {
    snapshot: &'b DocumentSnapshot<'a>,
    scope: Option<&'b ResolvedScope<'a>>,
    bounds: SuggestRelatedBounds,
    work: &'b CountedWork,
    anchor_query_budget: usize,
    remaining_node_visits: usize,
    node_limit_hit: bool,
    collector: ProposalCollector,
}

impl<'a, 'b> CandidateBuilder<'a, 'b> {
    fn new(
        snapshot: &'b DocumentSnapshot<'a>,
        scope: Option<&'b ResolvedScope<'a>>,
        bounds: SuggestRelatedBounds,
        work: &'b CountedWork,
    ) -> Self {
        Self {
            snapshot,
            scope,
            bounds,
            work,
            // Bound anchor synthesis queries as a small multiple of
            // `max_candidates_evaluated` so deep ancestor chains cannot bypass
            // the candidate budget with hidden full-DOM selector compilations.
            anchor_query_budget: bounds.max_candidates_evaluated.saturating_mul(2),
            remaining_node_visits: bounds.max_nodes_visited,
            node_limit_hit: false,
            collector: ProposalCollector::new(bounds.max_candidates_evaluated),
        }
    }

    fn scope_hint(&self) -> Option<&'b str> {
        self.scope.map(|s| s.raw.as_str())
    }

    fn consume_node_visit(&mut self) -> bool {
        if self.remaining_node_visits == 0 {
            self.node_limit_hit = true;
            return false;
        }
        self.remaining_node_visits -= 1;
        true
    }

    fn unique_anchor_for(
        &mut self,
        node: &NodeRef<'_>,
        scope_hint: Option<&str>,
    ) -> Option<String> {
        if self.anchor_query_budget == 0 {
            return None;
        }
        let bounds = UniqueSelectorBounds {
            max_selector_depth: 6,
            max_selector_candidates: self.anchor_query_budget.min(8),
            allow_positional_selectors: true,
        };
        let (result, tried) = synthesize_unique_selector_with_count(
            self.snapshot,
            node,
            scope_hint,
            &bounds,
            self.work,
        );
        self.anchor_query_budget = self.anchor_query_budget.saturating_sub(tried);
        match result {
            MatchSelector::Unique(verified) => Some(verified.as_str().to_owned()),
            MatchSelector::NotUnique(_) => None,
        }
    }

    fn collect_matching_children(
        &mut self,
        parent: &NodeRef<'a>,
        expected_tag: &str,
    ) -> (Vec<NodeRef<'a>>, bool) {
        let mut matched = Vec::new();
        let mut child = parent.first_element_child();
        while let Some(el) = child {
            if !self.consume_node_visit() {
                return (matched, true);
            }
            if tag_name(&el) == expected_tag {
                matched.push(el);
            }
            child = el.next_element_sibling();
        }
        (matched, false)
    }

    fn push_repeating_container_candidates(&mut self, example: &NodeRef<'a>) {
        let scope_root_id = self.scope.map(|s| s.enclosing_root.id);
        let mut path_from_example: Vec<NodeRef<'a>> = vec![*example];
        let mut cursor = example.parent();

        while path_from_example.len() <= self.bounds.max_ancestor_depth && !self.collector.is_full()
        {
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
            let container_inside_scope = self.scope.is_none_or(|s| s.contains(&container));
            if container_inside_scope && is_valid_tag_name(&item_tag) {
                self.emit_container_level_proposals(
                    &container,
                    &item,
                    &item_tag,
                    &path_from_example,
                );
            }

            if scope_root_id == Some(item.id) {
                break;
            }
            path_from_example.push(item);
            cursor = item.parent();
        }
    }

    fn emit_container_level_proposals(
        &mut self,
        container: &NodeRef<'a>,
        item: &NodeRef<'a>,
        item_tag: &str,
        path_from_example: &[NodeRef<'a>],
    ) {
        if self.collector.is_full() {
            return;
        }
        let (matching_siblings, siblings_truncated) =
            self.collect_matching_children(container, item_tag);
        if matching_siblings.len() < 2 {
            return;
        }

        let scope_hint = self.scope_hint();
        let rel_semantic = build_relative_path(path_from_example, false);
        let rel_positional = build_relative_path(path_from_example, true);
        let item_with_classes = tag_with_classes(item, MAX_GROUP_CLASSES);
        let container_anchor = self.unique_anchor_for(container, scope_hint);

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
            if !self.collector.is_full() {
                let expected_class = if siblings_truncated {
                    None
                } else {
                    self.expected_descendants(&class_siblings, path_from_example, false)
                };
                self.collector.push(
                    format!("{anchor} > {item_with_classes} > {rel_semantic}"),
                    expected_class,
                    0,
                );
            }
            if !self.collector.is_full() && item_with_classes != item_tag {
                let expected_tag = if siblings_truncated {
                    None
                } else {
                    self.expected_descendants(&matching_siblings, path_from_example, false)
                };
                self.collector.push(
                    format!("{anchor} > {item_tag} > {rel_semantic}"),
                    expected_tag,
                    1,
                );
            }
            if !self.collector.is_full() && rel_positional != rel_semantic {
                let expected_pos = if siblings_truncated {
                    None
                } else {
                    self.expected_descendants(&matching_siblings, path_from_example, true)
                };
                self.collector.push(
                    format!("{anchor} > {item_tag} > {rel_positional}"),
                    expected_pos,
                    1,
                );
            }
        } else {
            // Unanchored repeating container candidate: routed through the verifier
            // so boundary-leaking candidates are explicitly omitted and counted.
            let container_seg = semantic_segment(container);
            self.collector.push(
                format!("{container_seg} > {item_with_classes} > {rel_semantic}"),
                None,
                1,
            );
        }

        if let Some(scope_sel) = scope_hint.filter(|s| !s.contains(',')) {
            self.collector.push(
                format!("{scope_sel} {item_with_classes} > {rel_semantic}"),
                None,
                1,
            );
        }
    }

    fn push_direct_sibling_candidates(&mut self, example: &NodeRef<'a>, example_tag: &str) {
        if self.collector.is_full() {
            return;
        }
        let Some(parent) = example.parent().filter(NodeRef::is_element) else {
            return;
        };
        if !self.scope.is_none_or(|s| s.contains(&parent)) {
            return;
        }
        let (same_tag_siblings, siblings_truncated) =
            self.collect_matching_children(&parent, example_tag);
        if same_tag_siblings.len() < 2 {
            return;
        }
        let scope_hint = self.scope_hint();
        let Some(parent_anchor) = self.unique_anchor_for(&parent, scope_hint) else {
            return;
        };

        let ex_classes = tag_with_classes(example, MAX_GROUP_CLASSES);
        if ex_classes != example_tag {
            let expected = if siblings_truncated {
                None
            } else {
                let classes = class_list(example);
                Some(
                    same_tag_siblings
                        .iter()
                        .filter(|sib| {
                            let sib_classes = class_list(sib);
                            classes
                                .iter()
                                .take(MAX_GROUP_CLASSES)
                                .all(|c| sib_classes.contains(c))
                        })
                        .map(|n| n.id)
                        .collect(),
                )
            };
            self.collector
                .push(format!("{parent_anchor} > {ex_classes}"), expected, 0);
        }
        let expected_all = if siblings_truncated {
            None
        } else {
            Some(same_tag_siblings.iter().map(|n| n.id).collect())
        };
        self.collector
            .push(format!("{parent_anchor} > {example_tag}"), expected_all, 1);
    }

    fn push_scoped_broad_candidates(&mut self, example: &NodeRef<'a>, example_tag: &str) {
        if self.collector.is_full() {
            return;
        }
        let broad_prefix = self
            .scope
            .map(|s| s.raw.clone())
            .filter(|s| !s.contains(','))
            .or_else(|| {
                self.scope
                    .and_then(|s| self.unique_anchor_for(&s.enclosing_root, None))
            })
            .or_else(|| {
                find_landmark_ancestor(example)
                    .and_then(|landmark| self.unique_anchor_for(&landmark, None))
            });

        let ex_classes = class_list(example);
        if let Some(prefix) = &broad_prefix {
            if !ex_classes.is_empty() {
                self.collector.push(
                    format!("{prefix} {}", tag_with_classes(example, MAX_GROUP_CLASSES)),
                    None,
                    2,
                );
                if ex_classes.len() > 1 {
                    self.collector.push(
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
                    self.collector.push(
                        format!("{prefix} {example_tag}[{}]", escape_css_ident(attr)),
                        None,
                        2,
                    );
                    break;
                }
            }
            self.collector
                .push(format!("{prefix} {example_tag}"), None, 3);
        } else if !ex_classes.is_empty() {
            self.collector
                .push(tag_with_classes(example, MAX_GROUP_CLASSES), None, 3);
        }
    }

    /// Computes the expected descendant `NodeId`s across `siblings` by following
    /// the exact child steps mirrored from `path_from_example` (reverse order),
    /// bounded by `remaining_node_visits`. Returns `None` if truncated so valid
    /// selectors are verified cleanly instead of rejected against a partial set.
    fn expected_descendants(
        &mut self,
        siblings: &[NodeRef<'a>],
        path_from_example: &[NodeRef<'a>],
        positional: bool,
    ) -> Option<Vec<NodeId>> {
        let mut current: Vec<NodeRef<'a>> = siblings.to_vec();
        for step_node in path_from_example.iter().rev() {
            let step_tag = tag_name(step_node);
            let step_classes = class_list(step_node);
            let (step_pos, step_has_siblings) = nth_of_type(step_node, &step_tag);
            let mut next = Vec::new();
            for parent in current {
                let mut same_tag_index = 0usize;
                let mut child = parent.first_element_child();
                while let Some(el) = child {
                    if !self.consume_node_visit() {
                        return None;
                    }
                    if tag_name(&el) == step_tag {
                        same_tag_index += 1;
                        let matches = if positional {
                            !step_has_siblings || same_tag_index == step_pos
                        } else if step_classes.is_empty() {
                            true
                        } else {
                            let child_classes = class_list(&el);
                            step_classes
                                .iter()
                                .take(MAX_GROUP_CLASSES)
                                .all(|c| child_classes.contains(c))
                        };
                        if matches {
                            next.push(el);
                        }
                    }
                    child = el.next_element_sibling();
                }
            }
            current = next;
        }
        let ids: Vec<NodeId> = current.into_iter().map(|n| n.id).collect();
        if ids.is_empty() { None } else { Some(ids) }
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
    truncation: &mut Option<SuggestTruncation>,
) -> Vec<CandidateProposal> {
    let example_tag = tag_name(example);
    if !is_valid_tag_name(&example_tag) || bounds.max_candidates_evaluated == 0 {
        return Vec::new();
    }

    let mut builder = CandidateBuilder::new(snapshot, scope, bounds, work);
    builder.push_repeating_container_candidates(example);
    builder.push_direct_sibling_candidates(example, &example_tag);
    builder.push_scoped_broad_candidates(example, &example_tag);
    if builder.node_limit_hit {
        truncation.get_or_insert(SuggestTruncation::MaxNodesVisited {
            limit: bounds.max_nodes_visited,
        });
    }
    builder.collector.into_vec()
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
