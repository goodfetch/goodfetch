//! DOM page-marker collection and unavailable-element redaction (`#4757` /
//! `#4864`): walks an already-parsed DOM tree once in pre-order without
//! compiling CSS selectors or re-parsing HTML, assigns monotonic document
//! indices and enclosing page numbers to surviving nodes, removes
//! `data-goodfetch-unavailable` / `data-page-unavailable` elements in place,
//! and records byte split offsets when adjacent text nodes are merged across
//! redacted inline boundaries.

use std::collections::{BTreeMap, HashMap};

use dom_query::{NodeData, NodeId, NodeRef};
use goodfetch_counted_work::ParsedHtml;
use goodfetch_protocol::page::{RangeUnit, UnavailableRange};

use super::CanonicalExtraction;
use crate::extractor::Article;

/// Prepared marker state for a detached [`Article`] (`preserves_node_ids == false`)
/// so both `main` and `fit` slices share one sentinel-stripping walk and fail
/// closed if any source-tree unavailable mark was dropped by the extractor.
pub(crate) struct DetachedMarkers {
    pub(crate) markers: Option<DomMarkerMap>,
    pub(crate) unlocalized: Vec<UnavailableMark>,
}

/// Collects page and unavailable markers from a detached `article` once,
/// clearing any cached raw HTML when sentinel elements were removed, and
/// computes any source-tree unavailable marks missing from `article`.
pub(crate) fn prepare_detached_markers(
    article: &mut Article,
    source_markers: Option<&DomMarkerMap>,
) -> DetachedMarkers {
    let (mut markers, removed_any) = collect_article_page_markers(article.root());
    if removed_any {
        article.html = None;
    }
    let unlocalized = collect_unlocalized_unavailable(source_markers, markers.as_mut());
    DetachedMarkers {
        markers,
        unlocalized,
    }
}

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
    pub(crate) parent: Option<NodeId>,
    pub(crate) sentinel_tag: &'static str,
    pub(crate) sentinel_id: Option<usize>,
}

/// Per-node document order, page attribution, unavailable marks, and merged
/// text-node split points collected in a single pre-order walk of a parsed DOM.
#[derive(Clone, Debug, Default)]
pub(crate) struct DomMarkerMap {
    pub(crate) nodes: HashMap<NodeId, NodeMeta>,
    pub(crate) unavailable: Vec<UnavailableMark>,
    pub(crate) splits: HashMap<NodeId, Vec<TextSplit>>,
    /// Exclusive upper-bound pre-order index (`end_ord`) for table subtrees
    /// (`<thead>`, `<caption>`) that the Markdown renderer may hoist ahead of
    /// earlier DOM siblings, so unavailable marks inside hoisted subtrees are
    /// pinned at their rendered position.
    pub(crate) subtree_end: HashMap<NodeId, u32>,
    /// Inclusive `(min_ord, max_ord)` pre-order bounds observed for each 1-based
    /// page number during the walk, used to detect reordered sentinels in
    /// detached `Found::of_html` extractions.
    pub(crate) page_bounds: BTreeMap<u32, (u32, u32)>,
}

impl DomMarkerMap {
    fn record_page_ord(&mut self, page: Option<u32>, ord: u32) {
        if let Some(p) = page {
            self.page_bounds
                .entry(p)
                .and_modify(|(min_ord, max_ord)| {
                    *min_ord = (*min_ord).min(ord);
                    *max_ord = (*max_ord).max(ord);
                })
                .or_insert((ord, ord));
        }
    }
}

