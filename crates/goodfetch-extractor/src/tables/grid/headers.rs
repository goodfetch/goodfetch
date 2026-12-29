//! Bounded ordered header association for expanded table grids (Spec #4756,
//! ticket #4861): pre-checks total header-reference associations before
//! allocation, shares header text via [`Arc<str>`], and resolves explicit
//! `headers="..."`, table-wide and section column headers, and row /
//! `scope="rowgroup"` headers in canonical order.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::super::types::{
    CellId, CellKind, CellScope, GridCell, GridOverflowPolicy, GridSlot, HeaderRef, SourceCell,
    TableAnomaly, TableGridBounds, TableGridRefusal,
};
use super::{PopulatedGrid, RawSlot};

#[derive(Default)]
struct OrderedIdSet {
    list: Vec<CellId>,
    set: HashSet<CellId>,
}

impl OrderedIdSet {
    fn insert(&mut self, id: CellId) {
        if self.set.insert(id) {
            self.list.push(id);
        }
    }

    fn contains(&self, id: CellId) -> bool {
        self.set.contains(&id)
    }

    fn len(&self) -> usize {
        self.list.len()
    }

    fn clear(&mut self) {
        self.list.clear();
        self.set.clear();
    }
}

struct HeaderSweepState {
    table_wide_col: Vec<OrderedIdSet>,
    section_col: Vec<OrderedIdSet>,
    prev_rows_rowgroups: Vec<Vec<CellId>>,
    prev_rg_cols: Vec<usize>,
    new_rg_cols: Vec<usize>,
    merge_rg_cols: Vec<usize>,
    prev_rowgroup_origin: Vec<Option<(usize, usize)>>,
    row_rowgroups: Vec<(usize, CellId)>,
    same_row: Vec<(usize, CellId)>,
    same_row_seen: HashSet<CellId>,
    active_rowgroup_count: usize,
    current_sec: Option<usize>,
}

impl HeaderSweepState {
    fn new(col_count: usize, cell_count: usize) -> Self {
        Self {
            table_wide_col: (0..col_count).map(|_| OrderedIdSet::default()).collect(),
            section_col: (0..col_count).map(|_| OrderedIdSet::default()).collect(),
            prev_rows_rowgroups: vec![Vec::new(); col_count],
            prev_rg_cols: Vec::new(),
            new_rg_cols: Vec::new(),
            merge_rg_cols: Vec::new(),
            prev_rowgroup_origin: vec![None; cell_count],
            row_rowgroups: Vec::new(),
            same_row: Vec::new(),
            same_row_seen: HashSet::new(),
            active_rowgroup_count: 0,
            current_sec: None,
        }
    }

    fn begin_row(&mut self, sec: usize) {
        if self.current_sec != Some(sec) {
            for sc in &mut self.section_col {
                sc.clear();
            }
            for &col in &self.prev_rg_cols {
                self.prev_rows_rowgroups[col].clear();
            }
            self.prev_rg_cols.clear();
            self.current_sec = Some(sec);
        }
        self.active_rowgroup_count = 0;
        self.same_row.clear();
        self.same_row_seen.clear();
        self.row_rowgroups.clear();
    }

    fn enter_col(&mut self, col: usize) {
        self.active_rowgroup_count += self.prev_rows_rowgroups[col].len();
    }

    fn has_prev_rowgroup(&self, id: CellId, sec: usize, col: usize) -> bool {
        self.prev_rowgroup_origin[id.0].is_some_and(|(s, oc)| s == sec && oc <= col)
    }

    fn record_slot(&mut self, index: &HeaderIndex<'_>, r: usize, c: usize, raw: &RawSlot) {
        let cell_id = raw.cell_id;
        let cand = &index.cells[cell_id.0];
        if index.is_column_header(cand, r) {
            if index.row_is_table_wide_header[r] {
                self.table_wide_col[c].insert(cell_id);
            } else if !self.table_wide_col[c].contains(cell_id) {
                self.section_col[c].insert(cell_id);
            }
        }
        if index.is_row_header(cand, r) {
            let sec = index.row_section_idx[r];
            if !self.has_prev_rowgroup(cell_id, sec, c) && self.same_row_seen.insert(cell_id) {
                self.same_row.push((c, cell_id));
            }
            if cand.scope == Some(CellScope::RowGroup) && raw.is_origin {
                self.row_rowgroups.push((c, cell_id));
            }
        }
    }

