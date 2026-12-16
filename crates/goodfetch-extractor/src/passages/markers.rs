//! DOM page-marker collection and unavailable-element redaction (`#4757` /
//! `#4864`): walks an already-parsed DOM tree once in pre-order without
//! compiling CSS selectors or re-parsing HTML, assigns monotonic document
//! indices and enclosing page numbers to surviving nodes, removes
//! `data-goodfetch-unavailable` / `data-page-unavailable` elements in place,
//! and records byte split offsets when adjacent text nodes are merged across
//! redacted inline boundaries.

use std::collections::HashMap;

use dom_query::{NodeData, NodeId, NodeRef};
use goodfetch_counted_work::ParsedHtml;

/// Document-order position and page attribution of one surviving DOM node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NodeMeta {
    /// Monotonically increasing pre-order document index assigned during the
    /// single pre-redaction walk.
    pub(crate) ord: u32,
    /// Enclosing 1-based page number (`data-goodfetch-page` / `data-page`), if any.
    pub(crate) page: Option<u32>,
}

/// An inline boundary inside a merged text node where a redacted element or
/// page boundary previously sat before adjacent text nodes were merged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TextSplit {
    /// UTF-8 byte offset in the merged text node's raw contents where the right
    /// text segment begins.
    pub(crate) raw_byte_offset: usize,
    /// Pre-order `ord` of the right text segment.
    pub(crate) right_ord: u32,
    /// Page attribution of the right text segment.
    pub(crate) right_page: Option<u32>,
}

/// An unavailable element removed from the DOM, positioned by its pre-order
/// document index so the Markdown renderer places its zero-width boundary at
/// the exact emitted byte offset without scanning rendered text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UnavailableMark {
    pub(crate) ord: u32,
    pub(crate) page: Option<u32>,
    pub(crate) reason: String,
}

/// Per-node document order, page attribution, unavailable marks, and merged
/// text-node split points collected in a single pre-order walk of a parsed DOM.
#[derive(Clone, Debug, Default)]
pub(crate) struct DomMarkerMap {
    pub(crate) nodes: HashMap<NodeId, NodeMeta>,
    pub(crate) unavailable: Vec<UnavailableMark>,
    pub(crate) splits: HashMap<NodeId, Vec<TextSplit>>,
}

enum WalkStep<'a> {
    Enter(NodeRef<'a>),
    ExitPage(Option<u32>),
}

/// Walks `tree`'s `<body>` in pre-order, removing every unavailable element
/// (`data-goodfetch-unavailable` / `data-page-unavailable`) and recording
/// [`NodeMeta`] for every surviving node plus [`TextSplit`] boundaries when
/// redaction merges adjacent text nodes. Returns `(Some(map), removed_any)`
/// when at least one page or unavailable marker exists, else `(None, false)`.
pub(crate) fn collect_and_redact_dom_markers(tree: &ParsedHtml) -> (Option<DomMarkerMap>, bool) {
    let Some(body) = tree.body() else {
        return (None, false);
    };
    collect_from_root(body, false)
}

/// Collects page and unavailable markers directly from a detached [`Article`]
/// root (such as `Found::of_html` from `trafilatura` or an Extractor Plugin)
/// whose [`NodeId`]s do not share the original page's arena.
pub(crate) fn collect_article_page_markers(root: NodeRef<'_>) -> Option<DomMarkerMap> {
    collect_from_root(root, root.is_element()).0
}

