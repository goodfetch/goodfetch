//! Protocol projection helpers bridging `goodfetch_extractor::tables` domain
//! types and `goodfetch_protocol::page::tables` wire contracts (Spec #4756,
//! ticket #4861).

use goodfetch_protocol::page::Table;
use goodfetch_protocol::page::tables as proto;

use super::{
    CellKind, CellScope, GridOverflowPolicy, GridPosition, GridSlot, HeaderRef, ResolvedTable,
    SourceCell, SpanAttribute, TableAnomaly, TableGrid, TableGridBounds, TableGridOptions,
    TableGridOutcome, TableGridRefusal, TableSection, TableSectionKind, TableTruncation,
    TableTruncationReason,
};

/// Converts a protocol [`proto::TablesFormat`] into [`TableGridOptions`].
#[must_use]
pub fn table_grid_options(format: proto::TablesFormat) -> TableGridOptions {
    let opts = format.options();
    let defaults = TableGridBounds::default();
    let to_usize = |opt: Option<u32>, default: usize| {
        opt.map_or(default, |v| usize::try_from(v).unwrap_or(usize::MAX))
    };
    let overflow_policy = match opts.overflow_policy {
        Some(proto::GridOverflowPolicy::Refuse) => GridOverflowPolicy::Refuse,
        Some(proto::GridOverflowPolicy::Truncate) => GridOverflowPolicy::Truncate,
        None => defaults.overflow_policy,
    };
    TableGridOptions {
        expand_grid: opts.expand_grid,
        bounds: TableGridBounds {
            max_rows: to_usize(opts.max_rows, defaults.max_rows),
            max_cols: to_usize(opts.max_cols, defaults.max_cols),
            max_area: to_usize(opts.max_area, defaults.max_area),
            max_header_refs: to_usize(opts.max_header_refs, defaults.max_header_refs),
            max_overlaps: to_usize(opts.max_overlaps, defaults.max_overlaps),
            overflow_policy,
        }
        .clamp_to_hard_limits(),
    }
}

impl ResolvedTable {
    /// Projects this resolved table onto the protocol [`Table`] contract,
    /// populating `table_index`, `parent_table_index`, and `grid` when grid
    /// expansion was enabled, and keeping ordinary fields unchanged.
    #[must_use]
    pub fn into_protocol(self) -> Table {
        let mut table = self.table;
        if let Some(outcome) = self.grid {
            table.table_index = Some(sat_u32(self.table_index));
            table.parent_table_index = self.parent_table_index.map(sat_u32);
            table.grid = Some(project_outcome(outcome));
        }
        table
    }
}

