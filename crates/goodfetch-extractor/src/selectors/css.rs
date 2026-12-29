//! CSS escaping, element inspection, bounded text collapsing, selector
//! candidate synthesis, and same-snapshot round-trip verification for
//! [`crate::selectors`].

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use dom_query::{NodeId, NodeRef};
use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};

use super::{DocumentSnapshot, ElementIndex, VerifiedSelector};

/// Semantic/testing attributes preferred over positional selectors when
/// synthesizing stable CSS selectors.
pub(super) const STABLE_ATTRS: &[&str] = &[
    "data-testid",
    "data-test",
    "data-qa",
    "data-cy",
    "data-id",
    "data-sku",
    "name",
    "aria-label",
    "itemprop",
    "for",
    "role",
];

/// Maximum attribute value length considered for `[attr="..."]` candidates.
const MAX_ATTR_VALUE_LEN: usize = 128;

/// Maximum classes combined in one selector segment.
const MAX_CLASSES_PER_SEGMENT: usize = 3;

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

/// Bounds controlling unique CSS selector synthesis without coupling callers to
/// text-search parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct UniqueSelectorBounds {
    pub(super) max_selector_depth: usize,
    pub(super) max_selector_candidates: usize,
    pub(super) allow_positional_selectors: bool,
}

/// Collapsed visible text of one visited element alongside boundary ASCII
/// whitespace flags and truncation state so ancestor nodes can assemble
/// bounded text bottom-up without walking unvisited descendants or splicing
/// sibling text after a dropped character.
#[derive(Default)]
pub(super) struct CollapsedText {
    pub(super) text: String,
    pub(super) had_leading_ws: bool,
    pub(super) had_trailing_ws: bool,
    pub(super) truncated: bool,
}

/// Streaming ASCII-whitespace-collapsing text accumulator with a hard output
/// byte cap (so leading/repeated whitespace consumes zero byte budget).
pub(super) struct CollapsedTextBuilder {
    max_bytes: usize,
    out: String,
    had_leading_ws: bool,
    pending_space: bool,
    full: bool,
}

impl CollapsedTextBuilder {
    pub(super) fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            out: String::new(),
            had_leading_ws: false,
            pending_space: false,
            full: max_bytes == 0,
        }
    }

    pub(super) fn from_single(single: CollapsedText, max_bytes: usize) -> Self {
        let full = max_bytes == 0 || single.truncated || single.text.len() >= max_bytes;
        Self {
            max_bytes,
            out: single.text,
            had_leading_ws: single.had_leading_ws,
            pending_space: !full && single.had_trailing_ws,
            full,
        }
    }

    pub(super) fn is_full(&self) -> bool {
        self.full
    }

    pub(super) fn push_space(&mut self) {
        if self.full {
            return;
        }
        if self.out.is_empty() {
            self.had_leading_ws = true;
        } else {
            self.pending_space = true;
        }
    }

    pub(super) fn push_raw_str(&mut self, s: &str) {
        if self.full {
            return;
        }
        for ch in s.chars() {
            if ch.is_ascii_whitespace() {
                self.push_space();
                continue;
            }
            let needed = usize::from(self.pending_space) + ch.len_utf8();
            if self.out.len() + needed > self.max_bytes {
                self.full = true;
                return;
            }
            if self.pending_space {
                self.out.push(' ');
                self.pending_space = false;
            }
            self.out.push(ch);
        }
    }

    pub(super) fn push_collapsed(&mut self, child: &CollapsedText) {
        if self.full {
            return;
        }
        if child.had_leading_ws {
            self.push_space();
        }
        if !child.text.is_empty() {
            if self.pending_space {
                let first_len = child.text.chars().next().map_or(0, char::len_utf8);
                if self.out.len() + 1 + first_len > self.max_bytes {
                    self.full = true;
                    return;
                }
                self.out.push(' ');
                self.pending_space = false;
            }
            let remaining = self.max_bytes.saturating_sub(self.out.len());
            if child.text.len() <= remaining {
                self.out.push_str(&child.text);
            } else {
                let mut end = remaining;
                while end > 0 && !child.text.is_char_boundary(end) {
                    end -= 1;
                }
                let trimmed = child.text[..end].trim_end_matches(|c: char| c.is_ascii_whitespace());
                self.out.push_str(trimmed);
                self.full = true;
                return;
            }
        }
        if child.truncated {
            self.full = true;
            return;
        }
        if child.had_trailing_ws {
            self.push_space();
        }
    }

    pub(super) fn finish(self) -> CollapsedText {
        CollapsedText {
            text: self.out,
            had_leading_ws: self.had_leading_ws,
            had_trailing_ws: self.pending_space,
            truncated: self.full,
        }
    }
}