    fn finish_row(&mut self, sec: usize) {
        if self.row_rowgroups.is_empty() {
            return;
        }
        self.new_rg_cols.clear();
        for (col, id) in self.row_rowgroups.drain(..) {
            let was_empty = self.prev_rows_rowgroups[col].is_empty();
            self.prev_rows_rowgroups[col].push(id);
            self.prev_rowgroup_origin[id.0] = Some((sec, col));
            if was_empty {
                self.new_rg_cols.push(col);
            }
        }
        if self.new_rg_cols.is_empty() {
            return;
        }
        if self
            .prev_rg_cols
            .last()
            .is_none_or(|&last| last < self.new_rg_cols[0])
        {
            self.prev_rg_cols.extend_from_slice(&self.new_rg_cols);
        } else {
            self.merge_rg_cols.clear();
            let mut i = 0usize;
            let mut j = 0usize;
            while i < self.prev_rg_cols.len() && j < self.new_rg_cols.len() {
                if self.prev_rg_cols[i] < self.new_rg_cols[j] {
                    self.merge_rg_cols.push(self.prev_rg_cols[i]);
                    i += 1;
                } else {
                    self.merge_rg_cols.push(self.new_rg_cols[j]);
                    j += 1;
                }
            }
            self.merge_rg_cols
                .extend_from_slice(&self.prev_rg_cols[i..]);
            self.merge_rg_cols.extend_from_slice(&self.new_rg_cols[j..]);
            std::mem::swap(&mut self.prev_rg_cols, &mut self.merge_rg_cols);
        }
    }
}

struct HeaderIndex<'a> {
    raw_grid: &'a [Vec<Option<RawSlot>>],
    cells: &'a [SourceCell],
    row_section_idx: &'a [usize],
    row_is_table_wide_header: &'a [bool],
    row_all_headers: Vec<bool>,
    cell_explicit: Vec<Vec<CellId>>,
}

impl<'a> HeaderIndex<'a> {
    fn new(populated: &'a PopulatedGrid, cells: &'a [SourceCell]) -> Self {
        let id_to_cell: HashMap<&str, CellId> = cells
            .iter()
            .filter_map(|cell| cell.html_id.as_deref().map(|id| (id, cell.id)))
            .fold(HashMap::new(), |mut map, (id, cell_id)| {
                map.entry(id).or_insert(cell_id);
                map
            });

        let cell_explicit = cells
            .iter()
            .map(|cell| {
                let mut explicit = Vec::new();
                let mut seen = HashSet::new();
                for token in &cell.headers_attr {
                    if let Some(&header_id) = id_to_cell.get(token.as_str())
                        && header_id != cell.id
                        && seen.insert(header_id)
                    {
                        explicit.push(header_id);
                    }
                }
                explicit
            })
            .collect();

        let row_all_headers = populated
            .raw_grid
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

        Self {
            raw_grid: &populated.raw_grid,
            cells,
            row_section_idx: &populated.row_section_idx,
            row_is_table_wide_header: &populated.row_is_table_wide_header,
            row_all_headers,
            cell_explicit,
        }
    }

    fn is_column_header(&self, cell: &SourceCell, slot_row: usize) -> bool {
        if cell.kind != CellKind::Header {
            return false;
        }
        match cell.scope {
            Some(CellScope::Col | CellScope::ColGroup) => true,
            Some(CellScope::Row | CellScope::RowGroup) => false,
            None => self.row_is_table_wide_header[slot_row] || self.row_all_headers[slot_row],
        }
    }

    fn is_row_header(&self, cell: &SourceCell, slot_row: usize) -> bool {
        if cell.kind != CellKind::Header {
            return false;
        }
        match cell.scope {
            Some(CellScope::Row | CellScope::RowGroup) => true,
            Some(CellScope::Col | CellScope::ColGroup) => false,
            None => !self.row_is_table_wide_header[slot_row] && !self.row_all_headers[slot_row],
        }
    }

