//! Bounded sparse-grid materialization, table normalization, and Markdown /
//! plain-text rendering for workbooks and presentations (spec #4755, #4855).
//!
//! Enforces sparse-sheet implied-area `(max_row - min_row + 1) * (max_col -
//! min_col + 1)` and aggregate cell-count bounds BEFORE any dense row or cell
//! allocation.

use std::collections::BTreeMap;

use goodfetch_protocol::convert::DocumentPageStatus;
use goodfetch_protocol::page::Table;

use super::RawSection;
use crate::bounded_io::limit_exceeded_error;
use crate::convert_error::ConvertError;

/// Maximum number of sheets or slides accepted in one document.
pub(crate) const DEFAULT_MAX_SHEETS_OR_SLIDES: usize = 256;
/// Maximum implied dense area `(max_row - min_row + 1) * (max_col - min_col + 1)`
/// permitted for a single sheet before materialization.
pub(crate) const DEFAULT_MAX_IMPLIED_AREA: usize = 250_000;
/// Maximum total materialized cells across an entire workbook or presentation.
pub(crate) const DEFAULT_MAX_TOTAL_CELLS: usize = 500_000;
/// Maximum row span `max_row - min_row + 1` per sheet.
pub(crate) const DEFAULT_MAX_ROWS_PER_SHEET: usize = 50_000;
/// Maximum column span `max_col - min_col + 1` per sheet.
pub(crate) const DEFAULT_MAX_COLS_PER_SHEET: usize = 1_024;
/// Maximum combined extracted text + Markdown bytes across one document (16 MiB).
pub(crate) const DEFAULT_MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
/// Maximum entries in a workbook shared-string table (`SST`).
pub(crate) const DEFAULT_MAX_SHARED_STRINGS: usize = 200_000;
/// Maximum XML element nesting depth.
pub(crate) const DEFAULT_MAX_XML_DEPTH: usize = 128;
/// Maximum total XML events scanned per XML part.
pub(crate) const DEFAULT_MAX_XML_EVENTS: usize = 2_000_000;
/// Maximum BIFF8 records scanned across an `.xls` stream.
pub(crate) const DEFAULT_MAX_BIFF_RECORDS: usize = 1_000_000;

/// Structural bounds enforced across workbook and presentation parsing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SheetLimits {
    /// Maximum sheets in a workbook or slides in a presentation.
    pub(crate) sheets_or_slides: usize,
    /// Maximum sparse implied area `(max_row - min_row + 1) * (max_col - min_col + 1)` per sheet.
    pub(crate) implied_area: usize,
    /// Maximum total cells materialized across the whole document.
    pub(crate) total_cells: usize,
    /// Maximum row span per sheet.
    pub(crate) rows_per_sheet: usize,
    /// Maximum column span per sheet.
    pub(crate) cols_per_sheet: usize,
    /// Maximum combined extracted UTF-8 text and Markdown bytes.
    pub(crate) output_bytes: usize,
    /// Maximum shared-string table entries.
    pub(crate) shared_strings: usize,
    /// Maximum XML element nesting depth.
    pub(crate) xml_depth: usize,
    /// Maximum XML events per part.
    pub(crate) xml_events: usize,
    /// Maximum BIFF8 records in one `.xls` workbook.
    pub(crate) biff_records: usize,
}

impl Default for SheetLimits {
    fn default() -> Self {
        Self {
            sheets_or_slides: DEFAULT_MAX_SHEETS_OR_SLIDES,
            implied_area: DEFAULT_MAX_IMPLIED_AREA,
            total_cells: DEFAULT_MAX_TOTAL_CELLS,
            rows_per_sheet: DEFAULT_MAX_ROWS_PER_SHEET,
            cols_per_sheet: DEFAULT_MAX_COLS_PER_SHEET,
            output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            shared_strings: DEFAULT_MAX_SHARED_STRINGS,
            xml_depth: DEFAULT_MAX_XML_DEPTH,
            xml_events: DEFAULT_MAX_XML_EVENTS,
            biff_records: DEFAULT_MAX_BIFF_RECORDS,
        }
    }
}