enum WalkStep<'a> {
    Enter(NodeRef<'a>),
    ExitPage(Option<u32>),
    ExitSubtree(NodeId),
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
/// whose [`NodeId`]s do not share the original page's arena. Returns
/// `(markers, removed_any)`.
pub(crate) fn collect_article_page_markers(root: NodeRef<'_>) -> (Option<DomMarkerMap>, bool) {
    collect_from_root(root, root.is_element())
}

/// Re-inserts empty, non-rendering unavailable sentinel elements into `tree`
/// right before a detached extractor (`BuiltIn::Trafilatura` or custom
/// `Found::of_html`) runs, preserving exact block/inline/table boundary
/// positions without leaking any redacted child text.
pub(crate) fn insert_unavailable_sentinels(tree: &ParsedHtml, markers: &mut DomMarkerMap) {
    if markers.unavailable.is_empty() {
        return;
    }
    let mut node_ords: HashMap<NodeId, u32> = markers
        .nodes
        .iter()
        .map(|(&id, meta)| (id, meta.ord))
        .collect();
    let mut node_splits = markers.splits.clone();

    for (idx, mark) in markers.unavailable.iter().enumerate() {
        let Some(parent) = mark.parent.and_then(|id| tree.tree.get(&id)) else {
            continue;
        };
        let sentinel = tree.tree.new_element(mark.sentinel_tag);
        sentinel.set_attr("data-goodfetch-unavailable", &mark.reason);
        sentinel.set_attr("data-goodfetch-unavailable-id", &idx.to_string());
        if let Some(page) = mark.page {
            sentinel.set_attr("data-goodfetch-page", &page.to_string());
        }

        let mut inserted = false;
        let children: Vec<NodeRef<'_>> = parent.children_it(false).collect();
        for child in children {
            let child_ord = node_ords.get(&child.id).copied();
            if child_ord.is_some_and(|ord| ord > mark.ord) {
                child.insert_before(&sentinel);
                node_ords.insert(sentinel.id, mark.ord);
                inserted = true;
                break;
            }
            if child.is_text()
                && let Some(splits) = node_splits.get(&child.id)
                && let Some(split_pos) = splits.iter().position(|s| s.right_ord > mark.ord)
            {
                let split = splits[split_pos];
                let full_text = child.text().to_string();
                if split.raw_byte_offset <= full_text.len()
                    && full_text.is_char_boundary(split.raw_byte_offset)
                {
                    let (left, right) = full_text.split_at(split.raw_byte_offset);
                    child.set_text(left);
                    let right_node = tree.tree.new_text(right);
                    if let Some(next) = child.next_sibling() {
                        next.insert_before(&sentinel);
                        next.insert_before(&right_node);
                    } else {
                        parent.append_child(&sentinel);
                        parent.append_child(&right_node);
                    }
                    node_ords.insert(sentinel.id, mark.ord);
                    node_ords.insert(right_node.id, split.right_ord);
                    markers.nodes.insert(
                        right_node.id,
                        NodeMeta {
                            ord: split.right_ord,
                            page: split.right_page,
                        },
                    );
                    let remaining: Vec<TextSplit> = splits[split_pos + 1..]
                        .iter()
                        .map(|s| TextSplit {
                            raw_byte_offset: s.raw_byte_offset - split.raw_byte_offset,
                            right_ord: s.right_ord,
                            right_page: s.right_page,
                        })
                        .collect();
                    if let Some(cur) = node_splits.get_mut(&child.id) {
                        cur.truncate(split_pos);
                    }
                    if let Some(cur) = markers.splits.get_mut(&child.id) {
                        cur.truncate(split_pos);
                    }
                    if !remaining.is_empty() {
                        node_splits.insert(right_node.id, remaining.clone());
                        markers.splits.insert(right_node.id, remaining);
                    }
                    inserted = true;
                    break;
                }
            }
        }
        if !inserted {
            parent.append_child(&sentinel);
            node_ords.insert(sentinel.id, mark.ord);
        }
    }
}

/// Removes any injected `data-goodfetch-unavailable-id` sentinels from `root`
/// (used when a custom wrapper delegating to a node-ID-preserving extractor
/// returned `preserves_node_ids = true` after sentinels were injected),
/// re-merging any adjacent text nodes that sentinel injection split and
/// restoring their [`TextSplit`] boundaries in `markers`.
pub(crate) fn strip_injected_sentinels(
    root: NodeRef<'_>,
    markers: Option<&mut DomMarkerMap>,
) -> bool {
    let mut removed_any = false;
    let mut stack: Vec<NodeRef<'_>> = root.children_it(true).collect();
    while let Some(node) = stack.pop() {
        if !node.is_element() {
            continue;
        }
        if node.attr("data-goodfetch-unavailable-id").is_some() {
            node.remove_from_parent();
            removed_any = true;
            continue;
        }
        stack.extend(node.children_it(true));
    }
    if removed_any && let Some(map) = markers {
        merge_texts_with_markers(root, map);
    }
    removed_any
}

fn sentinel_respects_page_order(
    source_ord: u32,
    article_ord: u32,
    source_bounds: &BTreeMap<u32, (u32, u32)>,
    article_bounds: &BTreeMap<u32, (u32, u32)>,
) -> bool {
    for (&page, &(art_min, art_max)) in article_bounds {
        let Some(&(src_min, src_max)) = source_bounds.get(&page) else {
            continue;
        };
        if art_min < article_ord && src_min >= source_ord {
            return false;
        }
        if art_max > article_ord && src_max <= source_ord {
            return false;
        }
    }
    true
}

/// Returns every source-tree [`UnavailableMark`] that was not faithfully
/// localized in a detached article's collected markers (for example when a
/// custom `Found::of_html` extractor stripped, duplicated, or reordered
/// unavailable sentinels after source-tree redaction).
pub(crate) fn collect_unlocalized_unavailable(
    source_markers: Option<&DomMarkerMap>,
    article_markers: Option<&mut DomMarkerMap>,
) -> Vec<UnavailableMark> {
    let Some(source) = source_markers else {
        return Vec::new();
    };
    if source.unavailable.is_empty() {
        return Vec::new();
    }
    let mut matched: Vec<Option<usize>> = vec![None; source.unavailable.len()];
    let mut tainted: Vec<bool> = vec![false; source.unavailable.len()];
    if let Some(article) = article_markers
        && !article.unavailable.is_empty()
    {
        let source_bounds = &source.page_bounds;
        let article_bounds = &article.page_bounds;
        let mut keep_article = vec![true; article.unavailable.len()];
        let mut last_sentinel: Option<(usize, usize)> = None;

        for (art_idx, mark) in article.unavailable.iter().enumerate() {
            let Some(id) = mark.sentinel_id else {
                continue;
            };
            if id >= source.unavailable.len() {
                keep_article[art_idx] = false;
                continue;
            }
            if let Some(prev_art_idx) = matched[id] {
                tainted[id] = true;
                keep_article[prev_art_idx] = false;
                keep_article[art_idx] = false;
                continue;
            }
            if let Some((prev_id, prev_art_idx)) = last_sentinel
                && id <= prev_id
            {
                tainted[id] = true;
                tainted[prev_id] = true;
                keep_article[prev_art_idx] = false;
                keep_article[art_idx] = false;
                matched[id] = Some(art_idx);
                continue;
            }
            if !sentinel_respects_page_order(
                source.unavailable[id].ord,
                mark.ord,
                source_bounds,
                article_bounds,
            ) {
                tainted[id] = true;
                keep_article[art_idx] = false;
                matched[id] = Some(art_idx);
                continue;
            }
            matched[id] = Some(art_idx);
            last_sentinel = Some((id, art_idx));
        }

        for (art_idx, mark) in article.unavailable.iter().enumerate() {
            if mark.sentinel_id.is_some() {
                continue;
            }
            if let Some(idx) = source
                .unavailable
                .iter()
                .enumerate()
                .find(|(i, s)| {
                    matched[*i].is_none()
                        && !tainted[*i]
                        && s.page == mark.page
                        && s.reason == mark.reason
                        && sentinel_respects_page_order(
                            s.ord,
                            mark.ord,
                            source_bounds,
                            article_bounds,
                        )
                })
                .map(|(i, _)| i)
            {
                matched[idx] = Some(art_idx);
            }
        }

        let mut keep_iter = keep_article.into_iter();
        article
            .unavailable
            .retain(|_| keep_iter.next().unwrap_or(true));
    }
    source
        .unavailable
        .iter()
        .enumerate()
        .filter(|(i, _)| matched[*i].is_none() || tainted[*i])
        .map(|(_, mark)| mark.clone())
        .collect()
}

/// Fails closed for any unlocalized source-tree unavailable marks on a detached
/// article by covering the entire rendered Markdown span so `resolve_passage`
/// never accepts citations spanning redacted content.
pub(crate) fn append_unlocalized_unavailable(
    canonical: &mut CanonicalExtraction,
    unlocalized: &[UnavailableMark],
) {
    if unlocalized.is_empty() {
        return;
    }
    let end = canonical.markdown.len() as u64;
    for mark in unlocalized {
        canonical.unavailable_ranges.push(UnavailableRange {
            start: 0,
            end,
            unit: RangeUnit::Utf8Bytes,
            page: mark.page,
            reason: mark.reason.clone(),
        });
    }
    canonical
        .unavailable_ranges
        .sort_by_key(|range| (range.start, range.end));
}

fn sentinel_tag_for(node: NodeRef<'_>) -> &'static str {
    node.query(|n| {
        let NodeData::Element(el) = &n.data else {
            return "span";
        };
        match el.name.local.as_ref() {
            "tr" => "tr",
            "td" => "td",
            "th" => "th",
            "li" => "li",
            _ => "span",
        }
    })
    .unwrap_or("span")
}

fn tracks_subtree_end(node: NodeRef<'_>) -> bool {
    node.query(|n| {
        let NodeData::Element(el) = &n.data else {
            return false;
        };
        match el.name.local.as_ref() {
            "thead" | "caption" => true,
            "span" => {
                el.attrs.len() == 1
                    && el.attrs[0].name.local.as_ref() == "class"
                    && matches!(
                        el.attrs[0].value.as_ref(),
                        "math math-inline" | "math math-display"
                    )
            }
            _ => false,
        }
    })
    .unwrap_or(false)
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
            WalkStep::ExitSubtree(id) => {
                map.subtree_end.insert(id, next_ord);
            }
            WalkStep::Enter(node) => {
                if node.is_element() {
                    let ord = next_ord;
                    next_ord = next_ord.saturating_add(1);
                    match page_marker_attrs(node) {
                        Some((page_attr, Some(reason), sentinel_id)) => {
                            let parent = node.parent().map(|p| p.id);
                            let sentinel_tag = sentinel_tag_for(node);
                            node.remove_from_parent();
                            removed_any = true;
                            map.unavailable.push(UnavailableMark {
                                ord,
                                page: page_attr.or(current_page),
                                reason,
                                parent,
                                sentinel_tag,
                                sentinel_id,
                            });
                        }
                        Some((Some(page), None, _)) => {
                            has_any_page = true;
                            map.record_page_ord(Some(page), ord);
                            map.nodes.insert(
                                node.id,
                                NodeMeta {
                                    ord,
                                    page: Some(page),
                                },
                            );
                            if tracks_subtree_end(node) {
                                stack.push(WalkStep::ExitSubtree(node.id));
                            }
                            let previous = current_page.replace(page);
                            stack.push(WalkStep::ExitPage(previous));
                            stack.extend(node.children_it(true).map(WalkStep::Enter));
                        }
                        Some((None, None, _)) | None => {
                            map.record_page_ord(current_page, ord);
                            map.nodes.insert(
                                node.id,
                                NodeMeta {
                                    ord,
                                    page: current_page,
                                },
                            );
                            if tracks_subtree_end(node) {
                                stack.push(WalkStep::ExitSubtree(node.id));
                            }
                            stack.extend(node.children_it(true).map(WalkStep::Enter));
                        }
                    }
                } else if node.is_text() {
                    let ord = next_ord;
                    next_ord = next_ord.saturating_add(1);
                    map.record_page_ord(current_page, ord);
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

fn tail_meta_for(
    node_id: NodeId,
    base_meta: Option<NodeMeta>,
    map: &DomMarkerMap,
) -> Option<NodeMeta> {
    map.splits
        .get(&node_id)
        .and_then(|splits| splits.last())
        .map(|last| NodeMeta {
            ord: last.right_ord,
            page: last.right_page,
        })
        .or(base_meta)
}

/// Merges adjacent text nodes left side by side after redaction while recording
/// [`TextSplit`] boundaries whenever an unavailable element or page boundary
/// separated the merged text nodes, preserving any existing [`TextSplit`]
/// entries on either side.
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
                    let child_splits = map.splits.remove(&child.id);
                    let mut new_tail = prev_meta;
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
                        new_tail = Some(right);
                    }
                    if let Some(splits) = child_splits {
                        let entry = map.splits.entry(prev_node.id).or_default();
                        for s in splits {
                            new_tail = Some(NodeMeta {
                                ord: s.right_ord,
                                page: s.right_page,
                            });
                            entry.push(TextSplit {
                                raw_byte_offset: prev_len + s.raw_byte_offset,
                                right_ord: s.right_ord,
                                right_page: s.right_page,
                            });
                        }
                    }
                    previous = Some((prev_node, new_tail));
                    continue;
                }
                let tail = tail_meta_for(child.id, child_meta, map);
                previous = Some((child, tail));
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
        if let Some((_, Some(_), _)) = page_marker_attrs(node) {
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

fn page_marker_attrs(node: NodeRef<'_>) -> Option<(Option<u32>, Option<String>, Option<usize>)> {
    node.query(|n| {
        let NodeData::Element(el) = &n.data else {
            return None;
        };
        let mut page: Option<u32> = None;
        let mut unavailable: Option<String> = None;
        let mut sentinel_id: Option<usize> = None;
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
                "data-goodfetch-unavailable-id" => {
                    sentinel_id = attr.value.trim().parse::<usize>().ok();
                }
                _ => {}
            }
        }
        (page.is_some() || unavailable.is_some()).then_some((page, unavailable, sentinel_id))
    })
    .flatten()
}