fn sat_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn sat_u64(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

fn project_section_kind(kind: TableSectionKind) -> proto::TableSectionKind {
    match kind {
        TableSectionKind::Head => proto::TableSectionKind::Head,
        TableSectionKind::Body => proto::TableSectionKind::Body,
        TableSectionKind::Foot => proto::TableSectionKind::Foot,
    }
}

fn project_cell_kind(kind: CellKind) -> proto::TableCellKind {
    match kind {
        CellKind::Header => proto::TableCellKind::Header,
        CellKind::Data => proto::TableCellKind::Data,
    }
}

fn project_cell_scope(scope: CellScope) -> proto::TableCellScope {
    match scope {
        CellScope::Row => proto::TableCellScope::Row,
        CellScope::Col => proto::TableCellScope::Col,
        CellScope::RowGroup => proto::TableCellScope::RowGroup,
        CellScope::ColGroup => proto::TableCellScope::ColGroup,
    }
}

fn project_span_attr(attr: SpanAttribute) -> proto::TableSpanAttribute {
    match attr {
        SpanAttribute::Colspan => proto::TableSpanAttribute::Colspan,
        SpanAttribute::Rowspan => proto::TableSpanAttribute::Rowspan,
    }
}

fn project_pos(pos: GridPosition) -> proto::GridPosition {
    proto::GridPosition {
        row: sat_u32(pos.row),
        col: sat_u32(pos.col),
    }
}

fn project_section(section: TableSection) -> proto::TableSection {
    proto::TableSection {
        kind: project_section_kind(section.kind),
        start_row: sat_u32(section.start_row),
        row_count: sat_u32(section.row_count),
    }
}

fn project_source_cell(cell: SourceCell) -> proto::TableSourceCell {
    proto::TableSourceCell {
        id: sat_u32(cell.id.0),
        section: project_section_kind(cell.section),
        section_row_index: sat_u32(cell.section_row_index),
        source_row_index: sat_u32(cell.source_row_index),
        source_cell_index: sat_u32(cell.source_cell_index),
        kind: project_cell_kind(cell.kind),
        text: cell.text,
        colspan: sat_u32(cell.colspan),
        rowspan: sat_u32(cell.rowspan),
        scope: cell.scope.map(project_cell_scope),
        html_id: cell.html_id,
        headers_attr: cell.headers_attr,
        origin: cell.origin.map(project_pos),
        nested_table_indices: cell.nested_table_indices.into_iter().map(sat_u32).collect(),
    }
}

fn project_header_ref(header: &HeaderRef) -> proto::TableHeaderRef {
    proto::TableHeaderRef {
        cell_id: sat_u32(header.cell_id.0),
        text: header.text.as_ref().to_owned(),
    }
}

fn project_slot(slot: GridSlot) -> proto::TableGridSlot {
    match slot {
        GridSlot::Occupied(cell) => {
            let headers = cell.headers().into_iter().map(project_header_ref).collect();
            let column_headers = cell.column_headers.iter().map(project_header_ref).collect();
            let row_headers = cell.row_headers.iter().map(project_header_ref).collect();
            let explicit_headers = cell
                .explicit_headers
                .iter()
                .map(project_header_ref)
                .collect();
            proto::TableGridSlot::Occupied {
                cell_id: sat_u32(cell.cell_id.0),
                is_origin: cell.is_origin,
                row_offset: sat_u32(cell.row_offset),
                col_offset: sat_u32(cell.col_offset),
                overlapping_cells: cell
                    .overlapping_cells
                    .into_iter()
                    .map(|id| sat_u32(id.0))
                    .collect(),
                headers,
                column_headers,
                row_headers,
                explicit_headers,
            }
        }
        GridSlot::Hole => proto::TableGridSlot::Hole,
    }
}

fn project_truncation_reason(reason: TableTruncationReason) -> proto::TableTruncationReason {
    match reason {
        TableTruncationReason::MaxRows => proto::TableTruncationReason::MaxRows,
        TableTruncationReason::MaxCols => proto::TableTruncationReason::MaxCols,
        TableTruncationReason::MaxArea => proto::TableTruncationReason::MaxArea,
    }
}

fn project_truncation(t: TableTruncation) -> proto::TableTruncation {
    proto::TableTruncation {
        reason: project_truncation_reason(t.reason),
        max_rows: sat_u32(t.max_rows),
        max_cols: sat_u32(t.max_cols),
        max_area: sat_u32(t.max_area),
        observed_rows: sat_u32(t.observed_rows),
        observed_cols: sat_u32(t.observed_cols),
        kept_rows: sat_u32(t.kept_rows),
        kept_cols: sat_u32(t.kept_cols),
    }
}

fn project_anomaly(anomaly: TableAnomaly) -> proto::TableAnomaly {
    match anomaly {
        TableAnomaly::Overlap {
            row,
            col,
            existing_cell,
            overlapping_cell,
        } => proto::TableAnomaly::Overlap {
            row: sat_u32(row),
            col: sat_u32(col),
            existing_cell: sat_u32(existing_cell.0),
            overlapping_cell: sat_u32(overlapping_cell.0),
        },
        TableAnomaly::Hole { row, col } => proto::TableAnomaly::Hole {
            row: sat_u32(row),
            col: sat_u32(col),
        },
        TableAnomaly::MalformedSpan {
            cell_id,
            attribute,
            raw_value,
            fallback,
        } => proto::TableAnomaly::MalformedSpan {
            cell_id: sat_u32(cell_id.0),
            attribute: project_span_attr(attribute),
            raw_value,
            fallback: sat_u32(fallback),
        },
        TableAnomaly::SpanOverflow {
            cell_id,
            attribute,
            raw_value,
        } => proto::TableAnomaly::SpanOverflow {
            cell_id: sat_u32(cell_id.0),
            attribute: project_span_attr(attribute),
            raw_value,
        },
        TableAnomaly::Truncated(truncation) => proto::TableAnomaly::Truncated {
            truncation: project_truncation(truncation),
        },
        TableAnomaly::HeaderRefsTruncated { limit, observed } => {
            proto::TableAnomaly::HeaderRefsTruncated {
                limit: sat_u32(limit),
                observed: observed.map(sat_u64),
            }
        }
        TableAnomaly::OverlapsTruncated { limit } => proto::TableAnomaly::OverlapsTruncated {
            limit: sat_u32(limit),
        },
    }
}

fn project_refusal(refusal: TableGridRefusal) -> proto::TableGridRefusal {
    match refusal {
        TableGridRefusal::ExcessiveArea {
            required_rows,
            required_cols,
            required_area,
            max_rows,
            max_cols,
            max_area,
        } => proto::TableGridRefusal::ExcessiveArea {
            required_rows: sat_u32(required_rows),
            required_cols: sat_u32(required_cols),
            required_area: required_area.map(sat_u64),
            max_rows: sat_u32(max_rows),
            max_cols: sat_u32(max_cols),
            max_area: sat_u32(max_area),
        },
        TableGridRefusal::SpanArithmeticOverflow {
            cell_id,
            attribute,
            raw_value,
        } => proto::TableGridRefusal::SpanArithmeticOverflow {
            cell_id: sat_u32(cell_id.0),
            attribute: project_span_attr(attribute),
            raw_value,
        },
        TableGridRefusal::ExcessiveHeaderRefs {
            required_header_refs,
            max_header_refs,
        } => proto::TableGridRefusal::ExcessiveHeaderRefs {
            required_header_refs: required_header_refs.map(sat_u64),
            max_header_refs: sat_u32(max_header_refs),
        },
        TableGridRefusal::ExcessiveOverlaps { max_overlaps } => {
            proto::TableGridRefusal::ExcessiveOverlaps {
                max_overlaps: sat_u32(max_overlaps),
            }
        }
    }
}

fn project_grid(grid: TableGrid) -> proto::TableGrid {
    proto::TableGrid {
        row_count: sat_u32(grid.row_count),
        col_count: sat_u32(grid.col_count),
        sections: grid.sections.into_iter().map(project_section).collect(),
        cells: grid.cells.into_iter().map(project_source_cell).collect(),
        rows: grid
            .rows
            .into_iter()
            .map(|row| row.into_iter().map(project_slot).collect())
            .collect(),
        anomalies: grid.anomalies.into_iter().map(project_anomaly).collect(),
        truncated: grid.truncated.map(project_truncation),
    }
}

fn project_outcome(outcome: TableGridOutcome) -> proto::TableGridOutcome {
    match outcome {
        TableGridOutcome::Expanded(grid) => proto::TableGridOutcome::Expanded {
            grid: project_grid(grid),
        },
        TableGridOutcome::Refused(refusal) => proto::TableGridOutcome::Refused {
            refusal: project_refusal(refusal),
        },
    }
}
