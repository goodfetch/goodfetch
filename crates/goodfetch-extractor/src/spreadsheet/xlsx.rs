//! Bounded offline `.xlsx` (OOXML `SpreadsheetML`) parser over `zip` +
//! `quick-xml` (spec #4755, #4855).
//!
//! Preserves declared workbook sheet order, empty cells inside each sheet's
//! bounding box, shared and inline strings, and cached formula display values.
//! Never evaluates formulas, macros, or external connections, and refuses
//! sparse sheets whose implied area exceeds [`SheetLimits`] BEFORE any dense
//! row/cell allocation.

use std::collections::BTreeMap;

use goodfetch_protocol::convert::DocumentPageStatus;
use goodfetch_protocol::page::Metadata;
use quick_xml::events::{BytesStart, Event};

use super::table_render::{
    OutputBudget, SectionItem, SheetLimits, SparseGrid, render_section_items,
};
use super::zip_xml::{
    BoundedZipPackage, OoxmlRel, XmlGuard, append_xml_text_event, attr_exact, attr_local,
    next_xml_event, parse_ooxml_relationships, read_package_metadata, xml_reader,
};
use super::{RawDocument, RawSection};
use crate::bounded_io::{ExpansionBudget, limit_exceeded_error, unreadable_document_error};
use crate::convert_error::ConvertError;

struct DeclaredSheet {
    name: String,
    rel_id: String,
}

/// Parses an `.xlsx` workbook under one shared [`ExpansionBudget`].
pub(super) fn parse_xlsx(
    bytes: &[u8],
    budget: &mut ExpansionBudget,
    limits: SheetLimits,
    output: &mut OutputBudget,
) -> Result<RawDocument, ConvertError> {
    let mut package = BoundedZipPackage::open(bytes, budget)?;

    let workbook_xml = package
        .read_xml_part("xl/workbook.xml", budget)?
        .ok_or_else(|| {
            unreadable_document_error(
                "XLSX package is missing required `xl/workbook.xml`".to_owned(),
            )
        })?;
    let sheets = parse_workbook_sheets(&workbook_xml, limits)?;
    if sheets.is_empty() {
        return Err(unreadable_document_error(
            "XLSX workbook declares no sheets".to_owned(),
        ));
    }

    let rels_xml = package
        .read_xml_part("xl/_rels/workbook.xml.rels", budget)?
        .ok_or_else(|| {
            unreadable_document_error(
                "XLSX package is missing required `xl/_rels/workbook.xml.rels`".to_owned(),
            )
        })?;
    let rels: BTreeMap<String, OoxmlRel> = parse_ooxml_relationships(
        &rels_xml,
        "xl/workbook.xml",
        limits.xml_events,
        limits.xml_depth,
    )?
    .into_iter()
    .map(|rel| (rel.id.clone(), rel))
    .collect();

    let shared_strings = match package.read_xml_part("xl/sharedStrings.xml", budget)? {
        Some(xml) => parse_shared_strings(&xml, limits)?,
        None => Vec::new(),
    };

    let metadata: Metadata = read_package_metadata(
        &mut package,
        "docProps/core.xml",
        budget,
        limits.xml_events,
        limits.xml_depth,
    )?;

    let mut sections = Vec::with_capacity(sheets.len());
    for (idx, sheet) in sheets.into_iter().enumerate() {
        let index = u32::try_from(idx + 1).unwrap_or(u32::MAX);
        let section = parse_one_xlsx_sheet(
            index,
            sheet,
            &rels,
            &shared_strings,
            &mut package,
            budget,
            limits,
            output,
        )?;
        sections.push(section);
    }

    Ok(RawDocument { sections, metadata })
}

