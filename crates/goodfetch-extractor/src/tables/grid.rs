//! Expanded table grid builder (Spec #4756, ticket #4861): computes
//! bounded expanded grids from collected table sections, detects overlaps
//! and holes, enforces pre-allocation dimension/area bounds, and resolves
//! ordered column, row, and explicit `headers="..."` associations.

use std::collections::{HashMap, HashSet};

use dom_query::{NodeId, NodeRef};

use super::types::{
    CellId, CellKind, CellScope, GridCell, GridOverflowPolicy, GridPosition, GridSlot, HeaderRef,
    SourceCell, SpanAttribute, TableAnomaly, TableGrid, TableGridBounds, TableGridOutcome,
    TableGridRefusal, TableSection, TableSectionKind, TableTruncation, TableTruncationReason,
};
use super::{cells as row_cells, name, text};

/// One source section collected from a `<table>` before grid expansion.
pub(super) struct CollectedSection<'a> {
    pub kind: TableSectionKind,
    pub rows: Vec<NodeRef<'a>>,
}

#[derive(Clone, Copy, Debug)]
enum ParsedSpan {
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
}

#[derive(Clone)]
struct RawSlot {
    cell_id: CellId,
    is_origin: bool,
    row_offset: usize,
    col_offset: usize,
    overlapping_cells: Vec<CellId>,
}

