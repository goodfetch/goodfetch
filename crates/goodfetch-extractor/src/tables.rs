//! A document's tables, read from the page's tree (ADRs 0007 and 0138; Spec #4756):
//! each table's caption, header rows and body rows, every cell its text
//! with white space collapsed, a row's header kept as its first cell, a
//! table inside another listed on its own, and an optional expanded grid
//! linking every covered position to its original cell identity and ordered
//! headers.

mod grid;
mod protocol;
#[cfg(test)]
mod tests;
mod types;

use std::collections::HashMap;

use dom_query::{NodeId, NodeRef};
use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};
use goodfetch_protocol::page::Table;

use grid::{CollectedSection, ParsedSpan, build_grid, parse_span};
pub use protocol::table_grid_options;
pub use types::{
    CellId, CellKind, CellScope, GridCell, GridOverflowPolicy, GridPosition, GridSlot, HeaderRef,
    SourceCell, SpanAttribute, TableAnomaly, TableGrid, TableGridBounds, TableGridOptions,
    TableGridOutcome, TableGridRefusal, TableSection, TableSectionKind, TableTruncation,
    TableTruncationReason,
};

use crate::whitespace::collapsed;

/// One table read from a cleaned, composed document, preserving its ordinary
/// [`Table`] rows and carrying an optional expanded [`TableGridOutcome`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedTable {
    /// 0-based document-order index of this `<table>`.
    pub table_index: usize,
    /// Document-order index of the enclosing `<table>` when nested.
    pub parent_table_index: Option<usize>,
    /// The ordinary table representation (always preserved unchanged).
    pub table: Table,
    /// Expanded grid when [`TableGridOptions::expand_grid`] is `true`; `None` when off.
    pub grid: Option<TableGridOutcome>,
}

/// The tables of `tree`, in document order.
pub(crate) fn tables(tree: &ParsedHtml, work: &CountedWork) -> Vec<Table> {
    tree.select_matcher(&work.literal_selector(Row::PageSelectorCompilations, "table"))
        .nodes()
        .iter()
        .map(table)
        .collect()
}

/// Reads all tables of a cleaned, composed `tree` in document order,
/// preserving ordinary [`Table`] rows and computing an expanded grid only
/// when `options.expand_grid` is `true`.
#[must_use]
pub fn read_tables(
    tree: &ParsedHtml,
    options: &TableGridOptions,
    work: &CountedWork,
) -> Vec<ResolvedTable> {
    let nodes = tree
        .select_matcher(&work.literal_selector(Row::PageSelectorCompilations, "table"))
        .nodes()
        .to_vec();
    let table_indices: HashMap<NodeId, usize> = nodes
        .iter()
        .enumerate()
        .map(|(index, node)| (node.id, index))
        .collect();

    let mut parent_indices = vec![None; nodes.len()];
    let mut nested_by_cell: HashMap<NodeId, Vec<usize>> = HashMap::new();
    for (index, node) in nodes.iter().enumerate() {
        let mut enclosing_cell = None;
        let mut cursor = node.parent();
        while let Some(ancestor) = cursor {
            if let Some(&parent_idx) = table_indices.get(&ancestor.id) {
                parent_indices[index] = Some(parent_idx);
                if let Some(cell_id) = enclosing_cell {
                    nested_by_cell.entry(cell_id).or_default().push(index);
                }
                break;
            }
            if enclosing_cell.is_none()
                && ancestor.is_element()
                && matches!(name(&ancestor).as_str(), "td" | "th")
            {
                enclosing_cell = Some(ancestor.id);
            }
            cursor = ancestor.parent();
        }
    }

    nodes
        .iter()
        .enumerate()
        .map(|(table_index, node)| {
            let collected = collect_sections(node);
            let ordinary = ordinary_table(collected.caption, &collected.ordinary_sections);
            let grid = options
                .expand_grid
                .then(|| build_grid(&collected.grid_sections, &nested_by_cell, options.bounds));
            ResolvedTable {
                table_index,
                parent_table_index: parent_indices[table_index],
                table: ordinary,
                grid,
            }
        })
        .collect()
}

fn table(table: &NodeRef<'_>) -> Table {
    let collected = collect_sections(table);
    ordinary_table(collected.caption, &collected.ordinary_sections)
}