/// Returns the lowercase local tag name of an element node.
pub(super) fn tag_name(node: &NodeRef<'_>) -> String {
    node.node_name()
        .map(|name| name.to_ascii_lowercase())
        .unwrap_or_default()
}

/// Whether `tag` is a non-rendered subtree skipped during visible text scans.
pub(super) fn is_skipped_text_tag(tag: &str) -> bool {
    matches!(tag, "script" | "style" | "noscript" | "template")
}

/// Returns whether `tag` is a valid ASCII HTML/custom-element CSS type selector.
pub(super) fn is_valid_tag_name(tag: &str) -> bool {
    let mut bytes = tag.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Returns deduplicated non-empty class tokens on `node` in source order.
pub(super) fn class_list(node: &NodeRef<'_>) -> Vec<String> {
    let Some(raw) = node.attr("class") else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut classes = Vec::new();
    for token in raw.split_ascii_whitespace() {
        if !token.is_empty() && seen.insert(token) {
            classes.push(token.to_owned());
        }
    }
    classes
}

/// Escapes `ident` according to CSSOM `CSS.escape` rules so arbitrary IDs,
/// classes, and attribute names form valid CSS selectors.
pub(super) fn escape_css_ident(ident: &str) -> String {
    let mut out = String::with_capacity(ident.len() + 4);
    let chars: Vec<char> = ident.chars().collect();
    for (idx, &ch) in chars.iter().enumerate() {
        if ch == '\0' {
            out.push('\u{FFFD}');
        } else if ('\x01'..='\x1F').contains(&ch)
            || ch == '\x7F'
            || (idx == 0 && ch.is_ascii_digit())
            || (idx == 1 && ch.is_ascii_digit() && chars[0] == '-')
        {
            let _ = write!(out, "\\{:x} ", ch as u32);
        } else if idx == 0 && ch == '-' && chars.len() == 1 {
            out.push_str("\\-");
        } else if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || (ch as u32) >= 0x80 {
            out.push(ch);
        } else {
            out.push('\\');
            out.push(ch);
        }
    }
    out
}

/// Escapes `value` for use inside a double-quoted CSS attribute selector
/// `[attr="..."]`.
pub(super) fn escape_css_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 4);
    for ch in value.chars() {
        match ch {
            '\0' => out.push('\u{FFFD}'),
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\a "),
            '\r' => out.push_str("\\d "),
            c if ('\x01'..='\x1F').contains(&c) || c == '\x7F' => {
                let _ = write!(out, "\\{:x} ", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// Extracts collapsed visible text of `element` iteratively with a hard output
/// byte bound (collapsing ASCII whitespace inline), skipping `<script>`,
/// `<style>`, `<noscript>`, and `<template>` descendants and treating `<br>`
/// as a space.
pub(super) fn bounded_element_text(element: &NodeRef<'_>, max_bytes: usize) -> String {
    let mut builder = CollapsedTextBuilder::new(max_bytes);
    let mut stack: Vec<NodeRef<'_>> = element.children_it(true).collect();
    while let Some(node) = stack.pop() {
        if builder.is_full() {
            break;
        }
        if node.is_text() {
            builder.push_raw_str(&node.text());
        } else if node.is_element() {
            let tag = tag_name(&node);
            if tag == "br" {
                builder.push_space();
            } else if !is_skipped_text_tag(&tag) {
                stack.extend(node.children_it(true));
            }
        }
    }
    builder.finish().text
}

/// Computes exact 0-based pre-order document [`ElementIndex`] values for the
/// requested `targets` in a single iterative walk that stops as soon as all
/// targets have been located.
pub(super) fn assign_element_indices(
    tree: &ParsedHtml,
    targets: &HashSet<NodeId>,
) -> HashMap<NodeId, ElementIndex> {
    let mut out = HashMap::with_capacity(targets.len());
    if targets.is_empty() {
        return out;
    }
    let mut remaining = targets.len();
    let mut index = 0usize;
    let mut stack: Vec<NodeRef<'_>> = tree.root().children_it(true).collect();
    while let Some(node) = stack.pop() {
        if node.is_element() {
            if targets.contains(&node.id) {
                out.insert(node.id, ElementIndex(index));
                remaining -= 1;
                if remaining == 0 {
                    break;
                }
            }
            index += 1;
            stack.extend(node.children_it(true));
        }
    }
    out
}

/// Returns the 1-based `:nth-of-type(k)` index of `node` among its parent's
/// element children sharing `tag`, plus whether any same-tag sibling exists.
pub(super) fn nth_of_type(node: &NodeRef<'_>, tag: &str) -> (usize, bool) {
    let Some(parent) = node.parent() else {
        return (1, false);
    };
    let mut position = 1usize;
    let mut total = 0usize;
    for sibling in parent.element_children() {
        if tag_name(&sibling) == tag {
            total += 1;
            if sibling.id == node.id {
                position = total;
            }
        }
    }
    (position, total > 1)
}

/// Returns the first usable stable attribute `(name, raw_value)` on `node`,
/// preserving leading/trailing whitespace so `[attr="..."]` matches exactly.
pub(super) fn first_stable_attr(node: &NodeRef<'_>) -> Option<(&'static str, String)> {
    for &attr in STABLE_ATTRS {
        if let Some(value) = node.attr(attr) {
            let raw = value.as_ref();
            if !raw.trim().is_empty()
                && raw.len() <= MAX_ATTR_VALUE_LEN
                && !raw.contains(['\n', '\r'])
            {
                return Some((attr, raw.to_owned()));
            }
        }
    }
    None
}

/// Returns a non-blank `id` attribute on `node`, preserving its exact raw
/// characters so CSSOM-escaped `#...` matches the element accurately.
pub(super) fn usable_id(node: &NodeRef<'_>) -> Option<String> {
    let id = node.attr("id")?;
    let raw = id.as_ref();
    if raw.trim().is_empty() || raw.len() > MAX_ATTR_VALUE_LEN {
        None
    } else {
        Some(raw.to_owned())
    }
}

/// Outcome of verifying one candidate selector against a [`DocumentSnapshot`].
pub(super) enum VerifyUnique {
    Unique(VerifiedSelector),
    NotUnique(usize),
    InvalidCss,
}

/// Compiles `candidate` through `work.selector` and checks on `snapshot` that
/// it matches exclusively `target_id`.
pub(super) fn verify_unique_selector(
    snapshot: &DocumentSnapshot<'_>,
    target_id: NodeId,
    candidate: &str,
    work: &CountedWork,
) -> VerifyUnique {
    let Some(matcher) = work.selector(Row::PageSelectorCompilations, candidate) else {
        return VerifyUnique::InvalidCss;
    };
    let selection = snapshot.tree().select_matcher(&matcher);
    let nodes = selection.nodes();
    if nodes.len() == 1 && nodes[0].id == target_id {
        VerifyUnique::Unique(VerifiedSelector::from_verified(candidate.to_owned()))
    } else {
        VerifyUnique::NotUnique(nodes.len())
    }
}

/// Synthesizes and same-snapshot-verifies a unique CSS selector for `target`
/// within `bounds`.
pub(super) fn synthesize_unique_selector(
    snapshot: &DocumentSnapshot<'_>,
    target: &NodeRef<'_>,
    scope_hint: Option<&str>,
    bounds: &UniqueSelectorBounds,
    work: &CountedWork,
) -> MatchSelector {
    synthesize_unique_selector_with_count(snapshot, target, scope_hint, bounds, work).0
}

/// Like [`synthesize_unique_selector`], additionally returning the exact number
/// of candidate selectors compiled/verified against `snapshot`.
pub(super) fn synthesize_unique_selector_with_count(
    snapshot: &DocumentSnapshot<'_>,
    target: &NodeRef<'_>,
    scope_hint: Option<&str>,
    bounds: &UniqueSelectorBounds,
    work: &CountedWork,
) -> (MatchSelector, usize) {
    let tag = tag_name(target);
    if !is_valid_tag_name(&tag) {
        return (
            MatchSelector::NotUnique(UniqueSelectorFailure {
                reason: UniqueSelectorFailureReason::UnselectableNode,
                smallest_match_count: None,
                candidates_tried: 0,
            }),
            0,
        );
    }

    let candidates = build_unique_candidates(target, &tag, scope_hint, bounds);
    if candidates.is_empty() {
        return (
            MatchSelector::NotUnique(UniqueSelectorFailure {
                reason: UniqueSelectorFailureReason::UnselectableNode,
                smallest_match_count: None,
                candidates_tried: 0,
            }),
            0,
        );
    }

    let mut tried = 0usize;
    let mut smallest_ambiguous: Option<usize> = None;
    let mut budget_exhausted = false;

    for candidate in &candidates {
        if tried >= bounds.max_selector_candidates {
            budget_exhausted = true;
            break;
        }
        tried += 1;
        match verify_unique_selector(snapshot, target.id, candidate, work) {
            VerifyUnique::Unique(verified) => return (MatchSelector::Unique(verified), tried),
            VerifyUnique::NotUnique(count) => {
                if count > 1 {
                    smallest_ambiguous = Some(match smallest_ambiguous {
                        Some(prev) => prev.min(count),
                        None => count,
                    });
                }
            }
            VerifyUnique::InvalidCss => {}
        }
    }

    let reason = if budget_exhausted && tried < candidates.len() {
        UniqueSelectorFailureReason::CandidateBudgetExhausted
    } else if smallest_ambiguous.is_some() {
        UniqueSelectorFailureReason::AmbiguousWithinBounds
    } else {
        UniqueSelectorFailureReason::UnselectableNode
    };

    (
        MatchSelector::NotUnique(UniqueSelectorFailure {
            reason,
            smallest_match_count: smallest_ambiguous,
            candidates_tried: tried,
        }),
        tried,
    )
}

/// Builds an ordered, deduplicated list of candidate CSS selectors for `target`,
/// preferring stable IDs and semantic attributes before ancestor chains and
/// positional fallbacks.
fn build_unique_candidates(
    target: &NodeRef<'_>,
    tag: &str,
    scope_hint: Option<&str>,
    bounds: &UniqueSelectorBounds,
) -> Vec<String> {
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |candidate: String| {
        if !candidate.is_empty() && seen.insert(candidate.clone()) {
            candidates.push(candidate);
        }
    };

    // Tier 1: direct #id on target.
    if let Some(id) = usable_id(target) {
        push(format!("#{}", escape_css_ident(&id)));
    }

    // Tier 2: stable attribute on target.
    if let Some((attr, value)) = first_stable_attr(target) {
        push(format!(
            "{tag}[{}=\"{}\"]",
            escape_css_ident(attr),
            escape_css_string(&value)
        ));
    }

    // Tier 3: tag + classes on target.
    let classes = class_list(target);
    if !classes.is_empty() {
        let mut with_classes = tag.to_owned();
        for cls in classes.iter().take(MAX_CLASSES_PER_SEGMENT) {
            with_classes.push('.');
            with_classes.push_str(&escape_css_ident(cls));
        }
        push(with_classes);
    }

    // Collect ancestors up to `bounds.max_selector_depth`.
    let ancestors = collect_ancestors(target, bounds.max_selector_depth);

    // Tier 4: semantic/anchored child chain (no :nth-of-type).
    if let Some(chain) = build_ancestor_chain(target, &ancestors, ChainMode::Semantic) {
        push(chain);
    }

    // Tier 4b: scope-prefixed semantic chain when a simple (non-comma) scope
    // selector was given.
    if let Some(scope) = scope_hint
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains(','))
    {
        let target_seg = semantic_segment(target);
        push(format!("{scope} {target_seg}"));
        if let Some(chain) = build_ancestor_chain(target, &ancestors, ChainMode::Semantic) {
            push(format!("{scope} {chain}"));
        }
    }

    // Tier 5: positional child chain using :nth-of-type(k) where needed,
    // strictly bounded by `bounds.max_selector_depth` ancestor hops.
    if bounds.allow_positional_selectors {
        if let Some(chain) = build_ancestor_chain(target, &ancestors, ChainMode::AnchoredPositional)
        {
            push(chain);
        }
        if let Some(chain) = build_ancestor_chain(target, &ancestors, ChainMode::PurePositional) {
            push(chain);
        }
        if let Some(scope) = scope_hint
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.contains(','))
            && let Some(chain) =
                build_ancestor_chain(target, &ancestors, ChainMode::AnchoredPositional)
        {
            push(format!("{scope} {chain}"));
        }
    }

    // Tier 6: bare tag (useful for singleton elements like <h1> or <caption>).
    push(tag.to_owned());

    candidates
}

fn collect_ancestors<'a>(target: &NodeRef<'a>, max_hops: usize) -> Vec<NodeRef<'a>> {
    let mut ancestors = Vec::new();
    let mut cursor = target.parent();
    while ancestors.len() < max_hops {
        let Some(parent) = cursor else {
            break;
        };
        if !parent.is_element() {
            break;
        }
        let tag = tag_name(&parent);
        if !is_valid_tag_name(&tag) {
            break;
        }
        ancestors.push(parent);
        if tag == "html" {
            break;
        }
        cursor = parent.parent();
    }
    ancestors
}