/// Shared aggregate cell and output-byte budget across one document parse.
#[derive(Clone, Debug)]
pub(super) struct OutputBudget {
    remaining_cells: usize,
    remaining_output_bytes: usize,
    max_total_cells: usize,
    max_output_bytes: usize,
}

impl OutputBudget {
    /// Creates an output budget from `limits`.
    pub(super) const fn new(limits: SheetLimits) -> Self {
        Self {
            remaining_cells: limits.total_cells,
            remaining_output_bytes: limits.output_bytes,
            max_total_cells: limits.total_cells,
            max_output_bytes: limits.output_bytes,
        }
    }

    /// Remaining cell budget across the document.
    pub(super) const fn remaining_cells(&self) -> usize {
        self.remaining_cells
    }

    /// Remaining output byte budget across the document.
    pub(super) const fn remaining_output_bytes(&self) -> usize {
        self.remaining_output_bytes
    }

    /// Charges `count` materialized cells against `total_cells`.
    pub(super) fn charge_cells(&mut self, count: usize) -> Result<(), ConvertError> {
        if count > self.remaining_cells {
            return Err(limit_exceeded_error(format!(
                "document materialized cell count exceeded limit ({})",
                self.max_total_cells
            )));
        }
        self.remaining_cells -= count;
        Ok(())
    }

