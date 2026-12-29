//! Expanded table grid builder (Spec #4756, ticket #4861): computes
//! bounded expanded grids from collected table sections, detects overlaps
//! and holes, enforces pre-allocation dimension/area/header/overlap bounds,
//! and resolves ordered column, row, and explicit `headers="..."` associations.

mod headers;

use std::collections::HashMap;

use dom_query::{NodeId, NodeRef};

use super::types::{
    CellId, CellKind, CellScope, GridOverflowPolicy, GridPosition, SourceCell, SpanAttribute,
    TableAnomaly, TableGrid, TableGridBounds, TableGridOutcome, TableGridRefusal, TableSection,
    TableSectionKind, TableTruncation, TableTruncationReason,
};
use super::{cells as row_cells, name, text};
use headers::resolve_headers;

/// One source section collected from a `<table>` before grid expansion.
#[derive(Clone)]
pub(super) struct CollectedSection<'a> {
    pub kind: TableSectionKind,
    pub rows: Vec<NodeRef<'a>>,
    /// Number of leading rows in this section whose `<th>` cells carry
    /// table-wide column-header scope even when a crossing `rowspan` kept
    /// the section as `Body`.
    pub promoted_header_rows: usize,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum ParsedSpan {
    Fixed(usize),
    RowspanZero,
    Malformed,
    Overflow,
}

struct PreparedCell {
    cell_id: CellId,
    colspan: usize,
    rowspan: RowSpanSpec,
}

#[derive(Clone, Copy, Debug)]
enum RowSpanSpec {
    Fixed(usize),
    ToSectionEnd,
}

struct PreparedSection {
    kind: TableSectionKind,
    rows: Vec<Vec<PreparedCell>>,
    height: usize,
    promoted_header_rows: usize,
}

#[derive(Clone, Copy)]
struct CellSourceCoords {
    section: TableSectionKind,
    section_row_index: usize,
    source_row_index: usize,
    source_cell_index: usize,
}

#[derive(Clone, Copy)]
struct ActiveSpan {
    start: usize,
    end: usize,
    end_row: usize,
}

#[derive(Clone)]
pub(super) struct RawSlot {
    pub(super) cell_id: CellId,
    pub(super) is_origin: bool,
    pub(super) row_offset: usize,
    pub(super) col_offset: usize,
    pub(super) overlapping_cells: Vec<CellId>,
}

pub(super) struct PopulatedGrid {
    pub(super) raw_grid: Vec<Vec<Option<RawSlot>>>,
    pub(super) grid_sections: Vec<TableSection>,
    pub(super) row_section_idx: Vec<usize>,
    pub(super) row_is_table_wide_header: Vec<bool>,
}