#[expect(
    clippy::too_many_arguments,
    reason = "sheet parsing threads shared package, budgets, and lookup tables without tuple packing"
)]
fn parse_one_xlsx_sheet(
    index: u32,
    sheet: DeclaredSheet,
    rels: &BTreeMap<String, OoxmlRel>,
    shared_strings: &[String],
    package: &mut BoundedZipPackage<'_>,
    budget: &mut ExpansionBudget,
    limits: SheetLimits,
    output: &mut OutputBudget,
) -> Result<RawSection, ConvertError> {
    let Some(rel) = rels.get(&sheet.rel_id) else {
        return Ok(RawSection::unreadable(
            index,
            sheet.name,
            format!(
                "worksheet relationship `{}` is missing or external",
                sheet.rel_id
            ),
        ));
    };

    let rel_type_lower = rel.rel_type.to_ascii_lowercase();
    if rel_type_lower.contains("macrosheet") || rel_type_lower.contains("dialogsheet") {
        return Ok(RawSection::unreadable(
            index,
            sheet.name,
            "macro and dialog sheets are unsupported and never executed".to_owned(),
        ));
    }

    let Some(sheet_xml) = package.read_xml_part(&rel.target, budget)? else {
        return Ok(RawSection::unreadable(
            index,
            sheet.name,
            format!("worksheet part `{}` is missing from package", rel.target),
        ));
    };

    let grid = parse_worksheet_grid(&sheet_xml, shared_strings, limits)?;
    let Some(table) = grid.materialize(Some(sheet.name.clone()), 0, limits, output)? else {
        return Ok(RawSection::blank(index, sheet.name));
    };

    let items = vec![SectionItem::Table(table.clone())];
    let (plain_text, markdown) = render_section_items(Some(&sheet.name), &items, output)?;

    Ok(RawSection {
        index,
        title: sheet.name.clone(),
        headings: vec![sheet.name],
        paragraphs: Vec::new(),
        tables: vec![table],
        status: DocumentPageStatus::Text,
        omission_reason: None,
        omission_detail: None,
        text: Some(plain_text),
        markdown: Some(markdown),
    })
}

fn parse_workbook_sheets(
    xml: &str,
    limits: SheetLimits,
) -> Result<Vec<DeclaredSheet>, ConvertError> {
    let mut reader = xml_reader(xml);
    let mut guard = XmlGuard::new(limits.xml_events, limits.xml_depth);
    let mut sheets = Vec::new();

    loop {
        match next_xml_event(&mut reader, &mut guard)? {
            Event::Start(ref e) | Event::Empty(ref e) if e.local_name().as_ref() == b"sheet" => {
                if sheets.len() >= limits.sheets_or_slides {
                    return Err(limit_exceeded_error(format!(
                        "XLSX workbook sheet count exceeded limit ({})",
                        limits.sheets_or_slides
                    )));
                }
                let name = attr_local(e, b"name")?
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("Sheet{}", sheets.len() + 1));
                let rel_id = attr_exact(e, b"r:id")?
                    .or(attr_local(e, b"id")?)
                    .unwrap_or_default();
                sheets.push(DeclaredSheet { name, rel_id });
            }
            Event::Eof => break,
            _ => {}
        }
    }

    Ok(sheets)
}

