//! Optional expanded table grid options and result contracts (spec #4756,
//! ticket #4861): preserves ordinary [`super::Table`] rows and Markdown
//! unchanged when `expand_grid` is off, and links every covered grid position
//! to its original source cell identity and ordered headers when enabled.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::Asked;

/// Overflow policy when expanded grid dimensions exceed bounds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GridOverflowPolicy {
    /// Refuse before allocation.
    #[default]
    Refuse,
    /// Truncate explicitly.
    Truncate,
}

/// Options for the `tables` format (`#4861`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TablesOptions {
    /// Expand 2D grid.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub expand_grid: bool,
    /// Max grid rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub max_rows: Option<u32>,
    /// Max grid columns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub max_cols: Option<u32>,
    /// Max grid area.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub max_area: Option<u32>,
    /// Max header refs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub max_header_refs: Option<u32>,
    /// Max overlap records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub max_overlaps: Option<u32>,
    /// Overflow policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "GridOverflowPolicy", extend("arrived_in" = "0.1"))]
    pub overflow_policy: Option<GridOverflowPolicy>,
}

/// The `tables` format: `true`, or its options.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum TablesFormat {
    /// Default options.
    Asked(Asked),
    /// Custom options.
    Options(TablesOptions),
}

impl TablesFormat {
    /// Whether expanded 2D grid resolution is enabled.
    #[must_use]
    pub const fn expand_grid(self) -> bool {
        match self {
            Self::Asked(Asked) => false,
            Self::Options(options) => options.expand_grid,
        }
    }

    /// Effective options (`expand_grid: false` for `true`).
    #[must_use]
    pub fn options(self) -> TablesOptions {
        match self {
            Self::Asked(Asked) => TablesOptions::default(),
            Self::Options(options) => options,
        }
    }
}

/// Structural section of an HTML `<table>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TableSectionKind {
    /// `<thead>` or leading all-`<th>` rows.
    Head,
    /// `<tbody>` or direct `<tr>` rows.
    Body,
    /// `<tfoot>` rows.
    Foot,
}

/// Whether an original cell is a header (`<th>`) or data (`<td>`) cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TableCellKind {
    /// `<th>`.
    Header,
    /// `<td>`.
    Data,
}

/// Explicit HTML `scope` attribute on a `<th>` cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TableCellScope {
    /// `scope="row"`.
    Row,
    /// `scope="col"`.
    Col,
    /// `scope="rowgroup"`.
    RowGroup,
    /// `scope="colgroup"`.
    ColGroup,
}

/// Span attribute that carried a malformed or overflowing value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TableSpanAttribute {
    /// `colspan`.
    Colspan,
    /// `rowspan`.
    Rowspan,
}

/// 0-based `(row, col)` coordinate in an expanded table grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct GridPosition {
    /// 0-based expanded grid row index.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub row: u32,
    /// 0-based expanded grid column index.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub col: u32,
}

/// One row-group section in an expanded table grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct TableSection {
    /// Section kind (`head`, `body`, `foot`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kind: TableSectionKind,
    /// First expanded grid row index belonging to this section.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub start_row: u32,
    /// Number of expanded grid rows in this section.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub row_count: u32,
}

/// One original `<th>`/`<td>` cell in source order, preserving its identity
/// across every spanned grid position.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TableSourceCell {
    /// 0-based stable cell identity within this table.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub id: u32,
    /// Section containing this cell.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub section: TableSectionKind,
    /// 0-based row index within its section.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub section_row_index: u32,
    /// 0-based row index across the table's ordered rows.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub source_row_index: u32,
    /// 0-based cell index within its `<tr>`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub source_cell_index: u32,
    /// Header (`<th>`) or data (`<td>`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kind: TableCellKind,
    /// Collapsed cell text excluding nested tables.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub text: String,
    /// Effective `colspan` (>= 1).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub colspan: u32,
    /// Effective `rowspan` (>= 1).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub rowspan: u32,
    /// Explicit HTML `scope` attribute when present and valid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "TableCellScope", extend("arrived_in" = "0.1"))]
    pub scope: Option<TableCellScope>,
    /// Element `id` attribute when non-empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String", extend("arrived_in" = "0.1"))]
    pub html_id: Option<String>,
    /// Whitespace-separated HTML `headers` attribute tokens.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub headers_attr: Vec<String>,
    /// Top-left anchor coordinate in the expanded grid, omitted if truncated before placement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "GridPosition", extend("arrived_in" = "0.1"))]
    pub origin: Option<GridPosition>,
    /// Document-order indices of nested tables directly contained in this cell.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub nested_table_indices: Vec<u32>,
}