    /// Charges `bytes` of rendered text/Markdown against `output_bytes`.
    pub(super) fn charge_output(&mut self, bytes: usize) -> Result<(), ConvertError> {
        if bytes > self.remaining_output_bytes {
            return Err(limit_exceeded_error(format!(
                "extracted document text exceeded output limit ({} bytes)",
                self.max_output_bytes
            )));
        }
        self.remaining_output_bytes -= bytes;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
struct GridBounds {
    min_row: u64,
    max_row: u64,
    min_col: u64,
    max_col: u64,
}

impl GridBounds {
    const fn single(row: u64, col: u64) -> Self {
        Self {
            min_row: row,
            max_row: row,
            min_col: col,
            max_col: col,
        }
    }

    const fn expanded(self, row: u64, col: u64) -> Self {
        Self {
            min_row: if row < self.min_row {
                row
            } else {
                self.min_row
            },
            max_row: if row > self.max_row {
                row
            } else {
                self.max_row
            },
            min_col: if col < self.min_col {
                col
            } else {
                self.min_col
            },
            max_col: if col > self.max_col {
                col
            } else {
                self.max_col
            },
        }
    }

    fn checked_dimensions(
        self,
        limits: SheetLimits,
    ) -> Result<(usize, usize, usize), ConvertError> {
        let row_span_u64 = self
            .max_row
            .checked_sub(self.min_row)
            .and_then(|d| d.checked_add(1))
            .ok_or_else(|| {
                limit_exceeded_error("sparse sheet row span overflowed bounds".to_owned())
            })?;
        let col_span_u64 = self
            .max_col
            .checked_sub(self.min_col)
            .and_then(|d| d.checked_add(1))
            .ok_or_else(|| {
                limit_exceeded_error("sparse sheet column span overflowed bounds".to_owned())
            })?;

        let row_span = usize::try_from(row_span_u64).map_err(|_| {
            limit_exceeded_error(format!(
                "sparse sheet row span ({row_span_u64}) exceeded limit ({})",
                limits.rows_per_sheet
            ))
        })?;
        let col_span = usize::try_from(col_span_u64).map_err(|_| {
            limit_exceeded_error(format!(
                "sparse sheet column span ({col_span_u64}) exceeded limit ({})",
                limits.cols_per_sheet
            ))
        })?;

        let area = row_span.checked_mul(col_span).ok_or_else(|| {
            limit_exceeded_error(format!(
                "sparse sheet implied area ({row_span}x{col_span}) overflowed limit ({})",
                limits.implied_area
            ))
        })?;

        if area > limits.implied_area {
            return Err(limit_exceeded_error(format!(
                "sparse sheet implied area ({row_span}x{col_span} = {area} cells) exceeded limit ({})",
                limits.implied_area
            )));
        }
        if row_span > limits.rows_per_sheet {
            return Err(limit_exceeded_error(format!(
                "sparse sheet row span ({row_span}) exceeded limit ({})",
                limits.rows_per_sheet
            )));
        }
        if col_span > limits.cols_per_sheet {
            return Err(limit_exceeded_error(format!(
                "sparse sheet column span ({col_span}) exceeded limit ({})",
                limits.cols_per_sheet
            )));
        }
        Ok((row_span, col_span, area))
    }
}

/// Sparse worksheet grid that validates implied-area, cell-count, and
/// accumulated cell-text byte bounds on every insertion and BEFORE dense
/// allocation.
#[derive(Default)]
pub(super) struct SparseGrid {
    cells: BTreeMap<(u64, u64), String>,
    bounds: Option<GridBounds>,
    cell_bytes: usize,
}

impl SparseGrid {
    /// Total UTF-8 bytes currently retained across populated cells in this grid.
    pub(super) const fn cell_bytes(&self) -> usize {
        self.cell_bytes
    }

    /// Records a populated cell value at 0-based `(row, col)`.
    pub(super) fn insert(
        &mut self,
        row: u64,
        col: u64,
        value: String,
        limits: SheetLimits,
        output: &OutputBudget,
    ) -> Result<(), ConvertError> {
        if value.is_empty() {
            return Ok(());
        }
        let next_bounds = match self.bounds {
            Some(bounds) => bounds.expanded(row, col),
            None => GridBounds::single(row, col),
        };
        let _ = next_bounds.checked_dimensions(limits)?;
        let prev_len = self.cells.get(&(row, col)).map_or(0, String::len);
        let max_cells = output.remaining_cells().min(limits.total_cells);
        if prev_len == 0 && self.cells.len() >= max_cells {
            return Err(limit_exceeded_error(format!(
                "populated cell count exceeded document limit ({})",
                limits.total_cells
            )));
        }
        let next_cell_bytes = self
            .cell_bytes
            .saturating_sub(prev_len)
            .checked_add(value.len())
            .ok_or_else(|| {
                limit_exceeded_error(format!(
                    "worksheet cell text bytes overflowed output limit ({} bytes)",
                    limits.output_bytes
                ))
            })?;
        let max_bytes = output.remaining_output_bytes().min(limits.output_bytes);
        if next_cell_bytes > max_bytes {
            return Err(limit_exceeded_error(format!(
                "worksheet cell text ({next_cell_bytes} bytes) exceeded output limit ({} bytes)",
                limits.output_bytes
            )));
        }
        self.bounds = Some(next_bounds);
        self.cell_bytes = next_cell_bytes;
        self.cells.insert((row, col), value);
        Ok(())
    }

    /// Materializes this sparse grid into a rectangular [`Table`], enforcing
    /// implied-area and aggregate cell-count limits BEFORE allocating rows.
    pub(super) fn materialize(
        self,
        caption: Option<String>,
        declared_header_rows: usize,
        limits: SheetLimits,
        output: &mut OutputBudget,
    ) -> Result<Option<Table>, ConvertError> {
        let Some(bounds) = self.bounds else {
            return Ok(None);
        };
        let (row_span, col_span, area) = bounds.checked_dimensions(limits)?;
        output.charge_cells(area)?;

        let mut rows = vec![vec![String::new(); col_span]; row_span];
        for ((row, col), value) in self.cells {
            let r_idx = usize::try_from(row - bounds.min_row).unwrap_or(0);
            let c_idx = usize::try_from(col - bounds.min_col).unwrap_or(0);
            if let Some(target_row) = rows.get_mut(r_idx)
                && let Some(cell) = target_row.get_mut(c_idx)
            {
                *cell = value;
            }
        }

        let header_count = if declared_header_rows > 0 {
            declared_header_rows.min(rows.len())
        } else {
            usize::from(!rows.is_empty())
        };
        let body_rows = rows.split_off(header_count);

        Ok(Some(Table {
            caption,
            header_rows: rows,
            body_rows,
        }))
    }
}

/// Materializes a worksheet [`SparseGrid`] into a rendered [`RawSection`] (or
/// [`RawSection::blank`] when empty) while charging `output`.
pub(super) fn materialize_sheet_section(
    index: u32,
    title: String,
    grid: SparseGrid,
    declared_header_rows: usize,
    limits: SheetLimits,
    output: &mut OutputBudget,
) -> Result<RawSection, ConvertError> {
    let Some(table) =
        grid.materialize(Some(title.clone()), declared_header_rows, limits, output)?
    else {
        return Ok(RawSection::blank(index, title));
    };

    let items = vec![SectionItem::Table(table.clone())];
    let (plain_text, markdown) = render_section_items(Some(&title), &items, output)?;

    Ok(RawSection {
        index,
        title: title.clone(),
        headings: vec![title],
        paragraphs: Vec::new(),
        tables: vec![table],
        status: DocumentPageStatus::Text,
        omission_reason: None,
        omission_detail: None,
        text: Some(plain_text),
        markdown: Some(markdown),
    })
}

/// Normalizes a dense list of rows (for example from a presentation table) to a
/// uniform column width while preserving every empty cell, enforcing cell caps.
pub(super) fn build_dense_table(
    caption: Option<String>,
    mut rows: Vec<Vec<String>>,
    declared_header_rows: usize,
    limits: SheetLimits,
    output: &mut OutputBudget,
) -> Result<Option<Table>, ConvertError> {
    if rows.is_empty() {
        return Ok(None);
    }
    let col_count = rows.iter().map(Vec::len).max().unwrap_or(0);
    if col_count == 0 {
        return Ok(None);
    }
    if rows.len() > limits.rows_per_sheet || col_count > limits.cols_per_sheet {
        return Err(limit_exceeded_error(format!(
            "table dimensions ({}x{col_count}) exceeded limit ({}x{})",
            rows.len(),
            limits.rows_per_sheet,
            limits.cols_per_sheet
        )));
    }
    let area = rows
        .len()
        .checked_mul(col_count)
        .ok_or_else(|| limit_exceeded_error("table cell count overflowed bounds".to_owned()))?;
    if area > limits.implied_area {
        return Err(limit_exceeded_error(format!(
            "table area ({area} cells) exceeded sheet area limit ({})",
            limits.implied_area
        )));
    }
    output.charge_cells(area)?;

    for row in &mut rows {
        if row.len() < col_count {
            row.resize_with(col_count, String::new);
        }
    }

    let header_count = declared_header_rows.min(rows.len());
    let body_rows = rows.split_off(header_count);
    Ok(Some(Table {
        caption,
        header_rows: rows,
        body_rows,
    }))
}

/// Renders one [`Table`] as a GFM Markdown pipe table, escaping pipes and
/// keeping empty cells intact.
pub(super) fn render_table_markdown(table: &Table) -> String {
    let col_count = table
        .header_rows
        .iter()
        .chain(&table.body_rows)
        .map(Vec::len)
        .max()
        .unwrap_or(0);
    if col_count == 0 {
        return String::new();
    }

    let mut all_rows: Vec<&[String]> =
        Vec::with_capacity(table.header_rows.len() + table.body_rows.len());
    for row in &table.header_rows {
        all_rows.push(row.as_slice());
    }
    for row in &table.body_rows {
        all_rows.push(row.as_slice());
    }
    let Some((first_row, rest_rows)) = all_rows.split_first() else {
        return String::new();
    };

    let mut out = String::new();
    write_markdown_row(&mut out, first_row, col_count);
    out.push('\n');
    out.push('|');
    for _ in 0..col_count {
        out.push_str(" --- |");
    }
    for row in rest_rows {
        out.push('\n');
        write_markdown_row(&mut out, row, col_count);
    }
    out
}

fn write_markdown_row(out: &mut String, row: &[String], col_count: usize) {
    out.push('|');
    for col in 0..col_count {
        out.push(' ');
        if let Some(cell) = row.get(col) {
            write_escaped_md_cell(out, cell);
        }
        out.push_str(" |");
    }
}

fn write_escaped_md_cell(out: &mut String, cell: &str) {
    let mut prev_space = false;
    let trimmed = cell.trim();
    for ch in trimmed.chars() {
        match ch {
            '|' => {
                out.push_str("\\|");
                prev_space = false;
            }
            '\r' | '\n' | '\t' => {
                if !prev_space {
                    out.push(' ');
                    prev_space = true;
                }
            }
            c => {
                out.push(c);
                prev_space = c == ' ';
            }
        }
    }
}

/// Renders one [`Table`] as plain text with `\t`-separated cells so empty
/// cells remain distinguishable from adjacent populated values.
pub(super) fn render_table_text(table: &Table) -> String {
    let mut lines = Vec::with_capacity(table.header_rows.len() + table.body_rows.len());
    for row in table.header_rows.iter().chain(&table.body_rows) {
        let formatted: Vec<String> = row
            .iter()
            .map(|cell| cell.replace(['\r', '\n', '\t'], " ").trim().to_owned())
            .collect();
        lines.push(formatted.join("\t"));
    }
    lines.join("\n")
}

/// Ordered content items within one slide or sheet section.
#[derive(Clone, Debug)]
pub(super) enum SectionItem {
    /// A declared heading (slide title, subtitle, or `<text:h>`).
    Heading {
        /// Heading depth (`2` for section title, `3` for subtitle/subheading).
        level: u8,
        /// Heading text.
        text: String,
    },
    /// A body text paragraph.
    Paragraph(String),
    /// A structured table in exact document order.
    Table(Table),
    /// Speaker notes paragraphs attached to a slide.
    Notes(Vec<String>),
}

/// Renders ordered [`SectionItem`]s into `(plain_text, markdown)` while
/// charging `output` against `output_bytes`.
pub(super) fn render_section_items(
    section_heading: Option<&str>,
    items: &[SectionItem],
    output: &mut OutputBudget,
) -> Result<(String, String), ConvertError> {
    let mut text_blocks = Vec::new();
    let mut md_blocks = Vec::new();

    if let Some(title) = section_heading
        && !title.is_empty()
    {
        text_blocks.push(title.to_owned());
        md_blocks.push(format!("## {}", escape_md_heading(title)));
    }

    for item in items {
        match item {
            SectionItem::Heading { level, text } if !text.is_empty() => {
                text_blocks.push(text.clone());
                let hashes = match level {
                    1 => "#",
                    2 => "##",
                    3 => "###",
                    _ => "####",
                };
                md_blocks.push(format!("{hashes} {}", escape_md_heading(text)));
            }
            SectionItem::Paragraph(text) if !text.is_empty() => {
                text_blocks.push(text.clone());
                md_blocks.push(text.clone());
            }
            SectionItem::Table(table) => {
                let table_text = render_table_text(table);
                let table_md = render_table_markdown(table);
                if !table_text.is_empty() {
                    text_blocks.push(table_text);
                }
                if !table_md.is_empty() {
                    md_blocks.push(table_md);
                }
            }
            SectionItem::Notes(notes) if !notes.is_empty() => {
                let joined = notes.join("\n");
                text_blocks.push(format!("Notes:\n{joined}"));
                md_blocks.push(format!("### Notes\n\n{}", notes.join("\n\n")));
            }
            _ => {}
        }
    }

    let plain = text_blocks.join("\n\n");
    let markdown = md_blocks.join("\n\n");
    output.charge_output(plain.len().saturating_add(markdown.len()))?;
    Ok((plain, markdown))
}

fn escape_md_heading(text: &str) -> String {
    text.replace(['\r', '\n'], " ").trim().to_owned()
}

/// Formats an IEEE-754 floating-point cell value cleanly (integer values print
/// without trailing `.0`, `-0.0` normalizes to `"0"`).
pub(super) fn format_excel_number(value: f64) -> String {
    if !value.is_finite() {
        return String::new();
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "value is finite, has zero fractional part, and |value| < 2^53 (exact in i64)"
        )]
        let int_val = value as i64;
        return int_val.to_string();
    }
    value.to_string()
}
