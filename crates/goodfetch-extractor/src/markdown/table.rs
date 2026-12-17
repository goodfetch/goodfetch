//! GFM table conversion parameterized on [`TrackSink`] so both plain Markdown
//! (`NoTrack`) and tracked canonical extraction (`SpanTrack`) share one single
//! table formatter with row-level page and unavailable-boundary attribution.

use dom_query::NodeRef;

use super::track::TrackSink;
use super::{MAX_DEPTH, TagKind, WalkContext, tag_of, walk_element_children, walk_flattened};
use crate::passages::NodeMeta;

struct TableRow<B> {
    cells: Vec<(String, B)>,
    meta: Option<NodeMeta>,
    end_meta: Option<NodeMeta>,
}

/// A `<table>` with headers: every row's cells in order, row headers
/// included, its first row (its `<thead>`'s when it has one) as the header
/// row GFM requires. A table with no header cell is a layout table, and a
/// table inside a cell cannot be a GFM table: both fall back to walking
/// their children as block content.
pub(super) fn render_table<'a, S: TrackSink>(
    node: NodeRef<'a>,
    in_cell: bool,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
    sink: &S,
) -> Option<(String, S::Buf)> {
    let remaining_depth = MAX_DEPTH.saturating_sub(child_ctx.depth);
    if in_cell || !has_header_cell(node, remaining_depth) {
        let mut fallback = String::new();
        let mut fallback_buf = sink.new_buf();
        walk_element_children(
            node,
            &mut fallback,
            &mut fallback_buf,
            deferred,
            child_ctx,
            true,
            sink,
        );
        return Some((fallback, fallback_buf));
    }

    let TableSections {
        caption,
        head,
        head_groups,
        body,
    } = collect_table_sections(node, child_ctx, deferred, sink);

    let head_indexed: Vec<(Option<usize>, TableRow<S::Buf>)> = head
        .into_iter()
        .enumerate()
        .filter(|(_, row)| !row.cells.is_empty())
        .map(|(idx, row)| (Some(idx), row))
        .collect();
    let mut all_rows = head_indexed.into_iter().chain(
        body.into_iter()
            .filter(|row| !row.cells.is_empty())
            .map(|row| (None, row)),
    );
    let (header_head_idx, header) = all_rows.next()?;
    let rows: Vec<(Option<usize>, TableRow<S::Buf>)> = all_rows.collect();
    let columns = rows
        .iter()
        .map(|(_, row)| row.cells.len())
        .fold(header.cells.len(), usize::max);

    let mut written = String::from("\n\n");
    let mut written_buf = sink.new_buf();
    if let Some((cap_text, cap_buf, cap_node, cap_hoisted)) = caption {
        write_table_caption(
            &mut written,
            &mut written_buf,
            &cap_text,
            &cap_buf,
            cap_node,
            cap_hoisted,
            sink,
        );
    }
    let table_rows_start = written.len();
    let mut head_row_ranges: Vec<(usize, usize, usize)> = Vec::new();
    push_row_line(&mut written, &mut written_buf, &header, columns, sink);
    push_separator_line(
        &mut written,
        &mut written_buf,
        columns,
        header.end_meta,
        sink,
    );
    if sink.is_tracked()
        && let Some(h_idx) = header_head_idx
    {
        let end_without_nl = written.len().saturating_sub(1);
        head_row_ranges.push((h_idx, table_rows_start, end_without_nl));
    }
    for (head_idx, row) in &rows {
        let row_start = written.len();
        push_row_line(&mut written, &mut written_buf, row, columns, sink);
        if sink.is_tracked()
            && let Some(h_idx) = *head_idx
        {
            let end_without_nl = written.len().saturating_sub(1);
            head_row_ranges.push((h_idx, row_start, end_without_nl));
        }
    }
    if sink.is_tracked() {
        pin_hoisted_thead_groups(
            &head_groups,
            &head_row_ranges,
            table_rows_start,
            &mut written_buf,
            sink,
        );
    }
    written.push('\n');
    Some((written, written_buf))
}