/// Reference to an original header cell associated with a grid slot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TableHeaderRef {
    /// Original header cell identity.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub cell_id: u32,
    /// Collapsed text of the header cell.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub text: String,
}

/// One position in an expanded 2D table grid: occupied by a source cell or an absent hole.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TableGridSlot {
    /// Covered by one (or overlapping) source cell(s).
    Occupied {
        /// Identity of the original cell occupying this slot.
        #[schemars(extend("arrived_in" = "0.1"))]
        cell_id: u32,
        /// `true` only at the cell's top-left origin position.
        #[schemars(extend("arrived_in" = "0.1"))]
        is_origin: bool,
        /// Row offset from the cell's origin (`0` at origin).
        #[schemars(extend("arrived_in" = "0.1"))]
        row_offset: u32,
        /// Column offset from the cell's origin (`0` at origin).
        #[schemars(extend("arrived_in" = "0.1"))]
        col_offset: u32,
        /// Additional original cell IDs that malformedly overlapped this slot.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[schemars(extend("arrived_in" = "0.1"))]
        overlapping_cells: Vec<u32>,
        /// Canonical ordered headers (`explicit_headers` when non-empty, else `column_headers` + deduplicated `row_headers`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[schemars(extend("arrived_in" = "0.1"))]
        headers: Vec<TableHeaderRef>,
        /// Ordered parent-to-child column headers for this slot.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[schemars(extend("arrived_in" = "0.1"))]
        column_headers: Vec<TableHeaderRef>,
        /// Ordered left-to-right row headers for this slot.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[schemars(extend("arrived_in" = "0.1"))]
        row_headers: Vec<TableHeaderRef>,
        /// Ordered headers explicitly named via HTML `headers="..."`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[schemars(extend("arrived_in" = "0.1"))]
        explicit_headers: Vec<TableHeaderRef>,
    },
    /// Unoccupied gap in an irregular row or extended span.
    Hole,
}

/// Which bound triggered explicit truncation of an expanded table grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TableTruncationReason {
    /// Row count exceeded `max_rows`.
    MaxRows,
    /// Column count exceeded `max_cols`.
    MaxCols,
    /// Checked area (`rows * cols`) exceeded `max_area`.
    MaxArea,
}

/// Details of explicit bounded truncation on an expanded table grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct TableTruncation {
    /// Primary bound that triggered truncation.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: TableTruncationReason,
    /// Configured `max_rows`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_rows: u32,
    /// Configured `max_cols`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_cols: u32,
    /// Configured `max_area`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_area: u32,
    /// Required rows observed before truncation.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub observed_rows: u32,
    /// Required columns observed before truncation.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub observed_cols: u32,
    /// Actual rows kept in the allocated grid.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kept_rows: u32,
    /// Actual columns kept in the allocated grid.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kept_cols: u32,
}

/// Structural or malformed-input anomaly detected while building a [`TableGrid`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TableAnomaly {
    /// Two source cells cover the same `(row, col)` position.
    Overlap {
        /// Grid row coordinate.
        #[schemars(extend("arrived_in" = "0.1"))]
        row: u32,
        /// Grid column coordinate.
        #[schemars(extend("arrived_in" = "0.1"))]
        col: u32,
        /// First source cell occupying the slot.
        #[schemars(extend("arrived_in" = "0.1"))]
        existing_cell: u32,
        /// Later source cell overlapping the slot.
        #[schemars(extend("arrived_in" = "0.1"))]
        overlapping_cell: u32,
    },
    /// No source cell occupies `(row, col)` inside the grid rectangle.
    Hole {
        /// Grid row coordinate.
        #[schemars(extend("arrived_in" = "0.1"))]
        row: u32,
        /// Grid column coordinate.
        #[schemars(extend("arrived_in" = "0.1"))]
        col: u32,
    },
    /// A `colspan` or `rowspan` attribute had a malformed value and fell back to `fallback`.
    MalformedSpan {
        /// Source cell carrying the malformed attribute.
        #[schemars(extend("arrived_in" = "0.1"))]
        cell_id: u32,
        /// Which attribute was malformed.
        #[schemars(extend("arrived_in" = "0.1"))]
        attribute: TableSpanAttribute,
        /// Raw attribute string.
        #[schemars(extend("arrived_in" = "0.1"))]
        raw_value: String,
        /// Fallback span used (`1`).
        #[schemars(extend("arrived_in" = "0.1"))]
        fallback: u32,
    },
    /// A `colspan` or `rowspan` attribute overflowed arithmetic bounds.
    SpanOverflow {
        /// Source cell carrying the overflowing attribute.
        #[schemars(extend("arrived_in" = "0.1"))]
        cell_id: u32,
        /// Which attribute overflowed.
        #[schemars(extend("arrived_in" = "0.1"))]
        attribute: TableSpanAttribute,
        /// Raw attribute string.
        #[schemars(extend("arrived_in" = "0.1"))]
        raw_value: String,
    },
    /// The expanded grid was explicitly truncated to fit bounds.
    Truncated {
        /// Truncation details.
        #[schemars(extend("arrived_in" = "0.1"))]
        truncation: TableTruncation,
    },
    /// Header-reference resolution hit `max_header_refs` under `truncate` policy.
    HeaderRefsTruncated {
        /// Configured `max_header_refs` limit.
        #[schemars(extend("arrived_in" = "0.1"))]
        limit: u32,
        /// Total header-reference associations observed before capping, omitted on overflow.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(with = "u64", extend("arrived_in" = "0.1"))]
        observed: Option<u64>,
    },
    /// Recorded overlaps hit `max_overlaps` under `truncate` policy.
    OverlapsTruncated {
        /// Configured `max_overlaps` limit.
        #[schemars(extend("arrived_in" = "0.1"))]
        limit: u32,
    },
}