struct CollectedTable<'a> {
    caption: Option<String>,
    ordinary_sections: Vec<CollectedSection<'a>>,
    grid_sections: Vec<CollectedSection<'a>>,
}

fn collect_sections<'a>(table: &NodeRef<'a>) -> CollectedTable<'a> {
    let mut caption = None;
    let mut heads: Vec<CollectedSection<'a>> = Vec::new();
    let mut bodies: Vec<CollectedSection<'a>> = Vec::new();
    let mut foots: Vec<CollectedSection<'a>> = Vec::new();
    let mut loose_rows: Vec<NodeRef<'a>> = Vec::new();

    let flush_loose = |loose: &mut Vec<NodeRef<'a>>, bodies: &mut Vec<CollectedSection<'a>>| {
        if !loose.is_empty() {
            bodies.push(CollectedSection {
                kind: TableSectionKind::Body,
                rows: std::mem::take(loose),
                promoted_header_rows: 0,
            });
        }
    };

    for child in table.element_children() {
        match name(&child).as_str() {
            "caption" if caption.is_none() => caption = Some(text(&child)),
            "thead" => {
                flush_loose(&mut loose_rows, &mut bodies);
                let section_rows = rows(&child);
                if !section_rows.is_empty() {
                    heads.push(CollectedSection {
                        kind: TableSectionKind::Head,
                        rows: section_rows,
                        promoted_header_rows: 0,
                    });
                }
            }
            "tbody" => {
                flush_loose(&mut loose_rows, &mut bodies);
                let section_rows = rows(&child);
                if !section_rows.is_empty() {
                    bodies.push(CollectedSection {
                        kind: TableSectionKind::Body,
                        rows: section_rows,
                        promoted_header_rows: 0,
                    });
                }
            }
            "tfoot" => {
                flush_loose(&mut loose_rows, &mut bodies);
                let section_rows = rows(&child);
                if !section_rows.is_empty() {
                    foots.push(CollectedSection {
                        kind: TableSectionKind::Foot,
                        rows: section_rows,
                        promoted_header_rows: 0,
                    });
                }
            }
            "tr" => loose_rows.push(child),
            _ => {}
        }
    }
    flush_loose(&mut loose_rows, &mut bodies);

    // Without a `<thead>`, the rows of `<th>` the table begins with head it.
    // For the expanded grid, avoid splitting a single `<tbody>` in the middle
    // when a promoted leading `<th>` has a `rowspan` crossing into remaining
    // body rows of that same `<tbody>`, while keeping `ordinary_table`
    // identical to ADR 0007 (#786).
    let (grid_heads, grid_bodies) = if heads.is_empty() {
        promote_leading_header_rows(&mut heads, &mut bodies)
    } else {
        (heads.clone(), bodies.clone())
    };

    let mut ordinary_sections = Vec::with_capacity(heads.len() + bodies.len() + foots.len());
    ordinary_sections.extend(heads);
    ordinary_sections.extend(bodies);
    ordinary_sections.extend(foots.iter().cloned());

    let mut grid_sections = Vec::with_capacity(grid_heads.len() + grid_bodies.len() + foots.len());
    grid_sections.extend(grid_heads);
    grid_sections.extend(grid_bodies);
    grid_sections.extend(foots);

    CollectedTable {
        caption,
        ordinary_sections,
        grid_sections,
    }
}

