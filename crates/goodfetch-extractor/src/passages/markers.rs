//! DOM page-marker collection, unavailable-element redaction, and canonical
//! Markdown alignment (`#4757` / `#4864`): walks an already-parsed DOM tree in
//! document order without compiling CSS selectors or re-parsing HTML, strips
//! `data-goodfetch-unavailable` / `data-page-unavailable` nodes before Markdown
//! conversion or readability runs, and aligns page spans and zero-width
//! unavailable boundaries onto canonical Markdown.

use std::collections::HashSet;

use dom_query::{NodeData, NodeId, NodeRef};
use goodfetch_counted_work::ParsedHtml;
use goodfetch_protocol::page::{RangeUnit, UnavailableRange};

use super::{CanonicalExtraction, PageByteSpan};
use crate::markdown::markdown;

/// Raw page marker collected from a parsed DOM tree before the main-content
/// step consumes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RawPageMarker {
    Available {
        page: u32,
        markdown: String,
        /// Whether this chunk continues the immediately preceding available
        /// span from the same `data-goodfetch-page` element without an
        /// unavailable or unannotated break in between.
        continue_span: bool,
    },
    /// Kept unannotated content preceding an unavailable element, advancing the
    /// alignment cursor without emitting a [`PageByteSpan`].
    ContentAnchor {
        markdown: String,
    },
    Unavailable {
        page: Option<u32>,
        reason: String,
    },
}

enum WalkStep<'a> {
    Enter(NodeRef<'a>),
    ExitPage { previous_page: Option<u32> },
    FlushPending,
}

struct MarkerWalk<'a> {
    ancestors_of_marker: HashSet<NodeId>,
    remaining_unavailable: usize,
    markers: Vec<RawPageMarker>,
    pending_nodes: Vec<NodeRef<'a>>,
    current_page: Option<u32>,
    can_continue_span: bool,
    removed_any: bool,
}

impl<'a> MarkerWalk<'a> {
    fn flush_pending(&mut self) {
        if self.pending_nodes.is_empty() {
            return;
        }
        if self.current_page.is_none() && self.remaining_unavailable == 0 {
            self.pending_nodes.clear();
            return;
        }
        let rendered = markdown(self.pending_nodes.drain(..));
        if rendered.is_empty() {
            return;
        }
        if let Some(page) = self.current_page {
            let continue_span = self.can_continue_span;
            self.can_continue_span = true;
            self.markers.push(RawPageMarker::Available {
                page,
                markdown: rendered,
                continue_span,
            });
        } else {
            self.can_continue_span = false;
            self.markers
                .push(RawPageMarker::ContentAnchor { markdown: rendered });
        }
    }

    fn visit_element(&mut self, node: NodeRef<'a>, stack: &mut Vec<WalkStep<'a>>) {
        match page_marker_attrs(node) {
            Some((page, Some(reason))) => {
                self.flush_pending();
                node.remove_from_parent();
                self.removed_any = true;
                self.remaining_unavailable = self.remaining_unavailable.saturating_sub(1);
                self.can_continue_span = false;
                self.markers
                    .push(RawPageMarker::Unavailable { page, reason });
            }
            Some((Some(page), None)) => {
                self.flush_pending();
                self.can_continue_span = false;
                if self.ancestors_of_marker.contains(&node.id) {
                    let previous_page = self.current_page.replace(page);
                    stack.push(WalkStep::ExitPage { previous_page });
                    stack.extend(node.children_it(true).map(WalkStep::Enter));
                } else {
                    let rendered = markdown(std::iter::once(node));
                    if !rendered.is_empty() {
                        self.markers.push(RawPageMarker::Available {
                            page,
                            markdown: rendered,
                            continue_span: false,
                        });
                    }
                }
            }
            Some((None, None)) | None => {
                if self.ancestors_of_marker.contains(&node.id) {
                    self.flush_pending();
                    stack.push(WalkStep::FlushPending);
                    stack.extend(node.children_it(true).map(WalkStep::Enter));
                } else {
                    self.pending_nodes.push(node);
                }
            }
        }
    }
}

fn mark_ancestors(node: NodeRef<'_>, stop_id: NodeId, ancestors: &mut HashSet<NodeId>) {
    let mut cur = node.parent();
    while let Some(parent) = cur {
        if !ancestors.insert(parent.id) || parent.id == stop_id {
            break;
        }
        cur = parent.parent();
    }
}