/// Why expanded grid generation was refused before allocation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TableGridRefusal {
    /// Required dimensions or checked area exceeded bounds before allocation.
    ExcessiveArea {
        /// Required expanded row count.
        #[schemars(extend("arrived_in" = "0.1"))]
        required_rows: u32,
        /// Required expanded column count.
        #[schemars(extend("arrived_in" = "0.1"))]
        required_cols: u32,
        /// Checked product `required_rows * required_cols`, omitted on overflow.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(with = "u64", extend("arrived_in" = "0.1"))]
        required_area: Option<u64>,
        /// Configured `max_rows`.
        #[schemars(extend("arrived_in" = "0.1"))]
        max_rows: u32,
        /// Configured `max_cols`.
        #[schemars(extend("arrived_in" = "0.1"))]
        max_cols: u32,
        /// Configured `max_area`.
        #[schemars(extend("arrived_in" = "0.1"))]
        max_area: u32,
    },
    /// A cell's span value overflowed integer arithmetic before allocation.
    SpanArithmeticOverflow {
        /// Source cell carrying the overflowing attribute.
        #[schemars(extend("arrived_in" = "0.1"))]
        cell_id: u32,
        /// Which attribute overflowed.
        #[schemars(extend("arrived_in" = "0.1"))]
        attribute: TableSpanAttribute,
        /// Raw attribute string.
        #[schemars(extend("arrived_in" = "0.1"))]
        raw_value: String,
    },
    /// Required header-reference associations exceeded `max_header_refs` before allocation.
    ExcessiveHeaderRefs {
        /// Total header-reference associations required, omitted on overflow.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(with = "u64", extend("arrived_in" = "0.1"))]
        required_header_refs: Option<u64>,
        /// Configured `max_header_refs`.
        #[schemars(extend("arrived_in" = "0.1"))]
        max_header_refs: u32,
    },
    /// Malformed overlapping spans exceeded `max_overlaps`.
    ExcessiveOverlaps {
        /// Configured `max_overlaps`.
        #[schemars(extend("arrived_in" = "0.1"))]
        max_overlaps: u32,
    },
}

/// Expanded 2D grid linking every position to its original cell and ordered headers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TableGrid {
    /// Number of rows in `rows`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub row_count: u32,
    /// Number of columns in each row of `rows`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub col_count: u32,
    /// Ordered sections (`head`, `body`, `foot`) and their grid row ranges.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sections: Vec<TableSection>,
    /// All original cells in source order.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub cells: Vec<TableSourceCell>,
    /// Rectangular `row_count x col_count` expanded grid.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub rows: Vec<Vec<TableGridSlot>>,
    /// Explicit anomalies (overlaps, holes, malformed spans, overflow, truncation).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub anomalies: Vec<TableAnomaly>,
    /// Truncation details when truncated under `overflow_policy: "truncate"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "TableTruncation", extend("arrived_in" = "0.1"))]
    pub truncated: Option<TableTruncation>,
}

/// Result of optional 2D grid expansion for one table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TableGridOutcome {
    /// Grid expanded within configured bounds.
    Expanded {
        /// Expanded 2D table grid.
        #[schemars(extend("arrived_in" = "0.1"))]
        grid: TableGrid,
    },
    /// Grid refused before allocating the matrix.
    Refused {
        /// Pre-allocation refusal details.
        #[schemars(extend("arrived_in" = "0.1"))]
        refusal: TableGridRefusal,
    },
}
