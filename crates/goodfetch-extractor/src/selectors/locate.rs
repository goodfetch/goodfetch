//! Bounded iterative deepest literal/regex text matching over one immutable
//! [`DocumentSnapshot`] (Spec #4756, ticket #4862).

use std::collections::{HashMap, HashSet};

use dom_query::{Matcher, NodeId, NodeRef};
use goodfetch_counted_work::{CountedWork, Row};
use regex::Regex;

use super::css::{
    CollapsedText, CollapsedTextBuilder, UniqueSelectorBounds, assign_element_indices,
    is_skipped_text_tag, synthesize_unique_selector, tag_name,
};
pub use super::css::{MatchSelector, UniqueSelectorFailure, UniqueSelectorFailureReason};
use super::{DocumentSnapshot, ElementIndex, SnapshotRevision};
use crate::whitespace::collapsed;

/// Literal or regular-expression text query for [`locate_text`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextQuery {
    /// Case-sensitive or case-insensitive literal substring match on collapsed
    /// element text.
    Literal {
        /// Non-empty literal substring to locate.
        needle: String,
        /// When `false`, matches text case-insensitively without compiling a
        /// regular expression.
        case_sensitive: bool,
    },
    /// Regular expression compiled once outside traversal via
    /// [`CountedWork::regex`].
    Regex {
        /// Non-empty regular expression pattern.
        pattern: String,
    },
}

/// Traversal, result, and selector-synthesis limits for [`locate_text`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocateTextBounds {
    /// Maximum elements visited during the bounded traversal.
    pub max_nodes_visited: usize,
    /// Maximum element nesting depth traversed relative to each scope root.
    pub max_depth: usize,
    /// Maximum deepest matches returned in document order.
    pub max_matches: usize,
    /// Maximum text bytes accumulated per element when checking matches.
    pub max_node_text_bytes: usize,
    /// Maximum ancestor hops allowed when synthesizing a unique CSS selector.
    pub max_selector_depth: usize,
    /// Maximum candidate selectors compiled/verified per matched node.
    pub max_selector_candidates: usize,
    /// Whether positional `:nth-of-type(...)` steps may be used when semantic
    /// attributes/classes alone are not unique.
    pub allow_positional_selectors: bool,
}

impl LocateTextBounds {
    /// Hard safety ceiling on visited elements regardless of caller input.
    pub const HARD_MAX_NODES_VISITED: usize = 100_000;
    /// Hard safety ceiling on traversal depth regardless of caller input.
    pub const HARD_MAX_DEPTH: usize = 512;
    /// Hard safety ceiling on returned matches regardless of caller input.
    pub const HARD_MAX_MATCHES: usize = 1_000;
    /// Hard safety ceiling on accumulated bytes per element regardless of caller input.
    pub const HARD_MAX_NODE_TEXT_BYTES: usize = 256 * 1024;
    /// Hard safety ceiling on ancestor hops during selector synthesis regardless of caller input.
    pub const HARD_MAX_SELECTOR_DEPTH: usize = 32;
    /// Hard safety ceiling on verified candidate selectors per match regardless of caller input.
    pub const HARD_MAX_SELECTOR_CANDIDATES: usize = 64;

    /// Clamps every bound to the hard safety ceilings so oversized caller
    /// inputs (such as `u32::MAX`) cannot trigger unbounded work or allocation.
    #[must_use]
    pub const fn clamp_to_hard_limits(self) -> Self {
        const fn cap(value: usize, max: usize) -> usize {
            if value > max { max } else { value }
        }
        Self {
            max_nodes_visited: cap(self.max_nodes_visited, Self::HARD_MAX_NODES_VISITED),
            max_depth: cap(self.max_depth, Self::HARD_MAX_DEPTH),
            max_matches: cap(self.max_matches, Self::HARD_MAX_MATCHES),
            max_node_text_bytes: cap(self.max_node_text_bytes, Self::HARD_MAX_NODE_TEXT_BYTES),
            max_selector_depth: cap(self.max_selector_depth, Self::HARD_MAX_SELECTOR_DEPTH),
            max_selector_candidates: cap(
                self.max_selector_candidates,
                Self::HARD_MAX_SELECTOR_CANDIDATES,
            ),
            allow_positional_selectors: self.allow_positional_selectors,
        }
    }
}