fn scan_marker_ancestors(body: NodeRef<'_>) -> (HashSet<NodeId>, bool, usize) {
    let mut ancestors = HashSet::new();
    let mut has_any_page = false;
    let mut unavailable_count = 0usize;
    let mut stack: Vec<NodeRef<'_>> = body.children_it(true).collect();

    while let Some(node) = stack.pop() {
        if !node.is_element() {
            continue;
        }
        match page_marker_attrs(node) {
            Some((_, Some(_))) => {
                unavailable_count += 1;
                mark_ancestors(node, body.id, &mut ancestors);
            }
            Some((Some(_), None)) => {
                has_any_page = true;
                mark_ancestors(node, body.id, &mut ancestors);
                stack.extend(node.children_it(true));
            }
            Some((None, None)) | None => {
                stack.extend(node.children_it(true));
            }
        }
    }

    (ancestors, has_any_page, unavailable_count)
}

/// Collects page-annotated sections (`data-goodfetch-page` / `data-page`) and
/// unavailable markers (`data-goodfetch-unavailable` / `data-page-unavailable`)
/// directly from an already-parsed DOM tree without compiling CSS selectors or
/// re-parsing HTML, removing every unavailable element (including nested
/// unavailable descendants inside available sections) in true document order
/// before Markdown conversion or readability runs. Returns `(markers, removed_any)`.
pub(crate) fn collect_and_redact_page_markers(tree: &ParsedHtml) -> (Vec<RawPageMarker>, bool) {
    let Some(body) = tree.body() else {
        return (Vec::new(), false);
    };
    let (ancestors_of_marker, has_any_page, remaining_unavailable) = scan_marker_ancestors(body);
    if !has_any_page && remaining_unavailable == 0 {
        return (Vec::new(), false);
    }

    let mut walk = MarkerWalk {
        ancestors_of_marker,
        remaining_unavailable,
        markers: Vec::new(),
        pending_nodes: Vec::new(),
        current_page: None,
        can_continue_span: false,
        removed_any: false,
    };
    let mut stack: Vec<WalkStep<'_>> = body.children_it(true).map(WalkStep::Enter).collect();

    while let Some(step) = stack.pop() {
        match step {
            WalkStep::ExitPage { previous_page } => {
                walk.flush_pending();
                walk.current_page = previous_page;
                walk.can_continue_span = false;
            }
            WalkStep::FlushPending => {
                walk.flush_pending();
            }
            WalkStep::Enter(node) => {
                if node.is_element() {
                    walk.visit_element(node, &mut stack);
                } else if node.is_text() {
                    walk.pending_nodes.push(node);
                }
            }
        }
    }
    walk.flush_pending();

    (walk.markers, walk.removed_any)
}

/// Removes elements annotated with `data-goodfetch-unavailable` or
/// `data-page-unavailable` from `tree` without rendering any page markdown.
/// Returns `true` when at least one element was removed.
pub(crate) fn redact_unavailable_nodes(tree: &ParsedHtml) -> bool {
    let Some(body) = tree.body() else {
        return false;
    };
    let mut removed_any = false;
    let mut stack: Vec<NodeRef<'_>> = body.children_it(true).collect();
    while let Some(node) = stack.pop() {
        if !node.is_element() {
            continue;
        }
        if let Some((_, Some(_))) = page_marker_attrs(node) {
            node.remove_from_parent();
            removed_any = true;
            continue;
        }
        stack.extend(node.children_it(true));
    }
    removed_any
}

