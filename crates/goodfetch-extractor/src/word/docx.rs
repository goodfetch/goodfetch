//! Bounded offline `.docx` (OOXML `WordprocessingML`) parser (spec #4854).
//!
//! Reads all required Office parts (`_rels/.rels`, `docProps/core.xml`,
//! `word/styles.xml`, `word/numbering.xml`, `word/document.xml`, and optional
//! footnotes/endnotes) inside ONE shared [`ExpansionBudget`], enforces XML
//! DTD/XXE refusal on every XML part, rejects path traversal and encrypted
//! packages, and never executes macros or follows `TargetMode="External"` links.

use std::collections::BTreeMap;
use std::io::Cursor;

use goodfetch_protocol::page::Table;
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use zip::ZipArchive;

use crate::bounded_io::{ExpansionBudget, limit_exceeded_error, unreadable_document_error};
use crate::convert_error::ConvertError;
use crate::whitespace::collapsed;

use super::docx_parts::{
    attr_val, collect_extra_text_parts, detect_cfb_docx_error, local_name, parse_core_properties,
    parse_styles, read_document_internal_rels, resolve_main_document_path,
};
use super::render::{
    MAX_TOTAL_TABLE_CELLS, WordDocumentBuilder, decode_xml_bounded, enter_xml_depth,
    heading_level_from_style_name, index_zip_entries, push_xml_general_ref,
    read_zip_member_bounded,
};
use super::{DOCX_CONTENT_TYPE, ParsedWordDocument};

const CFB_MAGIC: &[u8] = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1";
const MAX_TABLE_NESTING: usize = 32;
const MAX_OPTIONAL_PARTS: usize = 64;

/// Parses a `.docx` byte slice into a [`ParsedWordDocument`] using a single
/// [`ExpansionBudget`].
pub(super) fn parse_docx(
    bytes: &[u8],
    budget: &mut ExpansionBudget,
) -> Result<ParsedWordDocument, ConvertError> {
    if bytes.starts_with(CFB_MAGIC) {
        return Err(detect_cfb_docx_error(bytes));
    }

    let mut archive = ZipArchive::new(Cursor::new(bytes)).map_err(|err| {
        unreadable_document_error(format!("DOCX archive could not be opened: {err}"))
    })?;
    let entries = index_zip_entries(&mut archive, budget, "DOCX")?;

    let document_path = resolve_main_document_path(&mut archive, &entries, budget)?;
    let Some(&doc_idx) = entries.get(&document_path) else {
        return Err(unreadable_document_error(format!(
            "DOCX archive is missing main document part `{document_path}`"
        )));
    };

    let mut builder = WordDocumentBuilder::new(DOCX_CONTENT_TYPE, budget);

    if let Some(&core_idx) = entries.get("docProps/core.xml") {
        let core_bytes = read_zip_member_bounded(&mut archive, core_idx, budget, "DOCX")?;
        let core_xml = decode_xml_bounded(&core_bytes)?;
        parse_core_properties(&core_xml.text, &mut builder)?;
    }

    let style_headings = if let Some(&styles_idx) = entries.get("word/styles.xml") {
        let styles_bytes = read_zip_member_bounded(&mut archive, styles_idx, budget, "DOCX")?;
        let styles_xml = decode_xml_bounded(&styles_bytes)?;
        parse_styles(&styles_xml.text)?
    } else {
        BTreeMap::new()
    };

    if let Some(&numbering_idx) = entries.get("word/numbering.xml") {
        let numbering_bytes = read_zip_member_bounded(&mut archive, numbering_idx, budget, "DOCX")?;
        let _ = decode_xml_bounded(&numbering_bytes)?;
    }

    let rel_targets = read_document_internal_rels(&mut archive, &entries, &document_path, budget)?;

    let doc_bytes = read_zip_member_bounded(&mut archive, doc_idx, budget, "DOCX")?;
    let doc_xml = decode_xml_bounded(&doc_bytes)?;
    builder.set_encoding(doc_xml.resolved.encoding.name(), doc_xml.encoding_source());
    parse_wordprocessing_xml(&doc_xml.text, &style_headings, &mut builder)?;

    let extra_parts = collect_extra_text_parts(&entries, &rel_targets);
    for part_path in extra_parts.into_iter().take(MAX_OPTIONAL_PARTS) {
        if let Some(&part_idx) = entries.get(&part_path) {
            let part_bytes = read_zip_member_bounded(&mut archive, part_idx, budget, "DOCX")?;
            let part_xml = decode_xml_bounded(&part_bytes)?;
            parse_wordprocessing_xml(&part_xml.text, &style_headings, &mut builder)?;
        }
    }

    Ok(builder.finish())
}