fn collect_from_root(root: NodeRef<'_>, include_root: bool) -> (Option<DomMarkerMap>, bool) {
    let mut map = DomMarkerMap::default();
    let mut stack: Vec<WalkStep<'_>> = if include_root {
        vec![WalkStep::Enter(root)]
    } else {
        root.children_it(true).map(WalkStep::Enter).collect()
    };

    let mut next_ord = 0u32;
    let mut current_page: Option<u32> = None;
    let mut has_any_page = false;
    let mut removed_any = false;

    while let Some(step) = stack.pop() {
        match step {
            WalkStep::ExitPage(previous_page) => {
                current_page = previous_page;
            }
            WalkStep::Enter(node) => {
                if node.is_element() {
                    let ord = next_ord;
                    next_ord = next_ord.saturating_add(1);
                    match page_marker_attrs(node) {
                        Some((page_attr, Some(reason))) => {
                            node.remove_from_parent();
                            removed_any = true;
                            map.unavailable.push(UnavailableMark {
                                ord,
                                page: page_attr,
                                reason,
                            });
                        }
                        Some((Some(page), None)) => {
                            has_any_page = true;
                            map.nodes.insert(
                                node.id,
                                NodeMeta {
                                    ord,
                                    page: Some(page),
                                },
                            );
                            let previous = current_page.replace(page);
                            stack.push(WalkStep::ExitPage(previous));
                            stack.extend(node.children_it(true).map(WalkStep::Enter));
                        }
                        Some((None, None)) | None => {
                            map.nodes.insert(
                                node.id,
                                NodeMeta {
                                    ord,
                                    page: current_page,
                                },
                            );
                            stack.extend(node.children_it(true).map(WalkStep::Enter));
                        }
                    }
                } else if node.is_text() {
                    let ord = next_ord;
                    next_ord = next_ord.saturating_add(1);
                    map.nodes.insert(
                        node.id,
                        NodeMeta {
                            ord,
                            page: current_page,
                        },
                    );
                }
            }
        }
    }

    if !has_any_page && map.unavailable.is_empty() {
        return (None, false);
    }

    if removed_any {
        merge_texts_with_markers(root, &mut map);
    }

    (Some(map), removed_any)
}

/// Merges adjacent text nodes left side by side after redaction while recording
/// [`TextSplit`] boundaries whenever an unavailable element or page boundary
/// separated the merged text nodes.
fn merge_texts_with_markers(root: NodeRef<'_>, map: &mut DomMarkerMap) {
    let mut next = vec![root];
    while let Some(node) = next.pop() {
        let mut previous: Option<(NodeRef<'_>, Option<NodeMeta>)> = None;
        for child in node.children_it(false).collect::<Vec<_>>() {
            if child.is_text() {
                let child_meta = map.nodes.get(&child.id).copied();
                if let Some((prev_node, prev_meta)) = previous {
                    let prev_text = prev_node.text();
                    let prev_len = prev_text.len();
                    let joined = format!("{prev_text}{}", child.text());
                    prev_node.set_text(joined);
                    child.remove_from_parent();
                    if let Some(right) = child_meta {
                        let needs_split = match prev_meta {
                            Some(left) => {
                                left.page != right.page
                                    || has_unavailable_between(
                                        &map.unavailable,
                                        left.ord,
                                        right.ord,
                                    )
                            }
                            None => true,
                        };
                        if needs_split {
                            map.splits.entry(prev_node.id).or_default().push(TextSplit {
                                raw_byte_offset: prev_len,
                                right_ord: right.ord,
                                right_page: right.page,
                            });
                        }
                        previous = Some((prev_node, Some(right)));
                    }
                    continue;
                }
                previous = Some((child, child_meta));
            } else {
                if child.is_element() {
                    next.push(child);
                }
                previous = None;
            }
        }
    }
}

fn has_unavailable_between(unavailable: &[UnavailableMark], left_ord: u32, right_ord: u32) -> bool {
    let idx = unavailable.partition_point(|mark| mark.ord <= left_ord);
    unavailable
        .get(idx)
        .is_some_and(|mark| mark.ord < right_ord)
}

/// Removes elements annotated with `data-goodfetch-unavailable` or
/// `data-page-unavailable` from `tree` without building a [`DomMarkerMap`].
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

/// Fast ASCII case-insensitive hint check for whether `html` may contain any
/// page or unavailable marker attribute (`data-goodfetch-page`, `data-page`,
/// `data-goodfetch-unavailable`, or `data-page-unavailable`).
pub(crate) fn has_marker_attr_hint(html: &str) -> bool {
    let bytes = html.as_bytes();
    contains_ascii_ignore_case(bytes, b"data-goodfetch-page")
        || contains_ascii_ignore_case(bytes, b"data-page")
        || contains_ascii_ignore_case(bytes, b"goodfetch-unavailable")
}

/// Fast ASCII case-insensitive hint check for whether `html` may contain an
/// unavailable marker attribute (`data-goodfetch-unavailable` or
/// `data-page-unavailable`).
pub(crate) fn has_unavailable_attr_hint(html: &str) -> bool {
    let bytes = html.as_bytes();
    contains_ascii_ignore_case(bytes, b"goodfetch-unavailable")
        || contains_ascii_ignore_case(bytes, b"page-unavailable")
}

fn contains_ascii_ignore_case(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return true;
    };
    haystack.windows(needle.len()).any(|window| {
        window[0].eq_ignore_ascii_case(&first) && window[1..].eq_ignore_ascii_case(rest)
    })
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