impl Default for LocateTextBounds {
    fn default() -> Self {
        Self {
            max_nodes_visited: 10_000,
            max_depth: 128,
            max_matches: 100,
            max_node_text_bytes: 64 * 1024,
            max_selector_depth: 12,
            max_selector_candidates: 12,
            allow_positional_selectors: true,
        }
    }
}

/// Input parameters for [`locate_text`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocateTextRequest {
    /// Pattern to locate (literal or regex).
    pub query: TextQuery,
    /// Optional CSS selector restricting search to matching subtree(s).
    pub scope: Option<String>,
    /// Optional expected snapshot revision; mismatch refuses as stale.
    pub expected_revision: Option<SnapshotRevision>,
    /// Traversal, result, and selector bounds.
    pub bounds: LocateTextBounds,
}

/// Distinct request-level errors returned by [`locate_text`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LocateTextError {
    /// The snapshot revision no longer matches the caller's expected revision.
    #[error("stale snapshot: expected revision `{}`, actual `{}`", expected.as_str(), actual.as_str())]
    StaleSnapshot {
        /// Revision expected by the caller.
        expected: SnapshotRevision,
        /// Revision of the supplied snapshot.
        actual: SnapshotRevision,
    },
    /// The literal or regex pattern is empty or failed to compile.
    #[error("invalid text pattern `{pattern}`: {reason}")]
    InvalidPattern {
        /// The rejected pattern string.
        pattern: String,
        /// Human-readable reason the pattern was rejected.
        reason: String,
    },
    /// The optional scope CSS selector is empty or invalid.
    #[error("invalid scope selector `{selector}`: {reason}")]
    InvalidScope {
        /// The rejected scope CSS selector.
        selector: String,
        /// Human-readable reason the selector was rejected.
        reason: String,
    },
}

/// One deepest matching element in document order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextMatch {
    /// 0-based document-order element index within the snapshot.
    pub element_index: ElementIndex,
    /// Element local tag name (lowercase).
    pub tag: String,
    /// Collapsed text of the matched element (bounded by `max_node_text_bytes`).
    pub text: String,
    /// Exact matched substring from the element's collapsed text.
    pub matched_text: String,
    /// Independently verified unique CSS selector, or explicit failure details.
    pub selector: MatchSelector,
}

/// Which traversal or output bound stopped [`locate_text`] early.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchTruncation {
    /// Stopped walking after visiting `limit` elements.
    MaxNodesVisited {
        /// Configured `max_nodes_visited` limit.
        limit: usize,
    },
    /// Stopped collecting matches after `limit` deepest matches.
    MaxMatches {
        /// Configured `max_matches` limit.
        limit: usize,
    },
    /// Skipped descendants deeper than `limit` below a scope root.
    MaxDepth {
        /// Configured `max_depth` limit.
        limit: usize,
    },
}

/// Result of [`locate_text`] on one [`DocumentSnapshot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextLocateReport {
    /// Revision of the snapshot that was searched.
    pub revision: SnapshotRevision,
    /// Deepest matches in document order, once each.
    pub matches: Vec<TextMatch>,
    /// Number of elements visited during traversal.
    pub nodes_visited: usize,
    /// Explicit truncation indicator when a bound stopped search or output.
    pub truncation: Option<SearchTruncation>,
    /// Applied bounds.
    pub limits: LocateTextBounds,
}

impl TextLocateReport {
    /// Returns `true` when every returned match has a verified unique selector.
    #[must_use]
    pub fn all_selectors_unique(&self) -> bool {
        self.matches
            .iter()
            .all(|item| matches!(item.selector, MatchSelector::Unique(_)))
    }

    /// Returns how many returned matches failed to obtain a unique selector.
    #[must_use]
    pub fn unique_selector_failures(&self) -> usize {
        self.matches
            .iter()
            .filter(|item| matches!(item.selector, MatchSelector::NotUnique(_)))
            .count()
    }
}

enum CompiledQuery {
    LiteralSensitive(String),
    LiteralInsensitive { needle_folded: String },
    Regex(Regex),
}

