//! Bounded iterative deepest literal/regex text matching over one immutable
//! [`DocumentSnapshot`] (Spec #4756, ticket #4862).

use std::collections::HashSet;
use std::fmt::{self, Display, Formatter};

use dom_query::{NodeId, NodeRef};
use goodfetch_counted_work::{CountedWork, Row};
use regex::Regex;

use super::css::{
    assign_element_indices, bounded_element_text, is_skipped_text_tag, synthesize_unique_selector,
    tag_name,
};
use super::{DocumentSnapshot, ElementIndex, SnapshotRevision, VerifiedSelector};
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocateTextError {
    /// The snapshot revision no longer matches the caller's expected revision.
    StaleSnapshot {
        /// Revision expected by the caller.
        expected: SnapshotRevision,
        /// Revision of the supplied snapshot.
        actual: SnapshotRevision,
    },
    /// The literal or regex pattern is empty or failed to compile.
    InvalidPattern {
        /// The rejected pattern string.
        pattern: String,
        /// Human-readable reason the pattern was rejected.
        reason: String,
    },
    /// The optional scope CSS selector is empty or invalid.
    InvalidScope {
        /// The rejected scope CSS selector.
        selector: String,
        /// Human-readable reason the selector was rejected.
        reason: String,
    },
}

impl Display for LocateTextError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleSnapshot { expected, actual } => write!(
                formatter,
                "stale snapshot: expected revision `{}`, actual `{}`",
                expected.as_str(),
                actual.as_str()
            ),
            Self::InvalidPattern { pattern, reason } => {
                write!(formatter, "invalid text pattern `{pattern}`: {reason}")
            }
            Self::InvalidScope { selector, reason } => {
                write!(formatter, "invalid scope selector `{selector}`: {reason}")
            }
        }
    }
}

impl std::error::Error for LocateTextError {}

/// Why a unique CSS selector could not be verified for a matched node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UniqueSelectorFailureReason {
    /// Every bounded candidate matched multiple nodes on this snapshot.
    AmbiguousWithinBounds,
    /// Candidate verification budget was exhausted before finding a unique selector.
    CandidateBudgetExhausted,
    /// The matched element could not be targeted by any valid CSS selector.
    UnselectableNode,
}

/// Evidence explaining why no unique CSS selector was produced for a match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UniqueSelectorFailure {
    /// Structured failure category.
    pub reason: UniqueSelectorFailureReason,
    /// Smallest match count (> 1) observed among valid tried candidates, if any.
    pub smallest_match_count: Option<usize>,
    /// Number of candidate selectors checked against the snapshot.
    pub candidates_tried: usize,
}

/// Outcome of same-snapshot unique selector synthesis for one match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MatchSelector {
    /// A CSS selector verified on the same snapshot to match exclusively this node.
    Unique(VerifiedSelector),
    /// No unique CSS selector could be verified within bounds.
    NotUnique(UniqueSelectorFailure),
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
    LiteralInsensitive { needle_lower: String },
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
                        needle_lower: normalized.to_lowercase(),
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
            Self::LiteralInsensitive { needle_lower } => {
                let lowered = haystack.to_lowercase();
                lowered
                    .find(needle_lower.as_str())
                    .map(|start| lowered[start..start + needle_lower.len()].to_owned())
            }
            Self::Regex(regex) => regex.find(haystack).map(|m| m.as_str().to_owned()),
        }
    }
}

