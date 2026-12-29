//! Public data model for expanded table grid resolution (Spec #4756,
//! ticket #4861): cell identities, section kinds, grid slots, ordered
//! headers, bounds, anomalies, truncation metadata, and pre-allocation
//! refusals.

use std::collections::HashSet;
use std::sync::Arc;

/// Branded 0-based identity of an original `<th>`/`<td>` cell within one
/// table, in source order. A merged cell spanning multiple rows or columns
/// keeps one `CellId` across all covered grid positions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CellId(pub usize);

/// Which structural section of a `<table>` a row or cell belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TableSectionKind {
    /// `<thead>`, or leading all-`<th>` rows when no `<thead>` is present.
    Head,
    /// `<tbody>` or direct `<tr>` rows.
    Body,
    /// `<tfoot>` rows (ordered after body rows, matching ordinary `Table`).
    Foot,
}

/// Whether an original cell is a header (`<th>`) or data (`<td>`) cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CellKind {
    /// `<th>`.
    Header,
    /// `<td>`.
    Data,
}

/// Explicit HTML `scope` attribute on a `<th>` cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CellScope {
    /// `scope="row"`.
    Row,
    /// `scope="col"`.
    Col,
    /// `scope="rowgroup"`.
    RowGroup,
    /// `scope="colgroup"`.
    ColGroup,
}

/// Which span attribute carried a malformed or overflowing value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SpanAttribute {
    /// `colspan`.
    Colspan,
    /// `rowspan`.
    Rowspan,
}

/// A 0-based `(row, col)` coordinate in the expanded grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GridPosition {
    /// 0-based expanded grid row index.
    pub row: usize,
    /// 0-based expanded grid column index.
    pub col: usize,
}

/// Policy when a table's expanded dimensions or checked area exceed bounds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GridOverflowPolicy {
    /// Refuse grid expansion before allocating the grid matrix.
    #[default]
    Refuse,
    /// Truncate the expanded grid explicitly to stay within bounds.
    Truncate,
}

/// Dimension, area, header-reference, and overlap bounds enforced before
/// unbounded allocation of an expanded grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableGridBounds {
    /// Maximum expanded grid rows.
    pub max_rows: usize,
    /// Maximum expanded grid columns.
    pub max_cols: usize,
    /// Maximum checked area (`rows * cols`).
    pub max_area: usize,
    /// Maximum total header-reference associations resolved across the grid.
    pub max_header_refs: usize,
    /// Maximum overlap anomalies / overlapping-cell entries recorded across the grid.
    pub max_overlaps: usize,
    /// Whether exceeding bounds refuses expansion or truncates explicitly.
    pub overflow_policy: GridOverflowPolicy,
}

impl TableGridBounds {
    /// Hard safety ceiling on expanded grid rows regardless of caller input.
    pub const HARD_MAX_ROWS: usize = 4_096;
    /// Hard safety ceiling on expanded grid columns regardless of caller input.
    pub const HARD_MAX_COLS: usize = 1_024;
    /// Hard safety ceiling on expanded grid area (`rows * cols`) regardless of caller input.
    pub const HARD_MAX_AREA: usize = 200_000;
    /// Hard safety ceiling on resolved header references regardless of caller input.
    pub const HARD_MAX_HEADER_REFS: usize = 500_000;
    /// Hard safety ceiling on recorded overlap anomalies regardless of caller input.
    pub const HARD_MAX_OVERLAPS: usize = 10_000;

    /// Clamps every bound to the hard safety ceilings so oversized caller
    /// inputs (such as `u32::MAX`) cannot trigger unbounded grid allocation.
    #[must_use]
    pub const fn clamp_to_hard_limits(self) -> Self {
        const fn cap(value: usize, max: usize) -> usize {
            if value > max { max } else { value }
        }
        Self {
            max_rows: cap(self.max_rows, Self::HARD_MAX_ROWS),
            max_cols: cap(self.max_cols, Self::HARD_MAX_COLS),
            max_area: cap(self.max_area, Self::HARD_MAX_AREA),
            max_header_refs: cap(self.max_header_refs, Self::HARD_MAX_HEADER_REFS),
            max_overlaps: cap(self.max_overlaps, Self::HARD_MAX_OVERLAPS),
            overflow_policy: self.overflow_policy,
        }
    }
}

impl Default for TableGridBounds {
    fn default() -> Self {
        Self {
            max_rows: 1_000,
            max_cols: 256,
            max_area: 50_000,
            max_header_refs: 200_000,
            max_overlaps: 1_024,
            overflow_policy: GridOverflowPolicy::Refuse,
        }
    }
}

/// Options controlling optional expanded grid generation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TableGridOptions {
    /// When `false` (default), no grid is computed or allocated.
    pub expand_grid: bool,
    /// Bounds enforced before grid allocation when `expand_grid` is `true`.
    pub bounds: TableGridBounds,
}