/// Aligns collected DOM [`RawPageMarker`]s onto `canonical_markdown` in
/// ascending document order so both `full` and `main`/`fit` extractions retain
/// exact per-page byte spans and zero-width unavailable-page boundaries.
pub(crate) fn align_page_markers(
    canonical_markdown: String,
    markers: &[RawPageMarker],
) -> CanonicalExtraction {
    if markers.is_empty() {
        return CanonicalExtraction {
            markdown: canonical_markdown,
            page_spans: Vec::new(),
            unavailable_ranges: Vec::new(),
        };
    }

    let mut page_spans: Vec<PageByteSpan> = Vec::new();
    let mut unavailable_ranges = Vec::new();
    let mut cursor = 0usize;
    let mut separated = true;

    for marker in markers {
        match marker {
            RawPageMarker::Unavailable { page, reason } => {
                let pos = cursor as u64;
                unavailable_ranges.push(UnavailableRange {
                    start: pos,
                    end: pos,
                    unit: RangeUnit::Utf8Bytes,
                    page: *page,
                    reason: reason.clone(),
                });
                separated = true;
            }
            RawPageMarker::ContentAnchor { markdown } => {
                if let Some((_, end)) = align_markdown_span(&canonical_markdown, cursor, markdown) {
                    cursor = end;
                }
                separated = true;
            }
            RawPageMarker::Available {
                page,
                markdown,
                continue_span,
            } => {
                if let Some((start, end)) =
                    align_markdown_span(&canonical_markdown, cursor, markdown)
                {
                    if *continue_span
                        && !separated
                        && let Some(last) = page_spans.last_mut()
                        && last.page == *page
                    {
                        last.end = end;
                    } else {
                        page_spans.push(PageByteSpan {
                            page: *page,
                            start,
                            end,
                        });
                    }
                    cursor = end;
                    separated = false;
                }
            }
        }
    }

    CanonicalExtraction {
        markdown: canonical_markdown,
        page_spans,
        unavailable_ranges,
    }
}

fn find_line_bounded(haystack: &str, from: usize, needle: &str) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let mut search_from = from;
    while search_from <= haystack.len() {
        let rel = haystack[search_from..].find(needle)?;
        let start = search_from + rel;
        let end = start + needle.len();
        let starts_at_line = start == 0 || bytes[start - 1] == b'\n';
        let ends_at_line = end == bytes.len() || matches!(bytes[end], b'\n' | b'\r');
        if starts_at_line && ends_at_line {
            return Some(start);
        }
        let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
        search_from = start + step;
    }
    None
}

fn find_aligned_line(canonical_markdown: &str, scan: usize, line: &str) -> Option<(usize, usize)> {
    if let Some(start) = find_line_bounded(canonical_markdown, scan, line) {
        return Some((start, start + line.len()));
    }
    // `dom_smoothie` demotes `<h1>` to `<h2>` in main-content output, so a
    // pre-readability `# Heading` line aligns to `## Heading`.
    if line.starts_with("# ") {
        let demoted = format!("#{line}");
        if let Some(start) = find_line_bounded(canonical_markdown, scan, &demoted) {
            return Some((start, start + demoted.len()));
        }
    }
    None
}

fn align_markdown_span(
    canonical_markdown: &str,
    cursor: usize,
    section_markdown: &str,
) -> Option<(usize, usize)> {
    let trimmed = section_markdown.trim_matches(['\r', '\n']);
    if trimmed.is_empty() || cursor >= canonical_markdown.len() {
        return None;
    }
    if let Some(start) = find_line_bounded(canonical_markdown, cursor, trimmed) {
        return Some((start, start + trimmed.len()));
    }
    // Fallback line-by-line alignment when an extractor altered spacing,
    // demoted `<h1>` to `<h2>`, or dropped boilerplate inside a page section.
    let mut page_start: Option<usize> = None;
    let mut page_end = cursor;
    let mut scan = cursor;
    for line in trimmed
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
    {
        if let Some((start, end)) = find_aligned_line(canonical_markdown, scan, line) {
            page_start.get_or_insert(start);
            page_end = end;
            scan = end;
        }
    }
    page_start.map(|start| (start, page_end))
}

fn page_marker_attrs(node: NodeRef<'_>) -> Option<(Option<u32>, Option<String>)> {
    node.query(|n| {
        let NodeData::Element(el) = &n.data else {
            return None;
        };
        let mut page: Option<u32> = None;
        let mut unavailable: Option<String> = None;
        for attr in &el.attrs {
            match attr.name.local.as_ref() {
                "data-goodfetch-page" | "data-page" => {
                    page = attr.value.trim().parse::<u32>().ok().filter(|&p| p >= 1);
                }
                "data-goodfetch-unavailable" | "data-page-unavailable" => {
                    let text = attr.value.trim();
                    let reason = if text.is_empty() || text.eq_ignore_ascii_case("true") {
                        "content unavailable".to_owned()
                    } else {
                        text.to_owned()
                    };
                    unavailable = Some(reason);
                }
                _ => {}
            }
        }
        (page.is_some() || unavailable.is_some()).then_some((page, unavailable))
    })
    .flatten()
}