struct VisitedNode<'a> {
    node: NodeRef<'a>,
    parent_idx: Option<usize>,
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
    // 1. Refuse stale observations before doing any compilation or traversal.
    if let Some(expected) = &request.expected_revision
        && !snapshot.matches_revision(expected)
    {
        return Err(LocateTextError::StaleSnapshot {
            expected: expected.clone(),
            actual: snapshot.revision().clone(),
        });
    }

    // 2. Compile pattern ONCE outside traversal.
    let compiled = CompiledQuery::compile(&request.query, work)?;

    // 3. Resolve optional scope ONCE outside traversal, deduplicating nested roots.
    let (roots, explicit_scope) = resolve_scope_roots(snapshot, request.scope.as_deref(), work)?;

    // 4. Bounded iterative pre-order walk.
    let (visited, mut truncation) = walk_bounded(&roots, explicit_scope, request.bounds);

    // 5. Reverse pre-order pass to identify true deepest matches in O(visited).
    let mut has_matching_descendant = vec![false; visited.len()];
    let mut raw_matches: Vec<Option<(String, String)>> = vec![None; visited.len()];

    for idx in (0..visited.len()).rev() {
        if has_matching_descendant[idx] {
            if let Some(parent) = visited[idx].parent_idx {
                has_matching_descendant[parent] = true;
            }
            continue;
        }
        let text = bounded_element_text(&visited[idx].node, request.bounds.max_node_text_bytes);
        if !text.is_empty()
            && let Some(matched_text) = compiled.find_match(&text)
        {
            raw_matches[idx] = Some((text, matched_text));
            if let Some(parent) = visited[idx].parent_idx {
                has_matching_descendant[parent] = true;
            }
        }
    }

    // 6. Collect deepest matches in document order, respecting `max_matches`.
    let mut selected: Vec<(usize, String, String)> = Vec::new();
    for (idx, found) in raw_matches.into_iter().enumerate() {
        let Some((text, matched_text)) = found else {
            continue;
        };
        if selected.len() >= request.bounds.max_matches {
            truncation.get_or_insert(SearchTruncation::MaxMatches {
                limit: request.bounds.max_matches,
            });
            break;
        }
        selected.push((idx, text, matched_text));
    }

    // 7. Assign exact document-order ElementIndex values and synthesize/verify
    //    unique CSS selectors against the same snapshot.
    let target_ids: HashSet<NodeId> = selected
        .iter()
        .map(|(idx, _, _)| visited[*idx].node.id)
        .collect();
    let element_indices = assign_element_indices(snapshot.tree(), &target_ids);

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
                &request.bounds,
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

    Ok(TextLocateReport {
        revision: snapshot.revision().clone(),
        matches,
        nodes_visited: visited.len(),
        truncation,
        limits: request.bounds,
    })
}

fn resolve_scope_roots<'a>(
    snapshot: &DocumentSnapshot<'a>,
    scope: Option<&str>,
    work: &CountedWork,
) -> Result<(Vec<NodeRef<'a>>, bool), LocateTextError> {
    let Some(raw_scope) = scope else {
        let root = snapshot
            .tree()
            .body()
            .unwrap_or_else(|| snapshot.tree().root());
        return Ok((vec![root], false));
    };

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

    let nodes = snapshot.tree().select_matcher(&matcher).nodes().to_vec();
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

    Ok((deduped, true))
}

fn walk_bounded<'a>(
    roots: &[NodeRef<'a>],
    explicit_scope: bool,
    bounds: LocateTextBounds,
) -> (Vec<VisitedNode<'a>>, Option<SearchTruncation>) {
    let mut visited = Vec::new();
    let mut truncation = None;
    let mut stack: Vec<(NodeRef<'a>, Option<usize>, usize)> = Vec::new();

    for root in roots.iter().rev() {
        if root.is_element() {
            stack.push((*root, None, 0));
        } else {
            for child in root.children_it(true) {
                if child.is_element() {
                    stack.push((child, None, 0));
                }
            }
        }
    }

    while let Some((node, parent_idx, depth)) = stack.pop() {
        let tag = tag_name(&node);
        if is_skipped_text_tag(&tag) && !(explicit_scope && depth == 0) {
            continue;
        }
        if visited.len() >= bounds.max_nodes_visited {
            truncation = Some(SearchTruncation::MaxNodesVisited {
                limit: bounds.max_nodes_visited,
            });
            break;
        }
        let my_idx = visited.len();
        visited.push(VisitedNode { node, parent_idx });

        if depth >= bounds.max_depth {
            if node
                .element_children()
                .iter()
                .any(|child| !is_skipped_text_tag(&tag_name(child)))
            {
                truncation.get_or_insert(SearchTruncation::MaxDepth {
                    limit: bounds.max_depth,
                });
            }
            continue;
        }

        for child in node.children_it(true) {
            if child.is_element() {
                stack.push((child, Some(my_idx), depth + 1));
            }
        }
    }

    (visited, truncation)
}