/// Builds an expanded [`TableGridOutcome`] from already-collected table sections.
pub(super) fn build_grid(
    sections: &[CollectedSection<'_>],
    nested_by_cell: &HashMap<NodeId, Vec<usize>>,
    bounds: TableGridBounds,
) -> TableGridOutcome {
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

    let (raw_grid, grid_sections, row_section_idx) = populate_grid(
        &prepared_sections,
        &mut cells,
        kept_rows,
        kept_cols,
        &mut anomalies,
    );

    // Record holes in row-major order.
    for (r, row) in raw_grid.iter().enumerate() {
        for (c, slot) in row.iter().enumerate() {
            if slot.is_none() {
                anomalies.push(TableAnomaly::Hole { row: r, col: c });
            }
        }
    }

    let rows = resolve_headers(&raw_grid, &cells, &row_section_idx);

    TableGridOutcome::Expanded(TableGrid {
        row_count: kept_rows,
        col_count: kept_cols,
        sections: grid_sections,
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
                let (source_cell, prepared_cell) = prepare_cell(
                    cell_node,
                    cell_id,
                    section.kind,
                    section_row_index,
                    source_row_index,
                    source_cell_index,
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

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper carries cell source coordinates alongside bounds and anomaly collector"
)]
fn prepare_cell(
    cell_node: &NodeRef<'_>,
    cell_id: CellId,
    section: TableSectionKind,
    section_row_index: usize,
    source_row_index: usize,
    source_cell_index: usize,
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
        section,
        section_row_index,
        source_row_index,
        source_cell_index,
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
    needed_cols: usize,
    bounds: TableGridBounds,
) -> Result<(), TableGridRefusal> {
    if bounds.overflow_policy != GridOverflowPolicy::Refuse {
        return Ok(());
    }
    let needed_area = needed_rows.and_then(|rows| rows.checked_mul(needed_cols));
    if needed_rows.is_none_or(|rows| rows > bounds.max_rows)
        || needed_cols > bounds.max_cols
        || needed_area.is_none_or(|area| area > bounds.max_area)
    {
        return Err(TableGridRefusal::ExcessiveArea {
            required_rows: needed_rows.unwrap_or(usize::MAX),
            required_cols: needed_cols,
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
        let mut active: Vec<(usize, usize, usize)> = Vec::new();
        for (row_idx, row) in section.rows.iter().enumerate() {
            active.retain(|&(end_row, _, _)| end_row > row_idx);
            let mut col = 0usize;
            for cell in row {
                col = next_free_col(col, &active);
                let col_end = if let Some(end) = col.checked_add(cell.colspan) {
                    end
                } else {
                    check_refuse_bounds(
                        Some(total_rows.saturating_add(section_height)),
                        usize::MAX,
                        bounds,
                    )?;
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
                            check_refuse_bounds(None, max_cols, bounds)?;
                            section_height = usize::MAX;
                            usize::MAX
                        }
                    }
                };

                if end_row > row_idx.saturating_add(1) {
                    active.push((end_row, col, col_end));
                }
                col = col_end;
                check_refuse_bounds(total_rows.checked_add(section_height), max_cols, bounds)?;
            }
        }
        section.height = section_height;
        total_rows = if let Some(sum) = total_rows.checked_add(section_height) {
            sum
        } else {
            check_refuse_bounds(None, max_cols, bounds)?;
            usize::MAX
        };
        check_refuse_bounds(Some(total_rows), max_cols, bounds)?;
    }
    Ok((total_rows, max_cols))
}

fn populate_grid(
    prepared_sections: &[PreparedSection],
    cells: &mut [SourceCell],
    kept_rows: usize,
    kept_cols: usize,
    anomalies: &mut Vec<TableAnomaly>,
) -> (Vec<Vec<Option<RawSlot>>>, Vec<TableSection>, Vec<usize>) {
    let mut raw_grid: Vec<Vec<Option<RawSlot>>> = vec![vec![None; kept_cols]; kept_rows];
    let mut grid_sections = Vec::with_capacity(prepared_sections.len());
    let mut row_section_idx = vec![0usize; kept_rows];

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
                while col < kept_cols && raw_grid[grid_row][col].is_some() {
                    col += 1;
                }
                if col >= kept_cols {
                    continue;
                }

                cells[cell.cell_id.0].origin = Some(GridPosition { row: grid_row, col });
                let effective_rowspan = cells[cell.cell_id.0].rowspan;
                let row_span_limit = section_end_kept
                    .saturating_sub(grid_row)
                    .min(effective_rowspan);
                let col_span_limit = kept_cols.saturating_sub(col).min(cell.colspan);

                for row_delta in 0..row_span_limit {
                    let target_row = grid_row + row_delta;
                    for col_delta in 0..col_span_limit {
                        let target_col = col + col_delta;
                        match &mut raw_grid[target_row][target_col] {
                            None => {
                                raw_grid[target_row][target_col] = Some(RawSlot {
                                    cell_id: cell.cell_id,
                                    is_origin: row_delta == 0 && col_delta == 0,
                                    row_offset: row_delta,
                                    col_offset: col_delta,
                                    overlapping_cells: Vec::new(),
                                });
                            }
                            Some(existing) => {
                                anomalies.push(TableAnomaly::Overlap {
                                    row: target_row,
                                    col: target_col,
                                    existing_cell: existing.cell_id,
                                    overlapping_cell: cell.cell_id,
                                });
                                if !existing.overlapping_cells.contains(&cell.cell_id) {
                                    existing.overlapping_cells.push(cell.cell_id);
                                }
                            }
                        }
                    }
                }
                col = col.saturating_add(cell.colspan);
            }
        }
        section_start_row = section_end_unclamped;
    }

    (raw_grid, grid_sections, row_section_idx)
}

fn next_free_col(mut col: usize, active: &[(usize, usize, usize)]) -> usize {
    loop {
        let mut advanced = false;
        for &(_, start, end) in active {
            if col >= start && col < end {
                col = end;
                advanced = true;
            }
        }
        if !advanced {
            return col;
        }
    }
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

struct HeaderContext<'a> {
    raw_grid: &'a [Vec<Option<RawSlot>>],
    cells: &'a [SourceCell],
    row_section_idx: &'a [usize],
    id_to_cell: HashMap<&'a str, CellId>,
    row_all_headers: Vec<bool>,
}

