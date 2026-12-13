//! A document's tables, read from the page's tree (ADRs 0007 and 0138; Spec #4756):
//! each table's caption, header rows and body rows, every cell its text
//! with white space collapsed, a row's header kept as its first cell, a
//! table inside another listed on its own, and an optional expanded grid
//! linking every covered position to its original cell identity and ordered
//! headers.

mod grid;
#[cfg(test)]
mod tests;
mod types;

use std::collections::HashMap;

use dom_query::{NodeId, NodeRef};
use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};
use goodfetch_protocol::page::Table;

use grid::{CollectedSection, build_grid};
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
            let (caption, sections) = collect_sections(node);
            let ordinary = ordinary_table(caption, &sections);
            let grid = options
                .expand_grid
                .then(|| build_grid(&sections, &nested_by_cell, options.bounds));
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
    let (caption, sections) = collect_sections(table);
    ordinary_table(caption, &sections)
}

fn collect_sections<'a>(table: &NodeRef<'a>) -> (Option<String>, Vec<CollectedSection<'a>>) {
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
                    });
                }
            }
            "tr" => loose_rows.push(child),
            _ => {}
        }
    }
    flush_loose(&mut loose_rows, &mut bodies);

    // Without a `<thead>`, the rows of `<th>` the table begins with head it.
    if heads.is_empty() {
        let mut promoted = Vec::new();
        while let Some(first_body) = bodies.first_mut() {
            let leading = first_body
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
            promoted.extend(first_body.rows.drain(..leading));
            if first_body.rows.is_empty() {
                bodies.remove(0);
            } else {
                break;
            }
        }
        if !promoted.is_empty() {
            heads.push(CollectedSection {
                kind: TableSectionKind::Head,
                rows: promoted,
            });
        }
    }

    let mut sections = Vec::with_capacity(heads.len() + bodies.len() + foots.len());
    sections.extend(heads);
    sections.extend(bodies);
    sections.extend(foots);
    (caption, sections)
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
    Table {
        caption,
        header_rows,
        body_rows,
    }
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