impl CompiledQuery {
    fn compile(query: &TextQuery, work: &CountedWork) -> Result<Self, LocateTextError> {
        match query {
            TextQuery::Literal {
                needle,
                case_sensitive,
            } => {
                let normalized = collapsed(needle);
                if normalized.is_empty() {
                    return Err(LocateTextError::InvalidPattern {
                        pattern: needle.clone(),
                        reason: "literal query must contain non-whitespace text".to_owned(),
                    });
                }
                if *case_sensitive {
                    Ok(Self::LiteralSensitive(normalized))
                } else {
                    Ok(Self::LiteralInsensitive {
                        needle_folded: fold_str_case(&normalized),
                    })
                }
            }
            TextQuery::Regex { pattern } => {
                if pattern.is_empty() {
                    return Err(LocateTextError::InvalidPattern {
                        pattern: pattern.clone(),
                        reason: "regex pattern must not be empty".to_owned(),
                    });
                }
                let compiled =
                    work.regex(Row::PageSelectorCompilations, pattern)
                        .map_err(|err| LocateTextError::InvalidPattern {
                            pattern: pattern.clone(),
                            reason: err.to_string(),
                        })?;
                Ok(Self::Regex(compiled))
            }
        }
    }

    fn find_match(&self, haystack: &str) -> Option<String> {
        match self {
            Self::LiteralSensitive(needle) => haystack
                .find(needle.as_str())
                .map(|start| haystack[start..start + needle.len()].to_owned()),
            Self::LiteralInsensitive { needle_folded } => {
                find_case_insensitive_slice(haystack, needle_folded.as_str())
            }
            Self::Regex(regex) => regex.find(haystack).map(|m| m.as_str().to_owned()),
        }
    }
}

/// Folds one Unicode scalar consistently for both needle and haystack: applies
/// `char::to_lowercase()` and normalizes Greek final sigma (`ς`, U+03C2) to
/// medial sigma (`σ`, U+03C3) per Unicode simple case folding.
fn fold_char_case(ch: char, out: &mut String) {
    for lc in ch.to_lowercase() {
        if lc == '\u{03c2}' {
            out.push('\u{03c3}');
        } else {
            out.push(lc);
        }
    }
}

fn fold_str_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        fold_char_case(ch, &mut out);
    }
    out
}

/// Finds `needle_folded` case-insensitively in `haystack`, returning the exact
/// original-case slice from `haystack` whenever Unicode case folding stays
/// aligned to character boundaries (falling back to the folded slice safely
/// without panicking on mid-character case-folding splits).
fn find_case_insensitive_slice(haystack: &str, needle_folded: &str) -> Option<String> {
    let mut folded = String::with_capacity(haystack.len());
    let mut spans: Vec<(usize, usize, usize, usize)> = Vec::new();
    for (orig_start, ch) in haystack.char_indices() {
        let orig_end = orig_start + ch.len_utf8();
        let fold_start = folded.len();
        fold_char_case(ch, &mut folded);
        spans.push((fold_start, folded.len(), orig_start, orig_end));
    }
    let match_start = folded.find(needle_folded)?;
    let match_end = match_start + needle_folded.len();
    let orig_start = spans
        .iter()
        .find(|&&(ls, _, _, _)| ls == match_start)
        .map(|&(_, _, os, _)| os);
    let orig_end = spans
        .iter()
        .find(|&&(_, le, _, _)| le == match_end)
        .map(|&(_, _, _, oe)| oe);
    match (orig_start, orig_end) {
        (Some(start), Some(end)) if start <= end => Some(haystack[start..end].to_owned()),
        _ => Some(folded[match_start..match_end].to_owned()),
    }
}

struct VisitedNode<'a> {
    node: NodeRef<'a>,
    parent_idx: Option<usize>,
    subtree_truncated: bool,
}

pub(super) struct PreparedLocate {
    compiled: CompiledQuery,
    scope: Option<Matcher>,
}

pub(super) fn prepare_locate(
    revision: &SnapshotRevision,
    request: &LocateTextRequest,
    work: &CountedWork,
) -> Result<PreparedLocate, LocateTextError> {
    // 1. Refuse stale observations before doing any compilation or HTML parse.
    if let Some(expected) = &request.expected_revision
        && expected != revision
    {
        return Err(LocateTextError::StaleSnapshot {
            expected: expected.clone(),
            actual: revision.clone(),
        });
    }

    // 2. Compile pattern ONCE outside traversal.
    let compiled = CompiledQuery::compile(&request.query, work)?;

    // 3. Compile optional CSS scope ONCE outside traversal.
    let scope = match request.scope.as_deref() {
        None => None,
        Some(raw_scope) => {
            let trimmed = raw_scope.trim();
            if trimmed.is_empty() {
                return Err(LocateTextError::InvalidScope {
                    selector: raw_scope.to_owned(),
                    reason: "scope selector must not be empty".to_owned(),
                });
            }
            let Some(matcher) = work.selector(Row::PageSelectorCompilations, trimmed) else {
                return Err(LocateTextError::InvalidScope {
                    selector: raw_scope.to_owned(),
                    reason: "invalid CSS selector syntax".to_owned(),
                });
            };
            Some(matcher)
        }
    };

    Ok(PreparedLocate { compiled, scope })
}