/// One row-group section in the expanded grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableSection {
    /// Section kind (`Head`, `Body`, `Foot`).
    pub kind: TableSectionKind,
    /// First expanded grid row index belonging to this section.
    pub start_row: usize,
    /// Number of expanded grid rows in this section.
    pub row_count: usize,
}

/// One original `<th>`/`<td>` cell in source order, preserving its identity
/// and metadata independently of grid expansion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceCell {
    /// Stable identity within this table.
    pub id: CellId,
    /// Section containing this cell.
    pub section: TableSectionKind,
    /// 0-based row index within its section.
    pub section_row_index: usize,
    /// 0-based row index across the table's ordered rows.
    pub source_row_index: usize,
    /// 0-based cell index within its `<tr>`.
    pub source_cell_index: usize,
    /// Header (`<th>`) or data (`<td>`).
    pub kind: CellKind,
    /// Collapsed cell text (excluding nested tables, `<br>` as space).
    pub text: String,
    /// Effective `colspan` (>= 1).
    pub colspan: usize,
    /// Effective `rowspan` (>= 1, after resolving `rowspan="0"` to section height).
    pub rowspan: usize,
    /// Explicit HTML `scope` attribute, when valid.
    pub scope: Option<CellScope>,
    /// Element `id` attribute, when non-empty.
    pub html_id: Option<String>,
    /// Explicit whitespace-separated `headers` attribute tokens.
    pub headers_attr: Vec<String>,
    /// Top-left anchor coordinate in the expanded grid, or `None` if truncated before placement.
    pub origin: Option<GridPosition>,
    /// Document-order indices of nested tables directly contained in this cell.
    pub nested_table_indices: Vec<usize>,
}

/// Reference to a header cell associated with a grid slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeaderRef {
    /// Original header cell identity.
    pub cell_id: CellId,
    /// Header cell's collapsed text, shared across slots via [`Arc<str>`] so
    /// header resolution never clones header strings per slot.
    pub text: Arc<str>,
}

/// An occupied position in the expanded grid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GridCell {
    /// Identity of the original cell occupying this slot.
    pub cell_id: CellId,
    /// `true` only at the cell's top-left origin position; `false` on spanned positions.
    pub is_origin: bool,
    /// Row offset from the cell's origin (`0` at origin).
    pub row_offset: usize,
    /// Column offset from the cell's origin (`0` at origin).
    pub col_offset: usize,
    /// Additional original cell IDs that malformedly overlapped this slot
    /// (bounded across the grid by [`TableGridBounds::max_overlaps`]).
    pub overlapping_cells: Vec<CellId>,
    /// Ordered parent-to-child column headers for this slot.
    pub column_headers: Vec<HeaderRef>,
    /// Ordered left-to-right row headers for this slot.
    pub row_headers: Vec<HeaderRef>,
    /// Ordered headers explicitly named via HTML `headers="..."`.
    pub explicit_headers: Vec<HeaderRef>,
}

impl GridCell {
    /// Canonical ordered headers for this slot: `explicit_headers` when
    /// non-empty, otherwise `column_headers` followed by `row_headers`
    /// deduplicated by [`CellId`]. Computed on demand so header lists are
    /// never duplicated in storage on every grid slot.
    #[must_use]
    pub fn headers(&self) -> Vec<&HeaderRef> {
        if !self.explicit_headers.is_empty() {
            return self.explicit_headers.iter().collect();
        }
        let mut combined = Vec::with_capacity(self.column_headers.len() + self.row_headers.len());
        combined.extend(self.column_headers.iter());
        if self.column_headers.len() <= 16 {
            for header in &self.row_headers {
                if !self
                    .column_headers
                    .iter()
                    .any(|col| col.cell_id == header.cell_id)
                {
                    combined.push(header);
                }
            }
        } else {
            let seen: HashSet<CellId> = self.column_headers.iter().map(|h| h.cell_id).collect();
            for header in &self.row_headers {
                if !seen.contains(&header.cell_id) {
                    combined.push(header);
                }
            }
        }
        combined
    }
}

/// One coordinate in the expanded grid: either occupied by a cell or an absent hole.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GridSlot {
    /// Covered by one (or overlapping) source cell(s).
    Occupied(GridCell),
    /// Unoccupied gap in an irregular table row or extended span.
    Hole,
}

/// Which bound triggered explicit truncation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TableTruncationReason {
    /// Row count exceeded `max_rows`.
    MaxRows,
    /// Column count exceeded `max_cols`.
    MaxCols,
    /// Checked area (`rows * cols`) exceeded `max_area`.
    MaxArea,
}