impl HeaderContext<'_> {
    fn is_column_header(&self, cell: &SourceCell, slot_row: usize) -> bool {
        if cell.kind != CellKind::Header {
            return false;
        }
        match cell.scope {
            Some(CellScope::Col | CellScope::ColGroup) => true,
            Some(CellScope::Row | CellScope::RowGroup) => false,
            None => cell.section == TableSectionKind::Head || self.row_all_headers[slot_row],
        }
    }

    fn is_row_header(&self, cell: &SourceCell, slot_row: usize) -> bool {
        if cell.kind != CellKind::Header {
            return false;
        }
        match cell.scope {
            Some(CellScope::Row | CellScope::RowGroup) => true,
            Some(CellScope::Col | CellScope::ColGroup) => false,
            None => cell.section != TableSectionKind::Head && !self.row_all_headers[slot_row],
        }
    }

    fn resolve_slot(&self, r: usize, c: usize, raw: &RawSlot) -> GridCell {
        let source = &self.cells[raw.cell_id.0];

        let mut explicit_headers = Vec::new();
        let mut seen_explicit = HashSet::new();
        for token in &source.headers_attr {
            if let Some(&header_id) = self.id_to_cell.get(token.as_str())
                && header_id != raw.cell_id
                && seen_explicit.insert(header_id)
            {
                explicit_headers.push(HeaderRef {
                    cell_id: header_id,
                    text: self.cells[header_id.0].text.clone(),
                });
            }
        }

        let mut column_headers = Vec::new();
        let mut seen_col = HashSet::new();
        for hr in 0..r {
            if let Some(candidate) = &self.raw_grid[hr][c]
                && candidate.cell_id != raw.cell_id
            {
                let cand = &self.cells[candidate.cell_id.0];
                let in_scope = cand.section == TableSectionKind::Head
                    || self.row_section_idx[hr] == self.row_section_idx[r];
                if in_scope && self.is_column_header(cand, hr) && seen_col.insert(candidate.cell_id)
                {
                    column_headers.push(HeaderRef {
                        cell_id: candidate.cell_id,
                        text: cand.text.clone(),
                    });
                }
            }
        }

        let mut row_headers = Vec::new();
        let mut seen_row = HashSet::new();
        for slot in self.raw_grid[r].iter().take(c) {
            if let Some(candidate) = slot
                && candidate.cell_id != raw.cell_id
            {
                let cand = &self.cells[candidate.cell_id.0];
                if self.is_row_header(cand, r) && seen_row.insert(candidate.cell_id) {
                    row_headers.push(HeaderRef {
                        cell_id: candidate.cell_id,
                        text: cand.text.clone(),
                    });
                }
            }
        }

        let headers = if explicit_headers.is_empty() {
            let mut combined = Vec::with_capacity(column_headers.len() + row_headers.len());
            let mut seen = HashSet::new();
            for header in column_headers.iter().chain(&row_headers) {
                if seen.insert(header.cell_id) {
                    combined.push(header.clone());
                }
            }
            combined
        } else {
            explicit_headers.clone()
        };

        GridCell {
            cell_id: raw.cell_id,
            is_origin: raw.is_origin,
            row_offset: raw.row_offset,
            col_offset: raw.col_offset,
            overlapping_cells: raw.overlapping_cells.clone(),
            column_headers,
            row_headers,
            explicit_headers,
            headers,
        }
    }
}

fn resolve_headers(
    raw_grid: &[Vec<Option<RawSlot>>],
    cells: &[SourceCell],
    row_section_idx: &[usize],
) -> Vec<Vec<GridSlot>> {
    let id_to_cell: HashMap<&str, CellId> = cells
        .iter()
        .filter_map(|cell| cell.html_id.as_deref().map(|id| (id, cell.id)))
        .fold(HashMap::new(), |mut map, (id, cell_id)| {
            map.entry(id).or_insert(cell_id);
            map
        });

    let row_all_headers: Vec<bool> = raw_grid
        .iter()
        .map(|row| {
            let mut has_any = false;
            for slot in row.iter().flatten() {
                has_any = true;
                if cells[slot.cell_id.0].kind != CellKind::Header {
                    return false;
                }
            }
            has_any
        })
        .collect();

    let ctx = HeaderContext {
        raw_grid,
        cells,
        row_section_idx,
        id_to_cell,
        row_all_headers,
    };

    raw_grid
        .iter()
        .enumerate()
        .map(|(r, row)| {
            row.iter()
                .enumerate()
                .map(|(c, slot)| match slot {
                    Some(raw) => GridSlot::Occupied(ctx.resolve_slot(r, c, raw)),
                    None => GridSlot::Hole,
                })
                .collect()
        })
        .collect()
}

fn parse_span(raw: Option<&str>, attribute: SpanAttribute) -> ParsedSpan {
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