/// Locates deepest literal or regex text matches in document order on
/// `snapshot`, verifying every returned CSS selector against the same
/// snapshot through `work`.
///
/// # Errors
///
/// Returns [`LocateTextError`] distinctly for stale snapshot revision,
/// invalid pattern, or invalid scope selector.
pub fn locate_text(
    snapshot: &DocumentSnapshot<'_>,
    request: &LocateTextRequest,
    work: &CountedWork,
) -> Result<TextLocateReport, LocateTextError> {
    let prepared = prepare_locate(snapshot.revision(), request, work)?;
    Ok(locate_text_prepared(snapshot, request, &prepared, work))
}

pub(super) fn locate_text_prepared(
    snapshot: &DocumentSnapshot<'_>,
    request: &LocateTextRequest,
    prepared: &PreparedLocate,
    work: &CountedWork,
) -> TextLocateReport {
    let bounds = request.bounds.clamp_to_hard_limits();

    // Resolve optional scope roots, deduplicating nested roots.
    let (roots, explicit_scope) = resolve_scope_roots(snapshot, prepared.scope.as_ref());

    // Bounded iterative pre-order walk (strictly O(max_nodes_visited)).
    let (visited, mut truncation) = walk_bounded(&roots, explicit_scope, bounds);

    // Reverse pre-order bottom-up text assembly and deepest-match detection:
    // never walks unvisited descendants and never reports a subtree-truncated
    // ancestor as a deepest match.
    let raw_matches =
        find_deepest_matches(&visited, &prepared.compiled, bounds.max_node_text_bytes);

    // Collect deepest matches in document order, respecting `max_matches`.
    let mut selected: Vec<(usize, String, String)> = Vec::new();
    for (idx, found) in raw_matches.into_iter().enumerate() {
        let Some((text, matched_text)) = found else {
            continue;
        };
        if selected.len() >= bounds.max_matches {
            truncation.get_or_insert(SearchTruncation::MaxMatches {
                limit: bounds.max_matches,
            });
            break;
        }
        selected.push((idx, text, matched_text));
    }

    // Assign exact document-order ElementIndex values and synthesize/verify
    // unique CSS selectors against the same snapshot.
    let target_ids: HashSet<NodeId> = selected
        .iter()
        .map(|(idx, _, _)| visited[*idx].node.id)
        .collect();
    let element_indices = assign_element_indices(snapshot.tree(), &target_ids);
    let selector_bounds = UniqueSelectorBounds {
        max_selector_depth: bounds.max_selector_depth,
        max_selector_candidates: bounds.max_selector_candidates,
        allow_positional_selectors: bounds.allow_positional_selectors,
    };

    let matches = selected
        .into_iter()
        .map(|(idx, text, matched_text)| {
            let node = visited[idx].node;
            let element_index = element_indices
                .get(&node.id)
                .copied()
                .unwrap_or(ElementIndex(idx));
            let selector = synthesize_unique_selector(
                snapshot,
                &node,
                request.scope.as_deref(),
                &selector_bounds,
                work,
            );
            TextMatch {
                element_index,
                tag: tag_name(&node),
                text,
                matched_text,
                selector,
            }
        })
        .collect();

    TextLocateReport {
        revision: snapshot.revision().clone(),
        matches,
        nodes_visited: visited.len(),
        truncation,
        limits: bounds,
    }
}

