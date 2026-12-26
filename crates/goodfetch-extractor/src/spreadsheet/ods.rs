//! Bounded offline `.ods` (`OpenDocument` Spreadsheet) parser over `zip` +
//! `quick-xml` (spec #4755, #4855).
//!
//! Reads `content.xml` and optional `meta.xml` under one shared
//! [`ExpansionBudget`], preserves sheet order, declared header rows, and empty
//! cells, and honors `table:number-columns-repeated` /
//! `table:number-rows-repeated` with strict implied-area and repeat-count caps
//! BEFORE allocating rows or cells. Never evaluates `table:formula`.

use quick_xml::events::{BytesStart, Event};

use super::table_render::{OutputBudget, SheetLimits, SparseGrid, materialize_sheet_section};
use super::{RawDocument, RawSection};
use crate::bounded_io::zip_xml::{
    BoundedZipPackage, XmlGuard, append_opendocument_spaces, append_xml_text_event, attr_local,
    next_xml_event, read_package_metadata, reject_opendocument_encryption, xml_reader,
};
use crate::bounded_io::{ExpansionBudget, limit_exceeded_error, unreadable_document_error};
use crate::convert_error::ConvertError;

/// Maximum `table:number-rows-repeated` / `table:number-columns-repeated`
/// skipped on an empty row/cell (matches Calc/Excel's 1,048,576-row ceiling so
/// real `LibreOffice` Calc trailing empty padding passes in `O(1)` while bogus
/// multi-million empty repeat bombs fail closed).
const MAX_EMPTY_REPEAT_SKIP: u64 = 1_048_576;

/// Parses an `.ods` workbook under one shared [`ExpansionBudget`].
pub(super) fn parse_ods(
    bytes: &[u8],
    budget: &mut ExpansionBudget,
    limits: SheetLimits,
    output: &mut OutputBudget,
) -> Result<RawDocument, ConvertError> {
    let mut package = BoundedZipPackage::open(bytes, budget)?;
    reject_opendocument_encryption(&mut package, budget, limits.xml_events, limits.xml_depth)?;

    let content_xml = package
        .read_xml_part("content.xml", budget)?
        .ok_or_else(|| {
            unreadable_document_error("ODS package is missing required `content.xml`".to_owned())
        })?;
    let metadata = read_package_metadata(
        &mut package,
        "meta.xml",
        budget,
        limits.xml_events,
        limits.xml_depth,
    )?;

    let sections = parse_ods_content(&content_xml, limits, output)?;
    if sections.is_empty() {
        return Err(unreadable_document_error(
            "ODS workbook contains no sheets".to_owned(),
        ));
    }

    Ok(RawDocument { sections, metadata })
}

struct ActiveSheet {
    name: String,
    grid: SparseGrid,
    row_cursor: u64,
    in_header_rows: bool,
    header_rows_closed: bool,
    declared_header_rows: usize,
}

struct ActiveRow {
    repeat: u64,
    col_cursor: u64,
    text_bytes: usize,
    populated_cells: Vec<(u64, u64, String)>,
}

struct ActiveCell {
    repeat: u64,
    fallback_value: Option<String>,
    paragraphs: Vec<String>,
    current_para: String,
    in_para: bool,
    annotation_depth: usize,
}

struct OdsParser<'a> {
    limits: SheetLimits,
    output: &'a mut OutputBudget,
    sections: Vec<RawSection>,
    active_sheet: Option<ActiveSheet>,
    nested_table_depth: usize,
    active_row: Option<ActiveRow>,
    active_cell: Option<ActiveCell>,
}

impl<'a> OdsParser<'a> {
    fn new(limits: SheetLimits, output: &'a mut OutputBudget) -> Self {
        Self {
            limits,
            output,
            sections: Vec::new(),
            active_sheet: None,
            nested_table_depth: 0,
            active_row: None,
            active_cell: None,
        }
    }