pub(super) fn semantic_segment(node: &NodeRef<'_>) -> String {
    let tag = tag_name(node);
    if let Some(id) = usable_id(node) {
        return format!("{tag}#{}", escape_css_ident(&id));
    }
    if let Some((attr, value)) = first_stable_attr(node) {
        return format!(
            "{tag}[{}=\"{}\"]",
            escape_css_ident(attr),
            escape_css_string(&value)
        );
    }
    let classes = class_list(node);
    if !classes.is_empty() {
        let mut out = tag;
        for cls in classes.iter().take(MAX_CLASSES_PER_SEGMENT) {
            out.push('.');
            out.push_str(&escape_css_ident(cls));
        }
        return out;
    }
    tag
}

fn positional_segment(node: &NodeRef<'_>) -> String {
    let tag = tag_name(node);
    if let Some(id) = usable_id(node) {
        return format!("{tag}#{}", escape_css_ident(&id));
    }
    if let Some((attr, value)) = first_stable_attr(node) {
        return format!(
            "{tag}[{}=\"{}\"]",
            escape_css_ident(attr),
            escape_css_string(&value)
        );
    }
    let (pos, has_siblings) = nth_of_type(node, &tag);
    if has_siblings {
        format!("{tag}:nth-of-type({pos})")
    } else {
        tag
    }
}

