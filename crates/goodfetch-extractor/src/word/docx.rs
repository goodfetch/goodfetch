//! Bounded offline `.docx` (OOXML `WordprocessingML`) parser (spec #4854).
//!
//! Reads all required Office parts (`_rels/.rels`, `docProps/core.xml`,
//! `word/styles.xml`, `word/numbering.xml`, `word/document.xml`, and optional
//! footnotes/endnotes) inside ONE shared [`ExpansionBudget`], enforces XML
//! DTD/XXE refusal on every XML part, rejects path traversal and encrypted
//! packages, and never executes macros or follows `TargetMode="External"` links.

use std::collections::BTreeMap;

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

use crate::bounded_io::cfb::CFB_MAGIC;
use crate::bounded_io::zip_xml::{
    BoundedZipPackage, attr_local, push_xml_ref, read_package_metadata,
};
use crate::bounded_io::{
    ExpansionBudget, limit_exceeded_error, unreadable_document_error, xml_local_name,
};
use crate::convert_error::ConvertError;

use super::docx_parts::{
    collect_extra_text_parts, detect_cfb_docx_error, parse_styles, read_document_internal_rels,
    resolve_main_document_path,
};
use super::render::{
    MAX_TABLE_NESTING, MAX_TOTAL_TABLE_CELLS, MAX_WORD_XML_EVENTS, MAX_XML_DEPTH,
    WordDocumentBuilder, XmlParagraph, XmlTable, enter_xml_depth, heading_level_from_style_name,
};
use super::{DOCX_CONTENT_TYPE, ParsedWordDocument};

const MAX_OPTIONAL_PARTS: usize = 64;

/// Parses a `.docx` byte slice into a [`ParsedWordDocument`] using a single
/// [`ExpansionBudget`].
pub(super) fn parse_docx(
    bytes: &[u8],
    budget: &mut ExpansionBudget,
) -> Result<ParsedWordDocument, ConvertError> {
    if bytes.starts_with(CFB_MAGIC) {
        return Err(detect_cfb_docx_error(bytes, budget));
    }

    let mut package = BoundedZipPackage::open(bytes, budget)?;
    let document_path = resolve_main_document_path(&mut package, budget)?;
    if !package.contains(&document_path)? {
        return Err(unreadable_document_error(format!(
            "DOCX archive is missing main document part `{document_path}`"
        )));
    }

    let mut builder = WordDocumentBuilder::new(DOCX_CONTENT_TYPE, budget);

    let metadata = read_package_metadata(
        &mut package,
        "docProps/core.xml",
        budget,
        MAX_WORD_XML_EVENTS,
        MAX_XML_DEPTH,
    )?;
    builder.apply_metadata(metadata);

    let style_headings = match package.read_xml_part("word/styles.xml", budget)? {
        Some(styles_xml) => parse_styles(&styles_xml)?,
        None => BTreeMap::new(),
    };

    let _ = package.read_xml_part("word/numbering.xml", budget)?;

    let rel_targets = read_document_internal_rels(&mut package, &document_path, budget)?;

    let doc_xml = package
        .read_xml_decoded(&document_path, budget)?
        .ok_or_else(|| {
            unreadable_document_error(format!(
                "DOCX archive is missing main document part `{document_path}`"
            ))
        })?;
    builder.set_encoding(doc_xml.resolved.encoding.name(), doc_xml.encoding_source());
    parse_wordprocessing_xml(&doc_xml.text, &style_headings, &mut builder)?;

    let extra_parts = collect_extra_text_parts(&package, &rel_targets)?;
    for part_path in extra_parts.into_iter().take(MAX_OPTIONAL_PARTS) {
        if let Some(part_xml) = package.read_xml_part(&part_path, budget)? {
            parse_wordprocessing_xml(&part_xml, &style_headings, &mut builder)?;
        }
    }

    Ok(builder.finish())
}

#[derive(Default)]
struct DocxTableState {
    rows: XmlTable,
    current_row: Vec<String>,
    row_is_header: bool,
    in_row: bool,
    cell: Option<String>,
}