struct TableSections<'a, B> {
    caption: Option<(String, B, NodeRef<'a>, bool)>,
    head: Vec<TableRow<B>>,
    head_groups: Vec<(NodeRef<'a>, bool, usize, usize)>,
    body: Vec<TableRow<B>>,
}

fn collect_table_sections<'a, S: TrackSink>(
    node: NodeRef<'a>,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
    sink: &S,
) -> TableSections<'a, S::Buf> {
    let mut caption: Option<(String, S::Buf, NodeRef<'a>, bool)> = None;
    let mut head: Vec<TableRow<S::Buf>> = Vec::new();
    let mut head_groups: Vec<(NodeRef<'a>, bool, usize, usize)> = Vec::new();
    let mut body: Vec<TableRow<S::Buf>> = Vec::new();
    let mut saw_body = false;

    for child in node.children_it(false) {
        match tag_of(child) {
            Some(TagKind::Caption) => {
                let (cap_text, cap_buf) = table_cell_text(child, TagKind::Caption, child_ctx, sink);
                let hoisted = saw_body || !head.is_empty();
                caption = Some((cap_text, cap_buf, child, hoisted));
            }
            Some(TagKind::Thead) => {
                let start_idx = head.len();
                collect_table_rows(child, TagKind::Thead, child_ctx, deferred, &mut head, sink);
                let end_idx = head.len();
                if sink.is_tracked() && saw_body {
                    head_groups.push((child, true, start_idx, end_idx));
                }
            }
            Some(TagKind::Tbody) => {
                saw_body = true;
                collect_table_rows(child, TagKind::Tbody, child_ctx, deferred, &mut body, sink);
            }
            Some(TagKind::Tfoot) => {
                saw_body = true;
                collect_table_rows(child, TagKind::Tfoot, child_ctx, deferred, &mut body, sink);
            }
            Some(TagKind::Tr) => {
                saw_body = true;
                let row = collect_table_cells(child, child_ctx, deferred, sink);
                body.push(row);
            }
            _ => {}
        }
    }

    TableSections {
        caption,
        head,
        head_groups,
        body,
    }
}

fn write_table_caption<S: TrackSink>(
    written: &mut String,
    written_buf: &mut S::Buf,
    cap_text: &str,
    cap_buf: &S::Buf,
    cap_node: NodeRef<'_>,
    cap_hoisted: bool,
    sink: &S,
) {
    if !cap_text.is_empty() {
        let base = written.len();
        written.push_str(cap_text);
        sink.append_shifted(written_buf, cap_buf, 0, cap_text.len(), base);
        let cap_end = written.len();
        if cap_hoisted {
            sink.pin_subtree_unavailable(cap_node, written_buf, base, cap_end);
        }
        written.push_str("\n\n");
    } else if cap_hoisted {
        let base = written.len();
        sink.pin_subtree_unavailable(cap_node, written_buf, base, base);
    }
}

fn pin_hoisted_thead_groups<S: TrackSink>(
    head_groups: &[(NodeRef<'_>, bool, usize, usize)],
    head_row_ranges: &[(usize, usize, usize)],
    table_rows_start: usize,
    written_buf: &mut S::Buf,
    sink: &S,
) {
    for &(thead_node, hoisted, g_start, g_end) in head_groups {
        if !hoisted {
            continue;
        }
        let mut range: Option<(usize, usize)> = None;
        for &(h_idx, r_start, r_end) in head_row_ranges {
            if h_idx >= g_start && h_idx < g_end {
                range = Some(match range {
                    Some((s, e)) => (s.min(r_start), e.max(r_end)),
                    None => (r_start, r_end),
                });
            }
        }
        let (range_start, range_end) = range.unwrap_or((table_rows_start, table_rows_start));
        sink.pin_subtree_unavailable(thead_node, written_buf, range_start, range_end);
    }
}

fn collect_table_rows<'a, S: TrackSink>(
    group: NodeRef<'a>,
    group_kind: TagKind,
    table_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
    rows: &mut Vec<TableRow<S::Buf>>,
    sink: &S,
) {
    let group_depth = table_ctx.depth + 1;
    if group_depth >= MAX_DEPTH {
        deferred.extend(group.children_it(false));
        return;
    }
    let group_meta = sink.resolve_meta(group, table_ctx.inherited_meta);
    let group_ctx = WalkContext {
        parent_tag: Some(group_kind),
        depth: group_depth,
        is_pre: table_ctx.is_pre,
        in_cell: table_ctx.in_cell,
        inherited_meta: group_meta,
    };
    for child in group.children_it(false) {
        if tag_of(child) == Some(TagKind::Tr) {
            rows.push(collect_table_cells(child, group_ctx, deferred, sink));
        }
    }
}

fn collect_table_cells<'a, S: TrackSink>(
    row: NodeRef<'a>,
    parent_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
    sink: &S,
) -> TableRow<S::Buf> {
    let row_depth = parent_ctx.depth + 1;
    let row_meta = sink.resolve_meta(row, parent_ctx.inherited_meta);
    if row_depth >= MAX_DEPTH {
        deferred.extend(row.children_it(false));
        return TableRow {
            cells: Vec::new(),
            meta: row_meta,
            end_meta: row_meta,
        };
    }
    let row_ctx = WalkContext {
        parent_tag: Some(TagKind::Tr),
        depth: row_depth,
        is_pre: parent_ctx.is_pre,
        in_cell: parent_ctx.in_cell,
        inherited_meta: row_meta,
    };
    let mut cells = Vec::new();
    let mut end_meta = row_meta;
    for cell in row.children_it(false) {
        if let Some(kind @ (TagKind::Th | TagKind::Td)) = tag_of(cell) {
            let (cell_text, cell_buf) = table_cell_text(cell, kind, row_ctx, sink);
            if sink.is_tracked() {
                let cell_meta = sink.resolve_meta(cell, row_meta);
                let cell_max = sink.max_ord(&cell_buf, cell_meta);
                if let Some(cm) = cell_max {
                    end_meta = Some(match end_meta {
                        Some(em) => NodeMeta {
                            ord: em.ord.max(cm.ord),
                            page: em.page,
                        },
                        None => cm,
                    });
                }
            }
            cells.push((cell_text, cell_buf));
        }
    }
    let (meta, end_meta) = sink.inherit_table_row_page(row_meta, end_meta, &cells);
    TableRow {
        cells,
        meta,
        end_meta,
    }
}

fn table_cell_text<S: TrackSink>(
    cell: NodeRef<'_>,
    kind: TagKind,
    parent_ctx: WalkContext,
    sink: &S,
) -> (String, S::Buf) {
    let cell_meta = sink.resolve_meta(cell, parent_ctx.inherited_meta);
    let cell_ctx = WalkContext {
        parent_tag: Some(kind),
        depth: parent_ctx.depth + 1,
        is_pre: parent_ctx.is_pre,
        in_cell: matches!(kind, TagKind::Th | TagKind::Td) || parent_ctx.in_cell,
        inherited_meta: cell_meta,
    };
    let mut local_deferred = Vec::new();
    let mut content = String::new();
    let mut content_buf = sink.new_buf();
    walk_element_children(
        cell,
        &mut content,
        &mut content_buf,
        &mut local_deferred,
        cell_ctx,
        true,
        sink,
    );
    if !local_deferred.is_empty() {
        walk_flattened(
            &local_deferred,
            &mut content,
            &mut content_buf,
            cell_ctx,
            false,
            sink,
        );
    }
    sink.remap_table_cell(&content_buf, &content)
}

fn push_row_line<S: TrackSink>(
    out: &mut String,
    out_buf: &mut S::Buf,
    row: &TableRow<S::Buf>,
    columns: usize,
    sink: &S,
) {
    let open_start = out.len();
    out.push('|');
    if sink.is_tracked() {
        sink.push_span(out_buf, open_start, open_start + 1, row.meta);
    }
    for column in 0..columns {
        out.push(' ');
        if let Some((cell, cell_buf)) = row.cells.get(column) {
            let cell_start = out.len();
            out.push_str(cell);
            sink.append_shifted(out_buf, cell_buf, 0, cell.len(), cell_start);
        }
        let close_start = out.len();
        out.push_str(" |");
        if sink.is_tracked() && column + 1 == columns {
            sink.push_span(out_buf, close_start + 1, close_start + 2, row.end_meta);
        }
    }
    out.push('\n');
}

fn push_separator_line<S: TrackSink>(
    out: &mut String,
    out_buf: &mut S::Buf,
    columns: usize,
    header_end_meta: Option<NodeMeta>,
    sink: &S,
) {
    let start = out.len();
    out.push('|');
    for _ in 0..columns {
        out.push_str(" --- |");
    }
    let end = out.len();
    sink.push_span(out_buf, start, end, header_end_meta);
    out.push('\n');
}

/// Whether `table` has a `<th>` or `<thead>` of its own within the depth
/// budget, outside any nested `<table>`.
fn has_header_cell(table: NodeRef<'_>, remaining_depth: usize) -> bool {
    if remaining_depth == 0 {
        return false;
    }
    let mut stack: Vec<(NodeRef<'_>, usize)> = table
        .children_it(true)
        .map(|child| (child, remaining_depth - 1))
        .collect();
    while let Some((node, rem)) = stack.pop() {
        match tag_of(node) {
            Some(TagKind::Thead | TagKind::Th) => return true,
            Some(TagKind::Table) => {}
            Some(_) if rem > 0 => {
                stack.extend(node.children_it(true).map(|child| (child, rem - 1)));
            }
            _ => {}
        }
    }
    false
}