#[derive(Clone, Copy)]
enum ChainMode {
    Semantic,
    AnchoredPositional,
    PurePositional,
}

fn pure_positional_segment(node: &NodeRef<'_>) -> String {
    let tag = tag_name(node);
    let (pos, has_siblings) = nth_of_type(node, &tag);
    if has_siblings {
        format!("{tag}:nth-of-type({pos})")
    } else {
        tag
    }
}

fn build_ancestor_chain(
    target: &NodeRef<'_>,
    ancestors: &[NodeRef<'_>],
    mode: ChainMode,
) -> Option<String> {
    let segment_of = |node: &NodeRef<'_>| match mode {
        ChainMode::Semantic => semantic_segment(node),
        ChainMode::AnchoredPositional => positional_segment(node),
        ChainMode::PurePositional => pure_positional_segment(node),
    };
    if ancestors.is_empty() {
        return match mode {
            ChainMode::Semantic => None,
            ChainMode::AnchoredPositional | ChainMode::PurePositional => Some(segment_of(target)),
        };
    }
    let mut parts = Vec::with_capacity(ancestors.len() + 1);
    parts.push(segment_of(target));
    for ancestor in ancestors {
        parts.push(segment_of(ancestor));
        let is_anchor = match mode {
            ChainMode::Semantic => {
                usable_id(ancestor).is_some()
                    || first_stable_attr(ancestor).is_some()
                    || matches!(tag_name(ancestor).as_str(), "html" | "body")
            }
            ChainMode::AnchoredPositional => {
                usable_id(ancestor).is_some()
                    || matches!(tag_name(ancestor).as_str(), "html" | "body")
            }
            ChainMode::PurePositional => matches!(tag_name(ancestor).as_str(), "html" | "body"),
        };
        if is_anchor {
            break;
        }
    }
    parts.reverse();
    Some(parts.join(" > "))
}