/// Details of explicit bounded truncation on an expanded grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableTruncation {
    /// Primary bound that triggered truncation.
    pub reason: TableTruncationReason,
    /// Configured `max_rows`.
    pub max_rows: usize,
    /// Configured `max_cols`.
    pub max_cols: usize,
    /// Configured `max_area`.
    pub max_area: usize,
    /// Required rows observed before truncation (saturated on overflow).
    pub observed_rows: usize,
    /// Required columns observed before truncation (saturated on overflow).
    pub observed_cols: usize,
    /// Actual rows kept in the allocated grid.
    pub kept_rows: usize,
    /// Actual columns kept in the allocated grid.
    pub kept_cols: usize,
}

/// Structural or malformed-input anomaly detected while building a `TableGrid`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableAnomaly {
    /// Two source cells cover the same `(row, col)` position.
    Overlap {
        /// Grid row coordinate.
        row: usize,
        /// Grid column coordinate.
        col: usize,
        /// First source cell occupying the slot.
        existing_cell: CellId,
        /// Later source cell overlapping the slot.
        overlapping_cell: CellId,
    },
    /// No source cell occupies `(row, col)` inside the grid rectangle.
    Hole {
        /// Grid row coordinate.
        row: usize,
        /// Grid column coordinate.
        col: usize,
    },
    /// A `colspan` or `rowspan` attribute had a malformed value and fell back to `fallback`.
    MalformedSpan {
        /// Source cell carrying the malformed attribute.
        cell_id: CellId,
        /// Which attribute was malformed.
        attribute: SpanAttribute,
        /// Raw attribute string.
        raw_value: String,
        /// Fallback span used (`1`).
        fallback: usize,
    },
    /// A `colspan` or `rowspan` attribute overflowed arithmetic bounds.
    SpanOverflow {
        /// Source cell carrying the overflowing attribute.
        cell_id: CellId,
        /// Which attribute overflowed.
        attribute: SpanAttribute,
        /// Raw attribute string.
        raw_value: String,
    },
    /// The expanded grid was explicitly truncated to fit bounds.
    Truncated(TableTruncation),
    /// Header-reference resolution hit [`TableGridBounds::max_header_refs`] under
    /// [`GridOverflowPolicy::Truncate`] and omitted remaining associations.
    HeaderRefsTruncated {
        /// Configured `max_header_refs` limit.
        limit: usize,
        /// Total header-reference associations observed before capping, or `None` on overflow.
        observed: Option<usize>,
    },
    /// Recorded overlaps hit [`TableGridBounds::max_overlaps`] under
    /// [`GridOverflowPolicy::Truncate`] and omitted remaining overlap records.
    OverlapsTruncated {
        /// Configured `max_overlaps` limit.
        limit: usize,
    },
}

/// Why expanded grid generation was refused before allocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableGridRefusal {
    /// Required dimensions or checked area exceeded `TableGridBounds` before allocation.
    ExcessiveArea {
        /// Required expanded row count.
        required_rows: usize,
        /// Required expanded column count.
        required_cols: usize,
        /// Checked product `required_rows * required_cols`, or `None` on multiplication overflow.
        required_area: Option<usize>,
        /// Configured `max_rows`.
        max_rows: usize,
        /// Configured `max_cols`.
        max_cols: usize,
        /// Configured `max_area`.
        max_area: usize,
    },
    /// A cell's span value overflowed integer arithmetic before allocation.
    SpanArithmeticOverflow {
        /// Source cell carrying the overflowing attribute.
        cell_id: CellId,
        /// Which attribute overflowed.
        attribute: SpanAttribute,
        /// Raw attribute string.
        raw_value: String,
    },
    /// Required header-reference associations exceeded `max_header_refs` before allocation.
    ExcessiveHeaderRefs {
        /// Total header-reference associations required, or `None` on overflow.
        required_header_refs: Option<usize>,
        /// Configured `max_header_refs`.
        max_header_refs: usize,
    },
    /// Malformed overlapping spans exceeded `max_overlaps`.
    ExcessiveOverlaps {
        /// Configured `max_overlaps`.
        max_overlaps: usize,
    },
}

/// Result of optional grid expansion for one table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableGridOutcome {
    /// Grid expanded within configured bounds.
    Expanded(TableGrid),
    /// Grid refused before allocating the matrix.
    Refused(TableGridRefusal),
}

/// Expanded 2D grid linking every position to its original cell and ordered headers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableGrid {
    /// Number of rows in `rows`.
    pub row_count: usize,
    /// Number of columns in each row of `rows`.
    pub col_count: usize,
    /// Ordered sections (`Head`, `Body`, `Foot`) and their grid row ranges.
    pub sections: Vec<TableSection>,
    /// All original cells in source order.
    pub cells: Vec<SourceCell>,
    /// Rectangular `row_count × col_count` expanded grid.
    pub rows: Vec<Vec<GridSlot>>,
    /// Explicit anomalies (overlaps, holes, malformed spans, overflow, truncation).
    pub anomalies: Vec<TableAnomaly>,
    /// Present when the grid was truncated under `GridOverflowPolicy::Truncate`.
    pub truncated: Option<TableTruncation>,
}