fn find_deepest_matches(
    visited: &[VisitedNode<'_>],
    compiled: &CompiledQuery,
    max_node_text_bytes: usize,
) -> Vec<Option<(String, String)>> {
    let visited_index: HashMap<NodeId, usize> = visited
        .iter()
        .enumerate()
        .map(|(idx, item)| (item.node.id, idx))
        .collect();
    let mut subtree_truncated: Vec<bool> = visited.iter().map(|v| v.subtree_truncated).collect();
    let mut has_matching_descendant = vec![false; visited.len()];
    let mut node_texts: Vec<Option<CollapsedText>> = (0..visited.len()).map(|_| None).collect();
    let mut raw_matches: Vec<Option<(String, String)>> = vec![None; visited.len()];

    for idx in (0..visited.len()).rev() {
        if subtree_truncated[idx] {
            if let Some(parent) = visited[idx].parent_idx {
                subtree_truncated[parent] = true;
            }
            continue;
        }
        if has_matching_descendant[idx] {
            if let Some(parent) = visited[idx].parent_idx {
                has_matching_descendant[parent] = true;
            }
            continue;
        }

        let collapsed_text = build_visited_node_text(
            &visited[idx].node,
            &visited_index,
            &mut node_texts,
            max_node_text_bytes,
        );
        if !collapsed_text.text.is_empty()
            && let Some(matched_text) = compiled.find_match(&collapsed_text.text)
        {
            raw_matches[idx] = Some((collapsed_text.text, matched_text));
            if let Some(parent) = visited[idx].parent_idx {
                has_matching_descendant[parent] = true;
            }
        } else if visited[idx].parent_idx.is_some() {
            node_texts[idx] = Some(collapsed_text);
        }
    }
    raw_matches
}

fn ensure_text_builder<'b>(
    builder: &'b mut Option<CollapsedTextBuilder>,
    single: &mut Option<CollapsedText>,
    leading_ws: bool,
    trailing_ws: bool,
    max_bytes: usize,
) -> &'b mut CollapsedTextBuilder {
    builder.get_or_insert_with(|| {
        if let Some(mut existing) = single.take() {
            existing.had_leading_ws |= leading_ws;
            existing.had_trailing_ws |= trailing_ws;
            CollapsedTextBuilder::from_single(existing, max_bytes)
        } else {
            let mut b = CollapsedTextBuilder::new(max_bytes);
            if leading_ws || trailing_ws {
                b.push_space();
            }
            b
        }
    })
}

fn push_pending_space(
    builder: &mut Option<CollapsedTextBuilder>,
    has_single: bool,
    leading_ws: &mut bool,
    trailing_ws: &mut bool,
) {
    if let Some(b) = builder.as_mut() {
        b.push_space();
    } else if has_single {
        *trailing_ws = true;
    } else {
        *leading_ws = true;
    }
}

/// Assembles collapsed bounded text for one non-truncated visited node solely
/// from its direct children and already-computed visited children texts.
fn build_visited_node_text(
    element: &NodeRef<'_>,
    visited_index: &HashMap<NodeId, usize>,
    node_texts: &mut [Option<CollapsedText>],
    max_bytes: usize,
) -> CollapsedText {
    if max_bytes == 0 {
        return CollapsedText {
            truncated: true,
            ..CollapsedText::default()
        };
    }

    let mut single: Option<CollapsedText> = None;
    let mut leading_ws_before_single = false;
    let mut trailing_ws_after_single = false;
    let mut builder: Option<CollapsedTextBuilder> = None;

    for child in element.children_it(false) {
        if builder.as_ref().is_some_and(CollapsedTextBuilder::is_full)
            || single.as_ref().is_some_and(|s| s.truncated)
        {
            break;
        }
        if child.is_text() {
            let raw = child.text();
            if raw.is_empty() {
                continue;
            }
            if raw.bytes().all(|b| b.is_ascii_whitespace()) {
                push_pending_space(
                    &mut builder,
                    single.is_some(),
                    &mut leading_ws_before_single,
                    &mut trailing_ws_after_single,
                );
            } else {
                ensure_text_builder(
                    &mut builder,
                    &mut single,
                    leading_ws_before_single,
                    trailing_ws_after_single,
                    max_bytes,
                )
                .push_raw_str(&raw);
            }
        } else if child.is_element() {
            let tag = tag_name(&child);
            if tag == "br" {
                push_pending_space(
                    &mut builder,
                    single.is_some(),
                    &mut leading_ws_before_single,
                    &mut trailing_ws_after_single,
                );
            } else if !is_skipped_text_tag(&tag)
                && let Some(&child_idx) = visited_index.get(&child.id)
                && let Some(child_text) = node_texts[child_idx].take()
            {
                if builder.is_none()
                    && single.is_none()
                    && (!child_text.text.is_empty() || child_text.truncated)
                {
                    single = Some(child_text);
                } else if builder.is_none()
                    && child_text.text.is_empty()
                    && !child_text.truncated
                    && (child_text.had_leading_ws || child_text.had_trailing_ws)
                {
                    push_pending_space(
                        &mut builder,
                        single.is_some(),
                        &mut leading_ws_before_single,
                        &mut trailing_ws_after_single,
                    );
                } else if !child_text.text.is_empty()
                    || child_text.had_leading_ws
                    || child_text.had_trailing_ws
                    || child_text.truncated
                {
                    ensure_text_builder(
                        &mut builder,
                        &mut single,
                        leading_ws_before_single,
                        trailing_ws_after_single,
                        max_bytes,
                    )
                    .push_collapsed(&child_text);
                }
            }
        }
    }

    if let Some(b) = builder {
        b.finish()
    } else if let Some(mut existing) = single {
        existing.had_leading_ws |= leading_ws_before_single;
        if !existing.truncated {
            existing.had_trailing_ws |= trailing_ws_after_single;
        }
        existing
    } else {
        CollapsedText {
            text: String::new(),
            had_leading_ws: leading_ws_before_single || trailing_ws_after_single,
            had_trailing_ws: false,
            truncated: false,
        }
    }
}