fn promote_leading_header_rows<'a>(
    heads: &mut Vec<CollectedSection<'a>>,
    bodies: &mut Vec<CollectedSection<'a>>,
) -> (Vec<CollectedSection<'a>>, Vec<CollectedSection<'a>>) {
    let mut ordinary_promoted = Vec::new();
    let mut grid_heads = Vec::new();
    let mut grid_bodies = Vec::new();

    let mut idx = 0;
    while idx < bodies.len() {
        let leading = bodies[idx]
            .rows
            .iter()
            .take_while(|row| {
                let row_cells = cells(row);
                !row_cells.is_empty() && row_cells.iter().all(|cell| name(cell) == "th")
            })
            .count();
        if leading == 0 {
            break;
        }
        let section_len = bodies[idx].rows.len();
        if leading == section_len {
            // Whole all-`<th>` `<tbody>` promotes cleanly to `Head`; never
            // demote it even if a later `<tbody>` has a crossing `rowspan`.
            grid_heads.push(CollectedSection {
                kind: TableSectionKind::Head,
                rows: bodies[idx].rows.clone(),
                promoted_header_rows: section_len,
            });
            ordinary_promoted.extend(bodies[idx].rows.drain(..leading));
            bodies.remove(idx);
        } else {
            if rows_span_past_prefix(&bodies[idx].rows[..leading]) {
                // Keep this `<tbody>` intact so the crossing `rowspan` stays in
                // one section, while marking its leading `<th>` prefix rows as
                // table-wide column headers.
                grid_bodies.push(CollectedSection {
                    kind: TableSectionKind::Body,
                    rows: bodies[idx].rows.clone(),
                    promoted_header_rows: leading,
                });
            } else {
                grid_heads.push(CollectedSection {
                    kind: TableSectionKind::Head,
                    rows: bodies[idx].rows[..leading].to_vec(),
                    promoted_header_rows: leading,
                });
                grid_bodies.push(CollectedSection {
                    kind: TableSectionKind::Body,
                    rows: bodies[idx].rows[leading..].to_vec(),
                    promoted_header_rows: 0,
                });
            }
            ordinary_promoted.extend(bodies[idx].rows.drain(..leading));
            idx += 1;
            break;
        }
    }

    if !ordinary_promoted.is_empty() {
        heads.push(CollectedSection {
            kind: TableSectionKind::Head,
            rows: ordinary_promoted,
            promoted_header_rows: 0,
        });
    }
    grid_bodies.extend(bodies[idx..].iter().cloned());
    (grid_heads, grid_bodies)
}

/// Returns `true` when any cell in `prefix_rows` carries a `rowspan` that
/// extends past `prefix_rows.len()` (including HTML `rowspan="0"`).
fn rows_span_past_prefix(prefix_rows: &[NodeRef<'_>]) -> bool {
    let prefix_len = prefix_rows.len();
    for (row_idx, row) in prefix_rows.iter().enumerate() {
        for cell in cells(row) {
            let raw = cell.attr("rowspan");
            match parse_span(raw.as_deref(), SpanAttribute::Rowspan) {
                ParsedSpan::RowspanZero | ParsedSpan::Overflow => return true,
                ParsedSpan::Fixed(span) if row_idx.saturating_add(span) > prefix_len => {
                    return true;
                }
                ParsedSpan::Fixed(_) | ParsedSpan::Malformed => {}
            }
        }
    }
    false
}

fn ordinary_table(caption: Option<String>, sections: &[CollectedSection<'_>]) -> Table {
    let mut header_rows = Vec::new();
    let mut body_rows = Vec::new();
    for section in sections {
        let target = match section.kind {
            TableSectionKind::Head => &mut header_rows,
            TableSectionKind::Body | TableSectionKind::Foot => &mut body_rows,
        };
        for row in &section.rows {
            target.push(cells(row).iter().map(text).collect());
        }
    }
    Table::ordinary(caption, header_rows, body_rows)
}

/// The element's local name.
pub(super) fn name(element: &NodeRef<'_>) -> String {
    element
        .node_name()
        .map(|name| name.to_string())
        .unwrap_or_default()
}

/// The rows of a table section.
fn rows<'a>(section: &NodeRef<'a>) -> Vec<NodeRef<'a>> {
    section
        .element_children()
        .into_iter()
        .filter(|child| name(child) == "tr")
        .collect()
}

/// The cells of a row.
pub(super) fn cells<'a>(row: &NodeRef<'a>) -> Vec<NodeRef<'a>> {
    row.element_children()
        .into_iter()
        .filter(|child| matches!(name(child).as_str(), "td" | "th"))
        .collect()
}

/// The text of `element`, a table inside it left out and a `<br>` read as
/// a space, white space collapsed. Its descendants are walked by hand: a
/// page's tree can be deeper than a thread's stack allows a recursion.
pub(super) fn text(element: &NodeRef<'_>) -> String {
    let mut text = String::new();
    let mut next: Vec<NodeRef<'_>> = element.children_it(true).collect();
    while let Some(node) = next.pop() {
        if node.is_text() {
            text.push_str(&node.text());
        } else if node.is_element() {
            match name(&node).as_str() {
                "table" => {}
                "br" => text.push(' '),
                _ => next.extend(node.children_it(true)),
            }
        }
    }
    collapsed(&text)
}