    fn on_start(&mut self, e: &BytesStart<'_>) -> Result<(), ConvertError> {
        match e.local_name().as_ref() {
            b"table" => self.start_table(e)?,
            b"table-header-rows" if self.active_sheet.is_some() && self.nested_table_depth == 0 => {
                if let Some(sheet) = self.active_sheet.as_mut() {
                    sheet.in_header_rows = true;
                }
            }
            b"table-row" if self.active_sheet.is_some() && self.nested_table_depth == 0 => {
                let repeat = parse_repeat_attr(e, b"number-rows-repeated")?;
                self.active_row = Some(ActiveRow {
                    repeat,
                    col_cursor: 0,
                    text_bytes: 0,
                    populated_cells: Vec::new(),
                });
            }
            b"table-cell" | b"covered-table-cell"
                if self.active_row.is_some() && self.nested_table_depth == 0 =>
            {
                let repeat = parse_repeat_attr(e, b"number-columns-repeated")?;
                let fallback_value = extract_ods_cell_value_attr(e)?;
                self.active_cell = Some(ActiveCell {
                    repeat,
                    fallback_value,
                    paragraphs: Vec::new(),
                    current_para: String::new(),
                    in_para: false,
                    annotation_depth: 0,
                });
            }
            b"annotation" => {
                if let Some(cell) = self.active_cell.as_mut() {
                    cell.annotation_depth = cell.annotation_depth.saturating_add(1);
                }
            }
            b"p" => {
                if let Some(cell) = self.active_cell.as_mut()
                    && cell.annotation_depth == 0
                {
                    cell.in_para = true;
                    cell.current_para.clear();
                }
            }
            b"s" | b"tab" | b"line-break" => self.on_inline_token(e)?,
            _ => {}
        }
        Ok(())
    }