fn resolve_scope_roots<'a>(
    snapshot: &DocumentSnapshot<'a>,
    scope: Option<&Matcher>,
) -> (Vec<NodeRef<'a>>, bool) {
    let Some(matcher) = scope else {
        let root = snapshot
            .tree()
            .body()
            .unwrap_or_else(|| snapshot.tree().root());
        return (vec![root], false);
    };

    let nodes = snapshot.tree().select_matcher(matcher).nodes().to_vec();
    let root_set: HashSet<NodeId> = nodes.iter().map(|node| node.id).collect();

    // Filter out any matched scope root that is a descendant of another matched
    // scope root so no element is traversed or reported twice.
    let deduped = nodes
        .into_iter()
        .filter(|node| {
            let mut cursor = node.parent();
            while let Some(ancestor) = cursor {
                if root_set.contains(&ancestor.id) {
                    return false;
                }
                cursor = ancestor.parent();
            }
            true
        })
        .collect();

    (deduped, true)
}

fn walk_bounded<'a>(
    roots: &[NodeRef<'a>],
    explicit_scope: bool,
    bounds: LocateTextBounds,
) -> (Vec<VisitedNode<'a>>, Option<SearchTruncation>) {
    let mut visited: Vec<VisitedNode<'a>> = Vec::new();
    let mut truncation = None;
    // Stack holds `(node, parent_idx, depth, walk_siblings)`. Using
    // `first_element_child`/`next_element_sibling` keeps stack size O(max_depth)
    // and total element visits strictly bounded by `max_nodes_visited`.
    let mut stack: Vec<(NodeRef<'a>, Option<usize>, usize, bool)> = Vec::new();

    for root in roots.iter().rev() {
        if root.is_element() {
            stack.push((*root, None, 0, false));
        } else if let Some(first) = root.first_element_child() {
            stack.push((first, None, 0, true));
        }
    }

    while let Some((node, parent_idx, depth, walk_siblings)) = stack.pop() {
        if walk_siblings && let Some(next_sibling) = node.next_element_sibling() {
            stack.push((next_sibling, parent_idx, depth, true));
        }

        let tag = tag_name(&node);
        if is_skipped_text_tag(&tag) && !(explicit_scope && depth == 0) {
            continue;
        }
        if visited.len() >= bounds.max_nodes_visited {
            truncation = Some(SearchTruncation::MaxNodesVisited {
                limit: bounds.max_nodes_visited,
            });
            if let Some(parent) = parent_idx {
                visited[parent].subtree_truncated = true;
            }
            break;
        }
        let my_idx = visited.len();
        visited.push(VisitedNode {
            node,
            parent_idx,
            subtree_truncated: false,
        });

        if depth >= bounds.max_depth {
            let mut child = node.first_element_child();
            while let Some(el) = child {
                if !is_skipped_text_tag(&tag_name(&el)) {
                    visited[my_idx].subtree_truncated = true;
                    truncation.get_or_insert(SearchTruncation::MaxDepth {
                        limit: bounds.max_depth,
                    });
                    break;
                }
                child = el.next_element_sibling();
            }
            continue;
        }

        if let Some(first_child) = node.first_element_child() {
            stack.push((first_child, Some(my_idx), depth + 1, true));
        }
    }

    (visited, truncation)
}