struct DocxParserState<'a> {
    style_headings: &'a BTreeMap<String, u8>,
    builder: &'a mut WordDocumentBuilder,
    depth: usize,
    skip_depth: Option<usize>,
    in_paragraph: bool,
    in_text: bool,
    paragraph: XmlParagraph,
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
        let name = xml_local_name(qname.as_ref());
        if is_skipped_docx_element(name) {
            if !is_empty {
                self.skip_depth = Some(elem_depth);
            }
            return Ok(());
        }

        match name {
            b"p" if !is_empty => {
                self.in_paragraph = true;
                self.paragraph.text.clear();
                self.paragraph.heading = None;
            }
            b"pStyle" if self.in_paragraph => {
                if let Some(style_id) = attr_local(e, b"val")? {
                    let level = self
                        .style_headings
                        .get(&style_id)
                        .copied()
                        .or_else(|| heading_level_from_style_name(&style_id));
                    if level.is_some() {
                        self.paragraph.heading = level;
                    }
                }
            }
            b"outlineLvl" if self.in_paragraph => {
                if let Some(val) = attr_local(e, b"val")?
                    && let Ok(lvl) = val.trim().parse::<u8>()
                    && lvl < 9
                {
                    self.paragraph.heading = Some(lvl.saturating_add(1).min(6));
                }
            }
            b"t" if self.in_paragraph && !is_empty => {
                self.in_text = true;
            }
            b"tab" if self.in_paragraph => {
                self.paragraph
                    .text
                    .push(if self.in_table_cell() { ' ' } else { '\t' });
            }
            b"br" | b"cr" if self.in_paragraph => {
                self.paragraph
                    .text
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
                    tbl.cell = Some(String::new());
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

        match xml_local_name(raw_name) {
            b"t" => {
                self.in_text = false;
            }
            b"p" => {
                self.in_paragraph = false;
                self.in_text = false;
                let cell = self
                    .table_stack
                    .last_mut()
                    .and_then(|tbl| tbl.cell.as_mut());
                self.paragraph.finish(self.builder, cell)?;
            }
            b"tc" => {
                if let Some(tbl) = self.table_stack.last_mut()
                    && let Some(cell) = tbl.cell.take()
                {
                    self.total_cells_seen = self.total_cells_seen.saturating_add(1);
                    if self.total_cells_seen > MAX_TOTAL_TABLE_CELLS {
                        return Err(limit_exceeded_error(format!(
                            "DOCX table cell count exceeded limit ({MAX_TOTAL_TABLE_CELLS})"
                        )));
                    }
                    tbl.current_row.push(cell);
                }
            }
            b"tr" => {
                if let Some(tbl) = self.table_stack.last_mut()
                    && tbl.in_row
                {
                    let row = std::mem::take(&mut tbl.current_row);
                    let header = tbl.row_is_header && !tbl.rows.has_body();
                    tbl.rows.push_row(row, header);
                    tbl.in_row = false;
                    tbl.row_is_header = false;
                }
            }
            b"tbl" => {
                if let Some(finished) = self.table_stack.pop() {
                    finished.rows.finish(
                        self.table_stack.last_mut().map(|parent| &mut parent.rows),
                        self.builder,
                    )?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn in_table_cell(&self) -> bool {
        self.table_stack
            .last()
            .is_some_and(|tbl| tbl.cell.is_some())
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
        paragraph: XmlParagraph::default(),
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
                    state.paragraph.text.push_str(&content);
                }
            }
            Ok(Event::CData(ref c)) => {
                if state.skip_depth.is_none() && state.in_text {
                    let content = c.decode().map_err(|err| {
                        unreadable_document_error(format!("DOCX CDATA decode error: {err}"))
                    })?;
                    state.paragraph.text.push_str(&content);
                }
            }
            Ok(Event::GeneralRef(ref r)) => {
                if state.skip_depth.is_none() && state.in_text {
                    push_xml_ref(&mut state.paragraph.text, r)?;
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