    /// Runs a zero-allocation O(rows * cols) dry run to compute the exact total
    /// header-reference count across the grid before allocating any `HeaderRef`.
    fn count_total_header_refs(&self, col_count: usize) -> Option<usize> {
        let mut sweep = HeaderSweepState::new(col_count, self.cells.len());
        let mut total = 0usize;

        for (r, row) in self.raw_grid.iter().enumerate() {
            let sec = self.row_section_idx[r];
            sweep.begin_row(sec);
            for (c, slot) in row.iter().enumerate() {
                sweep.enter_col(c);
                let Some(raw) = slot else {
                    continue;
                };
                let cell_id = raw.cell_id;
                let explicit_count = self.cell_explicit[cell_id.0].len();
                let col_self = usize::from(
                    sweep.table_wide_col[c].contains(cell_id)
                        || sweep.section_col[c].contains(cell_id),
                );
                let col_count_here =
                    sweep.table_wide_col[c].len() + sweep.section_col[c].len() - col_self;
                let row_self = usize::from(
                    sweep.has_prev_rowgroup(cell_id, sec, c)
                        || sweep.same_row_seen.contains(&cell_id),
                );
                let row_count_here =
                    sweep.active_rowgroup_count + sweep.same_row_seen.len() - row_self;

                total = total
                    .checked_add(explicit_count)?
                    .checked_add(col_count_here)?
                    .checked_add(row_count_here)?;
                sweep.record_slot(self, r, c, raw);
            }
            sweep.finish_row(sec);
        }
        Some(total)
    }

    fn materialize(&self, col_count: usize, mut remaining_budget: usize) -> Vec<Vec<GridSlot>> {
        let cell_texts: Vec<Arc<str>> = if remaining_budget > 0 {
            self.cells
                .iter()
                .map(|cell| Arc::<str>::from(cell.text.as_str()))
                .collect()
        } else {
            Vec::new()
        };
        let mut sweep = HeaderSweepState::new(col_count, self.cells.len());
        let mut rows_out = Vec::with_capacity(self.raw_grid.len());

        for (r, row) in self.raw_grid.iter().enumerate() {
            if remaining_budget == 0 {
                rows_out.push(
                    row.iter()
                        .map(|slot| empty_header_slot(slot.as_ref()))
                        .collect(),
                );
                continue;
            }
            let sec = self.row_section_idx[r];
            sweep.begin_row(sec);
            let mut slots = Vec::with_capacity(col_count);
            for (c, slot) in row.iter().enumerate() {
                if remaining_budget == 0 {
                    slots.push(empty_header_slot(slot.as_ref()));
                    continue;
                }
                sweep.enter_col(c);
                let Some(raw) = slot else {
                    slots.push(GridSlot::Hole);
                    continue;
                };
                let cell_id = raw.cell_id;

                let explicit_headers = collect_bounded_headers(
                    self.cell_explicit[cell_id.0].iter().copied(),
                    cell_id,
                    &cell_texts,
                    &mut remaining_budget,
                );
                let column_headers = collect_bounded_headers(
                    sweep.table_wide_col[c]
                        .list
                        .iter()
                        .chain(&sweep.section_col[c].list)
                        .copied(),
                    cell_id,
                    &cell_texts,
                    &mut remaining_budget,
                );
                let row_headers = collect_row_headers_bounded(
                    &sweep,
                    c,
                    cell_id,
                    &cell_texts,
                    &mut remaining_budget,
                );

                slots.push(GridSlot::Occupied(GridCell {
                    cell_id,
                    is_origin: raw.is_origin,
                    row_offset: raw.row_offset,
                    col_offset: raw.col_offset,
                    overlapping_cells: raw.overlapping_cells.clone(),
                    column_headers,
                    row_headers,
                    explicit_headers,
                }));
                if remaining_budget > 0 {
                    sweep.record_slot(self, r, c, raw);
                }
            }
            if remaining_budget > 0 {
                sweep.finish_row(sec);
            }
            rows_out.push(slots);
        }
        rows_out
    }
}

fn empty_header_slot(slot: Option<&RawSlot>) -> GridSlot {
    match slot {
        None => GridSlot::Hole,
        Some(raw) => GridSlot::Occupied(GridCell {
            cell_id: raw.cell_id,
            is_origin: raw.is_origin,
            row_offset: raw.row_offset,
            col_offset: raw.col_offset,
            overlapping_cells: raw.overlapping_cells.clone(),
            column_headers: Vec::new(),
            row_headers: Vec::new(),
            explicit_headers: Vec::new(),
        }),
    }
}

