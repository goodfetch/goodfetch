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

    let mut caption: Option<(String, S::Buf)> = None;
    let mut head: Vec<TableRow<S::Buf>> = Vec::new();
    let mut body: Vec<TableRow<S::Buf>> = Vec::new();

    for child in node.children_it(false) {
        match tag_of(child) {
            Some(TagKind::Caption) => {
                caption = Some(table_cell_text(child, TagKind::Caption, child_ctx, sink));
            }
            Some(TagKind::Thead) => {
                collect_table_rows(child, TagKind::Thead, child_ctx, deferred, &mut head, sink);
            }
            Some(TagKind::Tbody) => {
                collect_table_rows(child, TagKind::Tbody, child_ctx, deferred, &mut body, sink);
            }
            Some(TagKind::Tfoot) => {
                collect_table_rows(child, TagKind::Tfoot, child_ctx, deferred, &mut body, sink);
            }
            Some(TagKind::Tr) => {
                let row = collect_table_cells(child, child_ctx, deferred, sink);
                body.push(row);
            }
            _ => {}
        }
    }

    let mut rows = head
        .into_iter()
        .chain(body)
        .filter(|row| !row.cells.is_empty());
    let header = rows.next()?;
    let rows: Vec<TableRow<S::Buf>> = rows.collect();
    let columns = rows
        .iter()
        .map(|row| row.cells.len())
        .fold(header.cells.len(), usize::max);

    let mut written = String::from("\n\n");
    let mut written_buf = sink.new_buf();
    if let Some((cap_text, cap_buf)) = caption.filter(|(c, _)| !c.is_empty()) {
        let base = written.len();
        written.push_str(&cap_text);
        sink.append_shifted(&mut written_buf, &cap_buf, 0, cap_text.len(), base);
        written.push_str("\n\n");
    }
    push_row_line(&mut written, &mut written_buf, &header, columns, sink);
    push_separator_line(
        &mut written,
        &mut written_buf,
        columns,
        header.end_meta,
        sink,
    );
    for row in &rows {
        push_row_line(&mut written, &mut written_buf, row, columns, sink);
    }
    written.push('\n');
    Some((written, written_buf))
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
    TableRow {
        cells,
        meta: row_meta,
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