    fn on_empty(&mut self, e: &BytesStart<'_>) -> Result<(), ConvertError> {
        match e.local_name().as_ref() {
            b"table" if self.active_sheet.is_none() => {
                if self.sections.len() >= self.limits.sheets_or_slides {
                    return Err(limit_exceeded_error(format!(
                        "ODS sheet count exceeded limit ({})",
                        self.limits.sheets_or_slides
                    )));
                }
                let index = u32::try_from(self.sections.len() + 1).unwrap_or(u32::MAX);
                let name = attr_local(e, b"name")?
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("Sheet{index}"));
                self.sections.push(RawSection::blank(index, name));
            }
            b"table-row" if self.active_sheet.is_some() && self.nested_table_depth == 0 => {
                let repeat = parse_repeat_attr(e, b"number-rows-repeated")?;
                if let Some(sheet) = self.active_sheet.as_mut() {
                    advance_empty_cursor(&mut sheet.row_cursor, repeat, "row")?;
                }
            }
            b"table-cell" | b"covered-table-cell"
                if self.active_row.is_some() && self.nested_table_depth == 0 =>
            {
                let repeat = parse_repeat_attr(e, b"number-columns-repeated")?;
                let value = extract_ods_cell_value_attr(e)?.unwrap_or_default();
                if let Some(row) = self.active_row.as_mut() {
                    record_ods_cell(row, repeat, value, self.limits, self.output)?;
                }
            }
            b"s" | b"tab" | b"line-break" => self.on_inline_token(e)?,
            _ => {}
        }
        Ok(())
    }

    fn on_end(&mut self, name: &[u8]) -> Result<(), ConvertError> {
        match name {
            b"table" => {
                if self.nested_table_depth > 0 {
                    self.nested_table_depth -= 1;
                } else if let Some(sheet) = self.active_sheet.take() {
                    let index = u32::try_from(self.sections.len() + 1).unwrap_or(u32::MAX);
                    self.sections
                        .push(finish_ods_sheet(index, sheet, self.limits, self.output)?);
                }
            }
            b"table-header-rows" if self.nested_table_depth == 0 => {
                if let Some(sheet) = self.active_sheet.as_mut() {
                    sheet.in_header_rows = false;
                }
            }
            b"table-row" if self.nested_table_depth == 0 => {
                if let (Some(sheet), Some(row)) =
                    (self.active_sheet.as_mut(), self.active_row.take())
                {
                    finish_ods_row(sheet, &row, self.limits, self.output)?;
                }
            }
            b"table-cell" | b"covered-table-cell" if self.nested_table_depth == 0 => {
                if let (Some(row), Some(cell)) = (self.active_row.as_mut(), self.active_cell.take())
                {
                    let text = if cell.paragraphs.is_empty() {
                        cell.fallback_value.unwrap_or_default()
                    } else {
                        cell.paragraphs.join("\n")
                    };
                    record_ods_cell(row, cell.repeat, text, self.limits, self.output)?;
                }
            }
            b"annotation" => {
                if let Some(cell) = self.active_cell.as_mut() {
                    cell.annotation_depth = cell.annotation_depth.saturating_sub(1);
                }
            }
            b"p" => {
                if let Some(cell) = self.active_cell.as_mut()
                    && cell.in_para
                    && cell.annotation_depth == 0
                {
                    cell.paragraphs.push(std::mem::take(&mut cell.current_para));
                    cell.in_para = false;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn start_table(&mut self, e: &BytesStart<'_>) -> Result<(), ConvertError> {
        if self.active_sheet.is_some() {
            self.nested_table_depth = self.nested_table_depth.saturating_add(1);
            return Ok(());
        }
        if self.sections.len() >= self.limits.sheets_or_slides {
            return Err(limit_exceeded_error(format!(
                "ODS sheet count exceeded limit ({})",
                self.limits.sheets_or_slides
            )));
        }
        let name = attr_local(e, b"name")?
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Sheet{}", self.sections.len() + 1));
        self.active_sheet = Some(ActiveSheet {
            name,
            grid: SparseGrid::default(),
            row_cursor: 0,
            in_header_rows: false,
            header_rows_closed: false,
            declared_header_rows: 0,
        });
        Ok(())
    }

    fn on_inline_token(&mut self, e: &BytesStart<'_>) -> Result<(), ConvertError> {
        let Some(cell) = self.active_cell.as_mut() else {
            return Ok(());
        };
        if !cell.in_para || cell.annotation_depth > 0 {
            return Ok(());
        }
        match e.local_name().as_ref() {
            b"s" => append_opendocument_spaces(e, &mut cell.current_para)?,
            b"tab" => cell.current_para.push('\t'),
            b"line-break" => cell.current_para.push('\n'),
            _ => {}
        }
        Ok(())
    }
}

fn parse_ods_content(
    xml: &str,
    limits: SheetLimits,
    output: &mut OutputBudget,
) -> Result<Vec<RawSection>, ConvertError> {
    let mut reader = xml_reader(xml);
    let mut guard = XmlGuard::new(limits.xml_events, limits.xml_depth);
    let mut parser = OdsParser::new(limits, output);

    loop {
        let event = next_xml_event(&mut reader, &mut guard)?;
        match &event {
            Event::Start(e) => parser.on_start(e)?,
            Event::Empty(e) => parser.on_empty(e)?,
            Event::End(e) => parser.on_end(e.local_name().as_ref())?,
            Event::Eof => break,
            _ => {
                if let Some(cell) = parser.active_cell.as_mut()
                    && cell.in_para
                    && cell.annotation_depth == 0
                {
                    let _ = append_xml_text_event(&event, &mut cell.current_para)?;
                }
            }
        }
    }

    Ok(parser.sections)
}

fn parse_repeat_attr(e: &BytesStart<'_>, local: &[u8]) -> Result<u64, ConvertError> {
    let Some(raw) = attr_local(e, local)? else {
        return Ok(1);
    };
    let trimmed = raw.trim();
    let count: u64 = trimmed.parse().map_err(|_| {
        unreadable_document_error(format!(
            "ODS repeat attribute `{trimmed}` is not a valid non-negative integer"
        ))
    })?;
    if count == 0 {
        return Err(unreadable_document_error(
            "ODS repeat attribute must be >= 1".to_owned(),
        ));
    }
    if count > MAX_EMPTY_REPEAT_SKIP {
        return Err(limit_exceeded_error(format!(
            "ODS repeat count ({count}) exceeded maximum allowed repeat ({MAX_EMPTY_REPEAT_SKIP})"
        )));
    }
    Ok(count)
}

fn advance_empty_cursor(cursor: &mut u64, delta: u64, axis: &str) -> Result<(), ConvertError> {
    *cursor = cursor
        .checked_add(delta)
        .ok_or_else(|| limit_exceeded_error(format!("ODS {axis} cursor overflowed bounds")))?;
    Ok(())
}

fn record_ods_cell(
    row: &mut ActiveRow,
    repeat: u64,
    value: String,
    limits: SheetLimits,
    output: &OutputBudget,
) -> Result<(), ConvertError> {
    if !value.is_empty() {
        let max_cols = u64::try_from(limits.cols_per_sheet).unwrap_or(u64::MAX);
        if repeat > max_cols {
            return Err(limit_exceeded_error(format!(
                "ODS non-empty cell column repeat ({repeat}) exceeded column limit ({})",
                limits.cols_per_sheet
            )));
        }
        let first_col = row
            .populated_cells
            .first()
            .map_or(row.col_cursor, |&(col, _, _)| col);
        let end_col = row.col_cursor.checked_add(repeat).ok_or_else(|| {
            limit_exceeded_error("ODS column cursor overflowed bounds".to_owned())
        })?;
        let col_span = end_col.saturating_sub(first_col);
        if col_span > max_cols || row.populated_cells.len() >= limits.cols_per_sheet {
            return Err(limit_exceeded_error(format!(
                "ODS row column span ({col_span}) exceeded column limit ({})",
                limits.cols_per_sheet
            )));
        }
        let rep_usize = usize::try_from(repeat).map_err(|_| {
            limit_exceeded_error("ODS non-empty cell column repeat overflowed bounds".to_owned())
        })?;
        let cell_bytes = rep_usize.checked_mul(value.len()).ok_or_else(|| {
            limit_exceeded_error("ODS cell repeated text byte count overflowed".to_owned())
        })?;
        let next_row_bytes = row
            .text_bytes
            .checked_add(cell_bytes)
            .ok_or_else(|| limit_exceeded_error("ODS row text byte count overflowed".to_owned()))?;
        let max_bytes = output.remaining_output_bytes().min(limits.output_bytes);
        if next_row_bytes > max_bytes {
            return Err(limit_exceeded_error(format!(
                "ODS row text ({next_row_bytes} bytes) exceeded output limit ({} bytes)",
                limits.output_bytes
            )));
        }
        row.text_bytes = next_row_bytes;
        row.populated_cells.push((row.col_cursor, repeat, value));
    }
    advance_empty_cursor(&mut row.col_cursor, repeat, "column")
}

fn finish_ods_row(
    sheet: &mut ActiveSheet,
    row: &ActiveRow,
    limits: SheetLimits,
    output: &OutputBudget,
) -> Result<(), ConvertError> {
    if row.populated_cells.is_empty() {
        return advance_empty_cursor(&mut sheet.row_cursor, row.repeat, "row");
    }

    let max_rows = u64::try_from(limits.rows_per_sheet).unwrap_or(u64::MAX);
    if row.repeat > max_rows {
        return Err(limit_exceeded_error(format!(
            "ODS non-empty row repeat ({}) exceeded row limit ({})",
            row.repeat, limits.rows_per_sheet
        )));
    }

    let cells_per_row: u64 = row
        .populated_cells
        .iter()
        .try_fold(0_u64, |acc, &(_, col_rep, _)| acc.checked_add(col_rep))
        .ok_or_else(|| limit_exceeded_error("ODS row cell count overflowed".to_owned()))?;
    let total_new = row
        .repeat
        .checked_mul(cells_per_row)
        .ok_or_else(|| limit_exceeded_error("ODS repeated row area overflowed".to_owned()))?;
    let max_area =
        u64::try_from(limits.implied_area.min(output.remaining_cells())).unwrap_or(u64::MAX);
    if total_new > max_area {
        return Err(limit_exceeded_error(format!(
            "ODS repeated row cell count ({total_new}) exceeded sheet area limit ({})",
            limits.implied_area
        )));
    }

    let row_repeat = usize::try_from(row.repeat).map_err(|_| {
        limit_exceeded_error(format!(
            "ODS non-empty row repeat ({}) exceeded row limit ({})",
            row.repeat, limits.rows_per_sheet
        ))
    })?;
    let added_bytes = row_repeat.checked_mul(row.text_bytes).ok_or_else(|| {
        limit_exceeded_error("ODS repeated row text byte count overflowed".to_owned())
    })?;
    let next_bytes = sheet
        .grid
        .cell_bytes()
        .checked_add(added_bytes)
        .ok_or_else(|| {
            limit_exceeded_error("ODS worksheet text byte count overflowed".to_owned())
        })?;
    let max_bytes = output.remaining_output_bytes().min(limits.output_bytes);
    if next_bytes > max_bytes {
        return Err(limit_exceeded_error(format!(
            "ODS repeated row text ({next_bytes} bytes) exceeded output limit ({} bytes)",
            limits.output_bytes
        )));
    }

    for dr in 0..row.repeat {
        let target_row = sheet
            .row_cursor
            .checked_add(dr)
            .ok_or_else(|| limit_exceeded_error("ODS row index overflowed".to_owned()))?;
        for (start_col, col_rep, text) in &row.populated_cells {
            for dc in 0..*col_rep {
                let target_col = start_col.checked_add(dc).ok_or_else(|| {
                    limit_exceeded_error("ODS column index overflowed".to_owned())
                })?;
                sheet
                    .grid
                    .insert(target_row, target_col, text.clone(), limits, output)?;
            }
        }
    }

    if sheet.in_header_rows && !sheet.header_rows_closed {
        let added = usize::try_from(row.repeat).unwrap_or(usize::MAX);
        sheet.declared_header_rows = sheet.declared_header_rows.saturating_add(added);
    } else {
        sheet.header_rows_closed = true;
    }

    advance_empty_cursor(&mut sheet.row_cursor, row.repeat, "row")
}

fn finish_ods_sheet(
    index: u32,
    sheet: ActiveSheet,
    limits: SheetLimits,
    output: &mut OutputBudget,
) -> Result<RawSection, ConvertError> {
    materialize_sheet_section(
        index,
        sheet.name,
        sheet.grid,
        sheet.declared_header_rows,
        limits,
        output,
    )
}

fn extract_ods_cell_value_attr(e: &BytesStart<'_>) -> Result<Option<String>, ConvertError> {
    if let Some(val) = attr_local(e, b"value")?
        && !val.is_empty()
    {
        return Ok(Some(val));
    }
    if let Some(val) = attr_local(e, b"boolean-value")?
        && !val.is_empty()
    {
        return Ok(Some(val.to_ascii_uppercase()));
    }
    if let Some(val) = attr_local(e, b"date-value")?
        && !val.is_empty()
    {
        return Ok(Some(val));
    }
    if let Some(val) = attr_local(e, b"time-value")?
        && !val.is_empty()
    {
        return Ok(Some(val));
    }
    if let Some(val) = attr_local(e, b"string-value")?
        && !val.is_empty()
    {
        return Ok(Some(val));
    }
    Ok(None)
}