fn emit_one_header(
    header_id: CellId,
    self_id: CellId,
    cell_texts: &[Arc<str>],
    remaining_budget: &mut usize,
    out: &mut Vec<HeaderRef>,
) {
    if header_id == self_id || *remaining_budget == 0 {
        return;
    }
    *remaining_budget -= 1;
    out.push(HeaderRef {
        cell_id: header_id,
        text: Arc::clone(&cell_texts[header_id.0]),
    });
}

fn emit_header_slice(
    ids: &[CellId],
    self_id: CellId,
    cell_texts: &[Arc<str>],
    remaining_budget: &mut usize,
    out: &mut Vec<HeaderRef>,
) {
    for &header_id in ids {
        if header_id == self_id {
            continue;
        }
        if *remaining_budget == 0 {
            break;
        }
        *remaining_budget -= 1;
        out.push(HeaderRef {
            cell_id: header_id,
            text: Arc::clone(&cell_texts[header_id.0]),
        });
    }
}

fn collect_row_headers_bounded(
    sweep: &HeaderSweepState,
    col: usize,
    self_id: CellId,
    cell_texts: &[Arc<str>],
    remaining_budget: &mut usize,
) -> Vec<HeaderRef> {
    if *remaining_budget == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut ri = 0usize;
    let mut si = 0usize;

    while *remaining_budget > 0 {
        let next_rg = sweep.prev_rg_cols.get(ri).copied().filter(|&k| k <= col);
        let next_sr = sweep.same_row.get(si).copied().filter(|&(k, _)| k < col);
        match (next_rg, next_sr) {
            (Some(rg_c), Some((sr_c, sr_id))) => {
                if rg_c <= sr_c {
                    emit_header_slice(
                        &sweep.prev_rows_rowgroups[rg_c],
                        self_id,
                        cell_texts,
                        remaining_budget,
                        &mut out,
                    );
                    ri += 1;
                } else {
                    emit_one_header(sr_id, self_id, cell_texts, remaining_budget, &mut out);
                    si += 1;
                }
            }
            (Some(rg_c), None) => {
                emit_header_slice(
                    &sweep.prev_rows_rowgroups[rg_c],
                    self_id,
                    cell_texts,
                    remaining_budget,
                    &mut out,
                );
                ri += 1;
            }
            (None, Some((_, sr_id))) => {
                emit_one_header(sr_id, self_id, cell_texts, remaining_budget, &mut out);
                si += 1;
            }
            (None, None) => break,
        }
    }
    out
}

fn collect_bounded_headers(
    ids: impl Iterator<Item = CellId>,
    self_id: CellId,
    cell_texts: &[Arc<str>],
    remaining_budget: &mut usize,
) -> Vec<HeaderRef> {
    if *remaining_budget == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for header_id in ids {
        if header_id == self_id {
            continue;
        }
        if *remaining_budget == 0 {
            break;
        }
        *remaining_budget -= 1;
        out.push(HeaderRef {
            cell_id: header_id,
            text: Arc::clone(&cell_texts[header_id.0]),
        });
    }
    out
}

/// Resolves ordered headers for every occupied slot in `populated`, enforcing
/// [`TableGridBounds::max_header_refs`] before allocation.
pub(super) fn resolve_headers(
    populated: &PopulatedGrid,
    cells: &[SourceCell],
    bounds: TableGridBounds,
    anomalies: &mut Vec<TableAnomaly>,
) -> Result<Vec<Vec<GridSlot>>, TableGridRefusal> {
    let col_count = populated.raw_grid.first().map_or(0, Vec::len);
    let index = HeaderIndex::new(populated, cells);
    let required = index.count_total_header_refs(col_count);

    if required.is_none_or(|count| count > bounds.max_header_refs) {
        if bounds.overflow_policy == GridOverflowPolicy::Refuse {
            return Err(TableGridRefusal::ExcessiveHeaderRefs {
                required_header_refs: required,
                max_header_refs: bounds.max_header_refs,
            });
        }
        anomalies.push(TableAnomaly::HeaderRefsTruncated {
            limit: bounds.max_header_refs,
            observed: required,
        });
    }

    Ok(index.materialize(col_count, bounds.max_header_refs))
}