fn parse_shared_strings(xml: &str, limits: SheetLimits) -> Result<Vec<String>, ConvertError> {
    let mut reader = xml_reader(xml);
    let mut guard = XmlGuard::new(limits.xml_events, limits.xml_depth);
    let mut strings = Vec::new();
    let mut in_si = false;
    let mut in_t = false;
    let mut rph_depth: usize = 0;
    let mut current = String::new();

    loop {
        let event = next_xml_event(&mut reader, &mut guard)?;
        match &event {
            Event::Start(e) => match e.local_name().as_ref() {
                b"si" => {
                    if strings.len() >= limits.shared_strings {
                        return Err(limit_exceeded_error(format!(
                            "XLSX shared string count exceeded limit ({})",
                            limits.shared_strings
                        )));
                    }
                    in_si = true;
                    current.clear();
                }
                b"rPh" if in_si => rph_depth = rph_depth.saturating_add(1),
                b"t" if in_si && rph_depth == 0 => in_t = true,
                _ => {}
            },
            Event::Empty(e) if e.local_name().as_ref() == b"si" => {
                if strings.len() >= limits.shared_strings {
                    return Err(limit_exceeded_error(format!(
                        "XLSX shared string count exceeded limit ({})",
                        limits.shared_strings
                    )));
                }
                strings.push(String::new());
            }
            Event::End(e) => match e.local_name().as_ref() {
                b"si" => {
                    if in_si {
                        strings.push(std::mem::take(&mut current));
                        in_si = false;
                    }
                    in_t = false;
                    rph_depth = 0;
                }
                b"rPh" => rph_depth = rph_depth.saturating_sub(1),
                b"t" => in_t = false,
                _ => {}
            },
            Event::Eof => break,
            _ if in_si && in_t && rph_depth == 0 => {
                let _ = append_xml_text_event(&event, &mut current)?;
            }
            _ => {}
        }
    }

    Ok(strings)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CellKind {
    Number,
    SharedString,
    InlineString,
    Bool,
    FormulaString,
    Error,
}

impl CellKind {
    fn from_attr(attr: Option<&str>) -> Self {
        match attr {
            Some("s") => Self::SharedString,
            Some("inlineStr") => Self::InlineString,
            Some("b") => Self::Bool,
            Some("str") => Self::FormulaString,
            Some("e") => Self::Error,
            _ => Self::Number,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CellElementState {
    Idle,
    Value,
    Formula,
    InlineString { in_t: bool, rph_depth: usize },
}

struct ActiveCell {
    row: u64,
    col: u64,
    kind: CellKind,
    value_buf: String,
    inline_buf: String,
    state: CellElementState,
}

struct WorksheetParser<'a> {
    shared_strings: &'a [String],
    limits: SheetLimits,
    grid: SparseGrid,
    in_sheet_data: bool,
    next_row: u64,
    current_row: u64,
    next_col: u64,
    active_cell: Option<ActiveCell>,
}

impl<'a> WorksheetParser<'a> {
    fn new(shared_strings: &'a [String], limits: SheetLimits) -> Self {
        Self {
            shared_strings,
            limits,
            grid: SparseGrid::default(),
            in_sheet_data: false,
            next_row: 0,
            current_row: 0,
            next_col: 0,
            active_cell: None,
        }
    }

    fn on_start(&mut self, e: &BytesStart<'_>) -> Result<(), ConvertError> {
        match e.local_name().as_ref() {
            b"sheetData" => self.in_sheet_data = true,
            b"row" if self.in_sheet_data => self.begin_row(e)?,
            b"c" if self.in_sheet_data => {
                let (row, col) = self.cell_coords(e)?;
                let kind = CellKind::from_attr(attr_local(e, b"t")?.as_deref());
                self.active_cell = Some(ActiveCell {
                    row,
                    col,
                    kind,
                    value_buf: String::new(),
                    inline_buf: String::new(),
                    state: CellElementState::Idle,
                });
            }
            b"v" => {
                if let Some(cell) = self.active_cell.as_mut()
                    && cell.state == CellElementState::Idle
                {
                    cell.state = CellElementState::Value;
                }
            }
            b"f" => {
                if let Some(cell) = self.active_cell.as_mut() {
                    cell.state = CellElementState::Formula;
                }
            }
            b"is" => {
                if let Some(cell) = self.active_cell.as_mut() {
                    cell.state = CellElementState::InlineString {
                        in_t: false,
                        rph_depth: 0,
                    };
                }
            }
            b"rPh" => {
                if let Some(cell) = self.active_cell.as_mut()
                    && let CellElementState::InlineString { rph_depth, .. } = &mut cell.state
                {
                    *rph_depth = rph_depth.saturating_add(1);
                }
            }
            b"t" => {
                if let Some(cell) = self.active_cell.as_mut()
                    && let CellElementState::InlineString { in_t, rph_depth } = &mut cell.state
                    && *rph_depth == 0
                {
                    *in_t = true;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn on_empty(&mut self, e: &BytesStart<'_>) -> Result<(), ConvertError> {
        match e.local_name().as_ref() {
            b"row" if self.in_sheet_data => self.begin_row(e)?,
            b"c" if self.in_sheet_data => {
                let _ = self.cell_coords(e)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn on_end(&mut self, name: &[u8]) -> Result<(), ConvertError> {
        match name {
            b"sheetData" => self.in_sheet_data = false,
            b"v" | b"f" | b"is" => {
                if let Some(cell) = self.active_cell.as_mut() {
                    cell.state = CellElementState::Idle;
                }
            }
            b"rPh" => {
                if let Some(cell) = self.active_cell.as_mut()
                    && let CellElementState::InlineString { rph_depth, .. } = &mut cell.state
                {
                    *rph_depth = rph_depth.saturating_sub(1);
                }
            }
            b"t" => {
                if let Some(cell) = self.active_cell.as_mut()
                    && let CellElementState::InlineString { in_t, .. } = &mut cell.state
                {
                    *in_t = false;
                }
            }
            b"c" => {
                if let Some(cell) = self.active_cell.take() {
                    let resolved = resolve_cell_value(&cell, self.shared_strings)?;
                    self.grid
                        .insert(cell.row, cell.col, resolved, self.limits)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn on_text(&mut self, event: &Event<'_>) -> Result<(), ConvertError> {
        let Some(cell) = self.active_cell.as_mut() else {
            return Ok(());
        };
        match cell.state {
            CellElementState::Value => {
                let _ = append_xml_text_event(event, &mut cell.value_buf)?;
            }
            CellElementState::InlineString {
                in_t: true,
                rph_depth: 0,
            } => {
                let _ = append_xml_text_event(event, &mut cell.inline_buf)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn begin_row(&mut self, e: &BytesStart<'_>) -> Result<(), ConvertError> {
        self.current_row = match attr_local(e, b"r")? {
            Some(raw) => parse_one_based_index(&raw)?,
            None => self.next_row,
        };
        self.next_row = self.current_row.saturating_add(1);
        self.next_col = 0;
        Ok(())
    }

    fn cell_coords(&mut self, e: &BytesStart<'_>) -> Result<(u64, u64), ConvertError> {
        let coords = match attr_local(e, b"r")? {
            Some(cell_ref) if !cell_ref.is_empty() => parse_a1_ref(&cell_ref)?,
            _ => (self.current_row, self.next_col),
        };
        self.next_col = coords.1.saturating_add(1);
        Ok(coords)
    }
}

fn parse_worksheet_grid(
    xml: &str,
    shared_strings: &[String],
    limits: SheetLimits,
) -> Result<SparseGrid, ConvertError> {
    let mut reader = xml_reader(xml);
    let mut guard = XmlGuard::new(limits.xml_events, limits.xml_depth);
    let mut parser = WorksheetParser::new(shared_strings, limits);

    loop {
        let event = next_xml_event(&mut reader, &mut guard)?;
        match &event {
            Event::Start(e) => parser.on_start(e)?,
            Event::Empty(e) => parser.on_empty(e)?,
            Event::End(e) => parser.on_end(e.local_name().as_ref())?,
            Event::Eof => break,
            _ => parser.on_text(&event)?,
        }
    }

    Ok(parser.grid)
}

fn resolve_cell_value(
    cell: &ActiveCell,
    shared_strings: &[String],
) -> Result<String, ConvertError> {
    match cell.kind {
        CellKind::SharedString => {
            let trimmed = cell.value_buf.trim();
            if trimmed.is_empty() {
                return Ok(String::new());
            }
            let idx: usize = trimmed.parse().map_err(|_| {
                unreadable_document_error(format!(
                    "XLSX shared string index `{trimmed}` is not a valid integer"
                ))
            })?;
            shared_strings.get(idx).cloned().ok_or_else(|| {
                unreadable_document_error(format!(
                    "XLSX shared string index {idx} is out of bounds (table length {})",
                    shared_strings.len()
                ))
            })
        }
        CellKind::InlineString => Ok(cell.inline_buf.clone()),
        CellKind::Bool => match cell.value_buf.trim() {
            "1" | "true" | "TRUE" => Ok("TRUE".to_owned()),
            "0" | "false" | "FALSE" => Ok("FALSE".to_owned()),
            other => Ok(other.to_owned()),
        },
        CellKind::FormulaString | CellKind::Error => Ok(cell.value_buf.clone()),
        CellKind::Number => Ok(cell.value_buf.trim().to_owned()),
    }
}

fn parse_one_based_index(raw: &str) -> Result<u64, ConvertError> {
    let trimmed = raw.trim();
    let parsed: u64 = trimmed.parse().map_err(|_| {
        unreadable_document_error(format!("XLSX row index `{trimmed}` is not a valid integer"))
    })?;
    parsed
        .checked_sub(1)
        .ok_or_else(|| unreadable_document_error("XLSX row index must be >= 1".to_owned()))
}

/// Parses an Excel A1-style cell coordinate (for example `"A1"` -> `(0, 0)`,
/// `"XFD1048576"` -> `(1_048_575, 16_383)`).
pub(super) fn parse_a1_ref(raw: &str) -> Result<(u64, u64), ConvertError> {
    let bytes = raw.trim().as_bytes();
    let mut split = 0;
    let mut col: u64 = 0;

    while split < bytes.len() && bytes[split].is_ascii_alphabetic() {
        let upper = bytes[split].to_ascii_uppercase();
        let digit = u64::from(upper - b'A' + 1);
        col = col
            .checked_mul(26)
            .and_then(|v| v.checked_add(digit))
            .ok_or_else(|| {
                limit_exceeded_error(format!("XLSX cell column reference `{raw}` overflowed"))
            })?;
        split += 1;
    }

    if split == 0 || split >= bytes.len() {
        return Err(unreadable_document_error(format!(
            "XLSX cell reference `{raw}` is malformed"
        )));
    }

    let row_str = std::str::from_utf8(&bytes[split..]).map_err(|_| {
        unreadable_document_error(format!("XLSX cell reference `{raw}` is not valid ASCII"))
    })?;
    let row = parse_one_based_index(row_str)?;
    let col_zero = col.checked_sub(1).ok_or_else(|| {
        unreadable_document_error(format!("XLSX cell reference `{raw}` has invalid column"))
    })?;

    Ok((row, col_zero))
}