#[derive(Default)]
struct DocxTableState {
    header_rows: Vec<Vec<String>>,
    body_rows: Vec<Vec<String>>,
    nested_tables: Vec<Table>,
    current_row: Vec<String>,
    row_is_header: bool,
    in_row: bool,
    in_cell: bool,
    cell_paragraphs: Vec<String>,
}

struct DocxParserState<'a> {
    style_headings: &'a BTreeMap<String, u8>,
    builder: &'a mut WordDocumentBuilder,
    depth: usize,
    skip_depth: Option<usize>,
    in_paragraph: bool,
    in_text: bool,
    paragraph_text: String,
    paragraph_heading: Option<u8>,
    table_stack: Vec<DocxTableState>,
    total_cells_seen: usize,
}

impl DocxParserState<'_> {
    fn handle_start(&mut self, e: &BytesStart<'_>, is_empty: bool) -> Result<(), ConvertError> {
        if !is_empty {
            enter_xml_depth(&mut self.depth)?;
        }
        let elem_depth = if is_empty { self.depth + 1 } else { self.depth };
        if self.skip_depth.is_some() {
            return Ok(());
        }
        let qname = e.name();
        let name = local_name(qname.as_ref());
        if is_skipped_docx_element(name) {
            if !is_empty {
                self.skip_depth = Some(elem_depth);
            }
            return Ok(());
        }

        match name {
            b"p" if !is_empty => {
                self.in_paragraph = true;
                self.paragraph_text.clear();
                self.paragraph_heading = None;
            }
            b"pStyle" if self.in_paragraph => {
                if let Some(style_id) = attr_val(e, b"val")? {
                    let level = self
                        .style_headings
                        .get(&style_id)
                        .copied()
                        .or_else(|| heading_level_from_style_name(&style_id));
                    if level.is_some() {
                        self.paragraph_heading = level;
                    }
                }
            }
            b"outlineLvl" if self.in_paragraph => {
                if let Some(val) = attr_val(e, b"val")?
                    && let Ok(lvl) = val.trim().parse::<u8>()
                    && lvl < 9
                {
                    self.paragraph_heading = Some(lvl.saturating_add(1).min(6));
                }
            }
            b"t" if self.in_paragraph && !is_empty => {
                self.in_text = true;
            }
            b"tab" if self.in_paragraph => {
                self.paragraph_text
                    .push(if self.in_table_cell() { ' ' } else { '\t' });
            }
            b"br" | b"cr" if self.in_paragraph => {
                self.paragraph_text
                    .push(if self.in_table_cell() { ' ' } else { '\n' });
            }
            b"tbl" if !is_empty => {
                if self.table_stack.len() >= MAX_TABLE_NESTING {
                    return Err(limit_exceeded_error(format!(
                        "DOCX nested table depth exceeded limit ({MAX_TABLE_NESTING})"
                    )));
                }
                self.table_stack.push(DocxTableState::default());
            }
            b"tr" if !is_empty => {
                if let Some(tbl) = self.table_stack.last_mut() {
                    tbl.in_row = true;
                    tbl.row_is_header = false;
                    tbl.current_row.clear();
                }
            }
            b"tblHeader" => {
                if let Some(tbl) = self.table_stack.last_mut()
                    && tbl.in_row
                {
                    tbl.row_is_header = true;
                }
            }
            b"tc" if !is_empty => {
                if let Some(tbl) = self.table_stack.last_mut()
                    && tbl.in_row
                {
                    tbl.in_cell = true;
                    tbl.cell_paragraphs.clear();
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_end(&mut self, raw_name: &[u8]) -> Result<(), ConvertError> {
        let closing_depth = self.depth;
        self.depth = self.depth.saturating_sub(1);
        if let Some(skip_at) = self.skip_depth {
            if closing_depth == skip_at {
                self.skip_depth = None;
            }
            return Ok(());
        }

        match local_name(raw_name) {
            b"t" => {
                self.in_text = false;
            }
            b"p" => {
                self.flush_paragraph()?;
            }
            b"tc" => {
                if let Some(tbl) = self.table_stack.last_mut()
                    && tbl.in_cell
                {
                    self.total_cells_seen = self.total_cells_seen.saturating_add(1);
                    if self.total_cells_seen > MAX_TOTAL_TABLE_CELLS {
                        return Err(limit_exceeded_error(format!(
                            "DOCX table cell count exceeded limit ({MAX_TOTAL_TABLE_CELLS})"
                        )));
                    }
                    let joined = collapsed(&tbl.cell_paragraphs.join(" "));
                    tbl.current_row.push(joined);
                    tbl.cell_paragraphs.clear();
                    tbl.in_cell = false;
                }
            }
            b"tr" => {
                if let Some(tbl) = self.table_stack.last_mut()
                    && tbl.in_row
                {
                    let row = std::mem::take(&mut tbl.current_row);
                    if !row.is_empty() {
                        if tbl.row_is_header && tbl.body_rows.is_empty() {
                            tbl.header_rows.push(row);
                        } else {
                            tbl.body_rows.push(row);
                        }
                    }
                    tbl.in_row = false;
                    tbl.row_is_header = false;
                }
            }
            b"tbl" => {
                if let Some(finished) = self.table_stack.pop() {
                    let table = Table {
                        caption: None,
                        header_rows: finished.header_rows,
                        body_rows: finished.body_rows,
                    };
                    if let Some(parent) = self.table_stack.last_mut() {
                        parent.nested_tables.push(table);
                        parent.nested_tables.extend(finished.nested_tables);
                    } else {
                        self.builder.push_table(table)?;
                        for nested in finished.nested_tables {
                            self.builder.push_table(nested)?;
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn in_table_cell(&self) -> bool {
        self.table_stack.last().is_some_and(|tbl| tbl.in_cell)
    }

    fn flush_paragraph(&mut self) -> Result<(), ConvertError> {
        let text = std::mem::take(&mut self.paragraph_text);
        let heading = self.paragraph_heading.take();
        self.in_paragraph = false;
        self.in_text = false;

        if let Some(tbl) = self.table_stack.last_mut()
            && tbl.in_cell
        {
            let clean = collapsed(&text);
            if !clean.is_empty() {
                tbl.cell_paragraphs.push(clean);
            }
            return Ok(());
        }

        if let Some(level) = heading {
            self.builder.push_heading(level, &text)
        } else {
            self.builder.push_paragraph(&text)
        }
    }
}

fn parse_wordprocessing_xml(
    xml: &str,
    style_headings: &BTreeMap<String, u8>,
    builder: &mut WordDocumentBuilder,
) -> Result<(), ConvertError> {
    let mut reader = Reader::from_str(xml);
    let mut state = DocxParserState {
        style_headings,
        builder,
        depth: 0,
        skip_depth: None,
        in_paragraph: false,
        in_text: false,
        paragraph_text: String::new(),
        paragraph_heading: None,
        table_stack: Vec::new(),
        total_cells_seen: 0,
    };

    loop {
        match reader.read_event() {
            Ok(Event::Start(ref e)) => state.handle_start(e, false)?,
            Ok(Event::Empty(ref e)) => state.handle_start(e, true)?,
            Ok(Event::Text(ref t)) => {
                if state.skip_depth.is_none() && state.in_text {
                    let content = t.xml10_content().map_err(|err| {
                        unreadable_document_error(format!("DOCX text decode error: {err}"))
                    })?;
                    state.paragraph_text.push_str(&content);
                }
            }
            Ok(Event::CData(ref c)) => {
                if state.skip_depth.is_none() && state.in_text {
                    let content = c.decode().map_err(|err| {
                        unreadable_document_error(format!("DOCX CDATA decode error: {err}"))
                    })?;
                    state.paragraph_text.push_str(&content);
                }
            }
            Ok(Event::GeneralRef(ref r)) => {
                if state.skip_depth.is_none() && state.in_text {
                    push_xml_general_ref(&mut state.paragraph_text, r)?;
                }
            }
            Ok(Event::End(ref e)) => state.handle_end(e.name().as_ref())?,
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => {
                return Err(unreadable_document_error(format!(
                    "DOCX document XML is malformed: {err}"
                )));
            }
        }
    }
    Ok(())
}

fn is_skipped_docx_element(local: &[u8]) -> bool {
    matches!(
        local,
        b"del"
            | b"delText"
            | b"instrText"
            | b"fldData"
            | b"object"
            | b"binData"
            | b"pict"
            | b"Fallback"
            | b"oleObject"
    )
}