/// Builds an expanded [`TableGridOutcome`] from already-collected table sections.
pub(super) fn build_grid(
    sections: &[CollectedSection<'_>],
    nested_by_cell: &HashMap<NodeId, Vec<usize>>,
    bounds: TableGridBounds,
) -> TableGridOutcome {
    let bounds = bounds.clamp_to_hard_limits();
    let mut anomalies = Vec::new();
    let (mut cells, mut prepared_sections) =
        match prepare_sections(sections, nested_by_cell, bounds, &mut anomalies) {
            Ok(prepared) => prepared,
            Err(refusal) => return TableGridOutcome::Refused(refusal),
        };

    // Dry-run sizing pass: O(cells) memory, zero grid allocation.
    let (total_rows, max_cols) = match measure_dimensions(&mut prepared_sections, bounds) {
        Ok(dims) => dims,
        Err(refusal) => return TableGridOutcome::Refused(refusal),
    };

    if total_rows == 0 || max_cols == 0 {
        return TableGridOutcome::Expanded(TableGrid {
            row_count: 0,
            col_count: 0,
            sections: Vec::new(),
            cells,
            rows: Vec::new(),
            anomalies,
            truncated: None,
        });
    }

    // Resolve bounded dimensions under Truncate (under Refuse, bounds already hold).
    let (kept_rows, kept_cols, truncated) = clamp_dimensions(total_rows, max_cols, bounds);
    if let Some(info) = truncated {
        anomalies.push(TableAnomaly::Truncated(info));
    }
    if kept_rows == 0 || kept_cols == 0 {
        return TableGridOutcome::Expanded(TableGrid {
            row_count: 0,
            col_count: 0,
            sections: Vec::new(),
            cells,
            rows: Vec::new(),
            anomalies,
            truncated,
        });
    }

    let populated = match populate_grid(
        &prepared_sections,
        &mut cells,
        kept_rows,
        kept_cols,
        bounds,
        &mut anomalies,
    ) {
        Ok(populated) => populated,
        Err(refusal) => return TableGridOutcome::Refused(refusal),
    };

    // Record holes in row-major order.
    for (r, row) in populated.raw_grid.iter().enumerate() {
        for (c, slot) in row.iter().enumerate() {
            if slot.is_none() {
                anomalies.push(TableAnomaly::Hole { row: r, col: c });
            }
        }
    }

    let rows = match resolve_headers(&populated, &cells, bounds, &mut anomalies) {
        Ok(rows) => rows,
        Err(refusal) => return TableGridOutcome::Refused(refusal),
    };

    TableGridOutcome::Expanded(TableGrid {
        row_count: kept_rows,
        col_count: kept_cols,
        sections: populated.grid_sections,
        cells,
        rows,
        anomalies,
        truncated,
    })
}

fn prepare_sections(
    sections: &[CollectedSection<'_>],
    nested_by_cell: &HashMap<NodeId, Vec<usize>>,
    bounds: TableGridBounds,
    anomalies: &mut Vec<TableAnomaly>,
) -> Result<(Vec<SourceCell>, Vec<PreparedSection>), TableGridRefusal> {
    let mut cells = Vec::new();
    let mut prepared_sections = Vec::with_capacity(sections.len());
    let mut source_row_index = 0usize;

    for section in sections {
        let mut prepared_rows = Vec::with_capacity(section.rows.len());
        for (section_row_index, row_node) in section.rows.iter().enumerate() {
            let dom_cells = row_cells(row_node);
            let mut prepared_row = Vec::with_capacity(dom_cells.len());
            for (source_cell_index, cell_node) in dom_cells.iter().enumerate() {
                let cell_id = CellId(cells.len());
                let coords = CellSourceCoords {
                    section: section.kind,
                    section_row_index,
                    source_row_index,
                    source_cell_index,
                };
                let (source_cell, prepared_cell) = prepare_cell(
                    cell_node,
                    cell_id,
                    coords,
                    nested_by_cell,
                    bounds,
                    anomalies,
                )?;
                cells.push(source_cell);
                prepared_row.push(prepared_cell);
            }
            prepared_rows.push(prepared_row);
            source_row_index += 1;
        }
        prepared_sections.push(PreparedSection {
            kind: section.kind,
            height: prepared_rows.len(),
            rows: prepared_rows,
            promoted_header_rows: section.promoted_header_rows,
        });
    }

    Ok((cells, prepared_sections))
}

fn resolve_colspan(
    cell_node: &NodeRef<'_>,
    cell_id: CellId,
    bounds: TableGridBounds,
    anomalies: &mut Vec<TableAnomaly>,
) -> Result<usize, TableGridRefusal> {
    let raw = cell_node.attr("colspan").map(|v| v.to_string());
    match parse_span(raw.as_deref(), SpanAttribute::Colspan) {
        ParsedSpan::Fixed(n) => Ok(n),
        ParsedSpan::RowspanZero => Ok(1),
        ParsedSpan::Malformed => {
            anomalies.push(TableAnomaly::MalformedSpan {
                cell_id,
                attribute: SpanAttribute::Colspan,
                raw_value: raw.unwrap_or_default(),
                fallback: 1,
            });
            Ok(1)
        }
        ParsedSpan::Overflow => {
            let raw_value = raw.unwrap_or_default();
            if bounds.overflow_policy == GridOverflowPolicy::Refuse {
                return Err(TableGridRefusal::SpanArithmeticOverflow {
                    cell_id,
                    attribute: SpanAttribute::Colspan,
                    raw_value,
                });
            }
            anomalies.push(TableAnomaly::SpanOverflow {
                cell_id,
                attribute: SpanAttribute::Colspan,
                raw_value,
            });
            Ok(bounds.max_cols.saturating_add(1))
        }
    }
}

fn resolve_rowspan(
    cell_node: &NodeRef<'_>,
    cell_id: CellId,
    bounds: TableGridBounds,
    anomalies: &mut Vec<TableAnomaly>,
) -> Result<RowSpanSpec, TableGridRefusal> {
    let raw = cell_node.attr("rowspan").map(|v| v.to_string());
    match parse_span(raw.as_deref(), SpanAttribute::Rowspan) {
        ParsedSpan::Fixed(n) => Ok(RowSpanSpec::Fixed(n)),
        ParsedSpan::RowspanZero => Ok(RowSpanSpec::ToSectionEnd),
        ParsedSpan::Malformed => {
            anomalies.push(TableAnomaly::MalformedSpan {
                cell_id,
                attribute: SpanAttribute::Rowspan,
                raw_value: raw.unwrap_or_default(),
                fallback: 1,
            });
            Ok(RowSpanSpec::Fixed(1))
        }
        ParsedSpan::Overflow => {
            let raw_value = raw.unwrap_or_default();
            if bounds.overflow_policy == GridOverflowPolicy::Refuse {
                return Err(TableGridRefusal::SpanArithmeticOverflow {
                    cell_id,
                    attribute: SpanAttribute::Rowspan,
                    raw_value,
                });
            }
            anomalies.push(TableAnomaly::SpanOverflow {
                cell_id,
                attribute: SpanAttribute::Rowspan,
                raw_value,
            });
            Ok(RowSpanSpec::Fixed(bounds.max_rows.saturating_add(1)))
        }
    }
}

fn prepare_cell(
    cell_node: &NodeRef<'_>,
    cell_id: CellId,
    coords: CellSourceCoords,
    nested_by_cell: &HashMap<NodeId, Vec<usize>>,
    bounds: TableGridBounds,
    anomalies: &mut Vec<TableAnomaly>,
) -> Result<(SourceCell, PreparedCell), TableGridRefusal> {
    let kind = if name(cell_node) == "th" {
        CellKind::Header
    } else {
        CellKind::Data
    };
    let colspan = resolve_colspan(cell_node, cell_id, bounds, anomalies)?;
    let rowspan_spec = resolve_rowspan(cell_node, cell_id, bounds, anomalies)?;
    let scope = cell_node
        .attr("scope")
        .and_then(|value| parse_scope(&value));
    let html_id = cell_node
        .attr("id")
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    let headers_attr = cell_node
        .attr("headers")
        .map(|v| v.split_ascii_whitespace().map(str::to_owned).collect())
        .unwrap_or_default();
    let nested_table_indices = nested_by_cell
        .get(&cell_node.id)
        .cloned()
        .unwrap_or_default();

    let initial_rowspan = match rowspan_spec {
        RowSpanSpec::Fixed(n) => n,
        RowSpanSpec::ToSectionEnd => 1,
    };
    let source = SourceCell {
        id: cell_id,
        section: coords.section,
        section_row_index: coords.section_row_index,
        source_row_index: coords.source_row_index,
        source_cell_index: coords.source_cell_index,
        kind,
        text: text(cell_node),
        colspan,
        rowspan: initial_rowspan,
        scope,
        html_id,
        headers_attr,
        origin: None,
        nested_table_indices,
    };
    let prepared = PreparedCell {
        cell_id,
        colspan,
        rowspan: rowspan_spec,
    };
    Ok((source, prepared))
}

fn check_refuse_bounds(
    needed_rows: Option<usize>,
    needed_cols: Option<usize>,
    bounds: TableGridBounds,
) -> Result<(), TableGridRefusal> {
    if bounds.overflow_policy != GridOverflowPolicy::Refuse {
        return Ok(());
    }
    let needed_area = needed_rows
        .zip(needed_cols)
        .and_then(|(rows, cols)| rows.checked_mul(cols));
    if needed_rows.is_none_or(|rows| rows > bounds.max_rows)
        || needed_cols.is_none_or(|cols| cols > bounds.max_cols)
        || needed_area.is_none_or(|area| area > bounds.max_area)
    {
        return Err(TableGridRefusal::ExcessiveArea {
            required_rows: needed_rows.unwrap_or(usize::MAX),
            required_cols: needed_cols.unwrap_or(usize::MAX),
            required_area: needed_area,
            max_rows: bounds.max_rows,
            max_cols: bounds.max_cols,
            max_area: bounds.max_area,
        });
    }
    Ok(())
}

fn measure_dimensions(
    prepared_sections: &mut [PreparedSection],
    bounds: TableGridBounds,
) -> Result<(usize, usize), TableGridRefusal> {
    let mut total_rows = 0usize;
    let mut max_cols = 0usize;
    for section in prepared_sections {
        let mut section_height = section.rows.len();
        // Active rowspan intervals from prior rows, kept sorted by `start` so
        // each row places cells in O(row.len() + active.len()) linear time.
        let mut active: Vec<ActiveSpan> = Vec::new();
        let mut row_new_spans: Vec<ActiveSpan> = Vec::new();

        for (row_idx, row) in section.rows.iter().enumerate() {
            active.retain(|span| span.end_row > row_idx);
            row_new_spans.clear();

            let mut active_idx = 0usize;
            let mut col = 0usize;
            for cell in row {
                while active_idx < active.len() && active[active_idx].end <= col {
                    active_idx += 1;
                }
                while active_idx < active.len() && active[active_idx].start <= col {
                    col = col.max(active[active_idx].end);
                    active_idx += 1;
                }

                let col_end = if let Some(end) = col.checked_add(cell.colspan) {
                    end
                } else {
                    check_refuse_bounds(total_rows.checked_add(section_height), None, bounds)?;
                    usize::MAX
                };
                max_cols = max_cols.max(col_end);

                let end_row = match cell.rowspan {
                    RowSpanSpec::ToSectionEnd => usize::MAX,
                    RowSpanSpec::Fixed(span) => {
                        if let Some(end) = row_idx.checked_add(span) {
                            section_height = section_height.max(end);
                            end
                        } else {
                            check_refuse_bounds(None, Some(max_cols), bounds)?;
                            section_height = usize::MAX;
                            usize::MAX
                        }
                    }
                };

                if end_row > row_idx.saturating_add(1) && col < col_end {
                    row_new_spans.push(ActiveSpan {
                        start: col,
                        end: col_end,
                        end_row,
                    });
                }
                col = col_end;
                check_refuse_bounds(
                    total_rows.checked_add(section_height),
                    Some(max_cols),
                    bounds,
                )?;
            }

            if !row_new_spans.is_empty() {
                active = merge_active_spans(&active, &row_new_spans);
            }
        }
        section.height = section_height;
        total_rows = if let Some(sum) = total_rows.checked_add(section_height) {
            sum
        } else {
            check_refuse_bounds(None, Some(max_cols), bounds)?;
            usize::MAX
        };
        check_refuse_bounds(Some(total_rows), Some(max_cols), bounds)?;
    }
    Ok((total_rows, max_cols))
}

/// Merges two `start`-sorted [`ActiveSpan`] slices in linear time, dropping
/// spans completely dominated by an immediately preceding span.
fn merge_active_spans(existing: &[ActiveSpan], added: &[ActiveSpan]) -> Vec<ActiveSpan> {
    let mut merged: Vec<ActiveSpan> = Vec::with_capacity(existing.len() + added.len());
    let mut i = 0usize;
    let mut j = 0usize;
    let mut push_non_dominated = |span: ActiveSpan| {
        if let Some(&prev) = merged.last()
            && prev.start <= span.start
            && prev.end >= span.end
            && prev.end_row >= span.end_row
        {
            return;
        }
        merged.push(span);
    };

    while i < existing.len() && j < added.len() {
        let a = existing[i];
        let b = added[j];
        if (
            a.start,
            std::cmp::Reverse(a.end),
            std::cmp::Reverse(a.end_row),
        ) <= (
            b.start,
            std::cmp::Reverse(b.end),
            std::cmp::Reverse(b.end_row),
        ) {
            push_non_dominated(a);
            i += 1;
        } else {
            push_non_dominated(b);
            j += 1;
        }
    }
    for &span in &existing[i..] {
        push_non_dominated(span);
    }
    for &span in &added[j..] {
        push_non_dominated(span);
    }
    merged
}

/// Iterative union-find next-index helper for O(1) amortized skipping across
/// already-filled grid slots and full grid rows.
fn find_next(parent: &mut [usize], mut x: usize) -> usize {
    while x < parent.len() && parent[x] != x {
        let next = parent[x];
        if next < parent.len() {
            parent[x] = parent[next];
        }
        x = next;
    }
    x
}

#[derive(Clone, Copy)]
struct CellPlacement {
    cell_id: CellId,
    grid_row: usize,
    col: usize,
    row_span_limit: usize,
    col_span_limit: usize,
}

struct GridFiller {
    raw_grid: Vec<Vec<Option<RawSlot>>>,
    unfilled_in_row: Vec<usize>,
    next_unfilled_row: Vec<usize>,
    next_unfilled_col: Vec<Vec<usize>>,
    kept_rows: usize,
    kept_cols: usize,
    total_overlaps: usize,
    overlaps_truncated: bool,
}

impl GridFiller {
    fn new(kept_rows: usize, kept_cols: usize) -> Self {
        Self {
            raw_grid: vec![vec![None; kept_cols]; kept_rows],
            unfilled_in_row: vec![kept_cols; kept_rows],
            next_unfilled_row: (0..=kept_rows).collect(),
            next_unfilled_col: (0..kept_rows).map(|_| (0..=kept_cols).collect()).collect(),
            kept_rows,
            kept_cols,
            total_overlaps: 0,
            overlaps_truncated: false,
        }
    }

    fn next_free_col(&mut self, row: usize, start_col: usize) -> usize {
        find_next(&mut self.next_unfilled_col[row], start_col)
    }

    fn fill_empty_slot(
        &mut self,
        target_row: usize,
        target_col: usize,
        cell_id: CellId,
        row_delta: usize,
        col_delta: usize,
    ) {
        self.raw_grid[target_row][target_col] = Some(RawSlot {
            cell_id,
            is_origin: row_delta == 0 && col_delta == 0,
            row_offset: row_delta,
            col_offset: col_delta,
            overlapping_cells: Vec::new(),
        });
        self.next_unfilled_col[target_row][target_col] = target_col + 1;
        self.unfilled_in_row[target_row] -= 1;
        if self.unfilled_in_row[target_row] == 0 {
            self.next_unfilled_row[target_row] = target_row + 1;
        }
    }

    fn place_cell(
        &mut self,
        placement: CellPlacement,
        bounds: TableGridBounds,
        anomalies: &mut Vec<TableAnomaly>,
    ) -> Result<(), TableGridRefusal> {
        let CellPlacement {
            cell_id,
            grid_row,
            col,
            row_span_limit,
            col_span_limit,
        } = placement;
        let row_end = grid_row + row_span_limit;
        let col_end = col + col_span_limit;

        if self.overlaps_truncated {
            self.fill_empty_rect(cell_id, grid_row, col, grid_row, row_end, col_end);
        } else {
            for target_row in grid_row..row_end {
                let row_delta = target_row - grid_row;
                for target_col in col..col_end {
                    let col_delta = target_col - col;
                    if self.raw_grid[target_row][target_col].is_none() {
                        self.fill_empty_slot(target_row, target_col, cell_id, row_delta, col_delta);
                        continue;
                    }
                    if self.total_overlaps >= bounds.max_overlaps {
                        if bounds.overflow_policy == GridOverflowPolicy::Refuse {
                            return Err(TableGridRefusal::ExcessiveOverlaps {
                                max_overlaps: bounds.max_overlaps,
                            });
                        }
                        self.overlaps_truncated = true;
                        anomalies.push(TableAnomaly::OverlapsTruncated {
                            limit: bounds.max_overlaps,
                        });
                        // Finish only empty slots for this cell via O(1) skip pointers.
                        self.fill_empty_rect(cell_id, grid_row, col, target_row, row_end, col_end);
                        return Ok(());
                    }
                    self.total_overlaps += 1;
                    if let Some(existing) = &mut self.raw_grid[target_row][target_col] {
                        anomalies.push(TableAnomaly::Overlap {
                            row: target_row,
                            col: target_col,
                            existing_cell: existing.cell_id,
                            overlapping_cell: cell_id,
                        });
                        // Cells are placed in strictly increasing CellId order and
                        // visit each (row, col) at most once, so `.last()` is O(1).
                        if existing.overlapping_cells.last() != Some(&cell_id) {
                            existing.overlapping_cells.push(cell_id);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn fill_empty_rect(
        &mut self,
        cell_id: CellId,
        origin_row: usize,
        origin_col: usize,
        start_row: usize,
        row_end: usize,
        col_end: usize,
    ) {
        let mut r = find_next(&mut self.next_unfilled_row, start_row);
        while r < row_end && r < self.kept_rows {
            let mut c = find_next(&mut self.next_unfilled_col[r], origin_col);
            while c < col_end && c < self.kept_cols {
                self.fill_empty_slot(r, c, cell_id, r - origin_row, c - origin_col);
                c = find_next(&mut self.next_unfilled_col[r], c + 1);
            }
            r = find_next(&mut self.next_unfilled_row, r + 1);
        }
    }
}

fn populate_grid(
    prepared_sections: &[PreparedSection],
    cells: &mut [SourceCell],
    kept_rows: usize,
    kept_cols: usize,
    bounds: TableGridBounds,
    anomalies: &mut Vec<TableAnomaly>,
) -> Result<PopulatedGrid, TableGridRefusal> {
    let mut filler = GridFiller::new(kept_rows, kept_cols);
    let mut grid_sections = Vec::with_capacity(prepared_sections.len());
    let mut row_section_idx = vec![0usize; kept_rows];
    let mut row_is_table_wide_header = vec![false; kept_rows];

    let mut section_start_row = 0usize;
    for (sec_idx, section) in prepared_sections.iter().enumerate() {
        let section_end_unclamped = section_start_row.saturating_add(section.height);
        let section_end_kept = section_end_unclamped.min(kept_rows);
        let kept_in_section = section_end_kept.saturating_sub(section_start_row);
        if kept_in_section > 0 {
            grid_sections.push(TableSection {
                kind: section.kind,
                start_row: section_start_row,
                row_count: kept_in_section,
            });
            for slot in &mut row_section_idx[section_start_row..section_end_kept] {
                *slot = sec_idx;
            }
            let wide_end = if section.kind == TableSectionKind::Head {
                section_end_kept
            } else {
                section_start_row
                    .saturating_add(section.promoted_header_rows)
                    .min(section_end_kept)
            };
            for flag in &mut row_is_table_wide_header[section_start_row..wide_end] {
                *flag = true;
            }
        }

        for (local_row, row) in section.rows.iter().enumerate() {
            let grid_row = section_start_row.saturating_add(local_row);
            for cell in row {
                let effective_rowspan = match cell.rowspan {
                    RowSpanSpec::Fixed(n) => n,
                    RowSpanSpec::ToSectionEnd => section.height.saturating_sub(local_row).max(1),
                };
                cells[cell.cell_id.0].rowspan = effective_rowspan;
            }
            if grid_row >= kept_rows {
                continue;
            }

            let mut col = 0usize;
            for cell in row {
                col = filler.next_free_col(grid_row, col);
                if col >= kept_cols {
                    continue;
                }

                cells[cell.cell_id.0].origin = Some(GridPosition { row: grid_row, col });
                let effective_rowspan = cells[cell.cell_id.0].rowspan;
                let row_span_limit = section_end_kept
                    .saturating_sub(grid_row)
                    .min(effective_rowspan);
                let col_span_limit = kept_cols.saturating_sub(col).min(cell.colspan);

                filler.place_cell(
                    CellPlacement {
                        cell_id: cell.cell_id,
                        grid_row,
                        col,
                        row_span_limit,
                        col_span_limit,
                    },
                    bounds,
                    anomalies,
                )?;
                col = col.saturating_add(cell.colspan);
            }
        }
        section_start_row = section_end_unclamped;
    }

    Ok(PopulatedGrid {
        raw_grid: filler.raw_grid,
        grid_sections,
        row_section_idx,
        row_is_table_wide_header,
    })
}

fn clamp_dimensions(
    observed_rows: usize,
    observed_cols: usize,
    bounds: TableGridBounds,
) -> (usize, usize, Option<TableTruncation>) {
    let mut kept_rows = observed_rows.min(bounds.max_rows);
    let mut kept_cols = observed_cols.min(bounds.max_cols);
    let mut reason = if observed_rows > bounds.max_rows {
        Some(TableTruncationReason::MaxRows)
    } else if observed_cols > bounds.max_cols {
        Some(TableTruncationReason::MaxCols)
    } else {
        None
    };

    if kept_rows
        .checked_mul(kept_cols)
        .is_none_or(|area| area > bounds.max_area)
    {
        if bounds.max_area == 0 {
            kept_rows = 0;
            kept_cols = 0;
        } else if kept_cols > bounds.max_area {
            kept_cols = bounds.max_area;
            kept_rows = kept_rows.min(1);
        } else if let Some(max_fit_rows) = bounds.max_area.checked_div(kept_cols) {
            kept_rows = max_fit_rows.min(kept_rows);
        }
        reason = Some(TableTruncationReason::MaxArea);
    }

    if kept_rows == 0 || kept_cols == 0 {
        kept_rows = 0;
        kept_cols = 0;
    }

    let truncated = reason.map(|reason| TableTruncation {
        reason,
        max_rows: bounds.max_rows,
        max_cols: bounds.max_cols,
        max_area: bounds.max_area,
        observed_rows,
        observed_cols,
        kept_rows,
        kept_cols,
    });
    (kept_rows, kept_cols, truncated)
}

pub(super) fn parse_span(raw: Option<&str>, attribute: SpanAttribute) -> ParsedSpan {
    let Some(raw) = raw else {
        return ParsedSpan::Fixed(1);
    };
    let trimmed = raw.trim_matches(|ch: char| ch.is_ascii_whitespace());
    if trimmed.is_empty() || !trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        return ParsedSpan::Malformed;
    }
    match trimmed.parse::<usize>() {
        Ok(0) => match attribute {
            SpanAttribute::Rowspan => ParsedSpan::RowspanZero,
            SpanAttribute::Colspan => ParsedSpan::Malformed,
        },
        Ok(n) => ParsedSpan::Fixed(n),
        Err(_) => ParsedSpan::Overflow,
    }
}

fn parse_scope(raw: &str) -> Option<CellScope> {
    let trimmed = raw.trim_matches(|ch: char| ch.is_ascii_whitespace());
    if trimmed.eq_ignore_ascii_case("row") {
        Some(CellScope::Row)
    } else if trimmed.eq_ignore_ascii_case("col") {
        Some(CellScope::Col)
    } else if trimmed.eq_ignore_ascii_case("rowgroup") {
        Some(CellScope::RowGroup)
    } else if trimmed.eq_ignore_ascii_case("colgroup") {
        Some(CellScope::ColGroup)
    } else {
        None
    }
}
