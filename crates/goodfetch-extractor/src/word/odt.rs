//! Bounded offline `.odt` (`OpenDocument` Text) parser (spec #4854).
//!
//! Reads `META-INF/manifest.xml`, `mimetype`, `meta.xml`, and `content.xml`
//! inside ONE shared [`ExpansionBudget`], rejects encrypted ODT packages,
//! XML DTD/XXE declarations, path traversal, and zip bombs, and never
//! executes scripts/embedded objects or follows `xlink:href` links.

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

use crate::bounded_io::zip_xml::{
    BoundedZipPackage, attr_local, push_xml_ref, read_package_metadata,
    reject_opendocument_encryption,
};
use crate::bounded_io::{
    ExpansionBudget, limit_exceeded_error, unreadable_document_error, xml_local_name,
};
use crate::convert_error::ConvertError;

use super::render::{
    MAX_TABLE_NESTING, MAX_TOTAL_TABLE_CELLS, MAX_WORD_XML_EVENTS, MAX_XML_DEPTH,
    WordDocumentBuilder, XmlParagraph, XmlTable, enter_xml_depth,
};
use super::{ODT_CONTENT_TYPE, ParsedWordDocument};

const MAX_CELL_REPEAT: usize = 64;

/// Parses an `.odt` byte slice into a [`ParsedWordDocument`] using a single
/// [`ExpansionBudget`].
pub(super) fn parse_odt(
    bytes: &[u8],
    budget: &mut ExpansionBudget,
) -> Result<ParsedWordDocument, ConvertError> {
    let mut package = BoundedZipPackage::open(bytes, budget)?;
    reject_opendocument_encryption(&mut package, budget, MAX_WORD_XML_EVENTS, MAX_XML_DEPTH)?;

    if let Some(mime_bytes) = package.read_part_bytes("mimetype", budget)? {
        let mime_str = std::str::from_utf8(&mime_bytes).map_err(|_| {
            unreadable_document_error("ODT `mimetype` member is not valid UTF-8".to_owned())
        })?;
        let trimmed = mime_str.trim();
        if !trimmed.is_empty() && !trimmed.starts_with(ODT_CONTENT_TYPE) {
            return Err(unreadable_document_error(format!(
                "ODT archive declares unsupported mimetype `{trimmed}`"
            )));
        }
    }

    if !package.contains("content.xml")? {
        return Err(unreadable_document_error(
            "ODT archive is missing required `content.xml`".to_owned(),
        ));
    }

    let mut builder = WordDocumentBuilder::new(ODT_CONTENT_TYPE, budget);

    let metadata = read_package_metadata(
        &mut package,
        "meta.xml",
        budget,
        MAX_WORD_XML_EVENTS,
        MAX_XML_DEPTH,
    )?;
    builder.apply_metadata(metadata);

    let content_xml = package
        .read_xml_decoded("content.xml", budget)?
        .ok_or_else(|| {
            unreadable_document_error("ODT archive is missing required `content.xml`".to_owned())
        })?;
    builder.set_encoding(
        content_xml.resolved.encoding.name(),
        content_xml.encoding_source(),
    );
    parse_odt_content(&content_xml.text, &mut builder)?;

    Ok(builder.finish())
}

#[derive(Default)]
struct OdtTableState {
    rows: XmlTable,
    in_header_section: bool,
    in_row: bool,
    cell: Option<String>,
    cell_repeat: usize,
    current_row: Vec<String>,
}

struct OdtParserState<'a> {
    builder: &'a mut WordDocumentBuilder,
    depth: usize,
    text_body_depth: Option<usize>,
    skip_depth: Option<usize>,
    paragraph_depth: Option<usize>,
    paragraph: XmlParagraph,
    table_stack: Vec<OdtTableState>,
    total_cells_seen: usize,
    pending_table_bytes: usize,
}

impl OdtParserState<'_> {
    fn handle_start(&mut self, e: &BytesStart<'_>, is_empty: bool) -> Result<(), ConvertError> {
        if !is_empty {
            enter_xml_depth(&mut self.depth)?;
        }
        let elem_depth = if is_empty { self.depth + 1 } else { self.depth };

        if self.skip_depth.is_some() {
            return Ok(());
        }

        let full = e.name();
        let full_bytes = full.as_ref();
        let name = xml_local_name(full_bytes);

        if self.text_body_depth.is_none() {
            if !is_empty && (full_bytes == b"office:text" || name == b"text") {
                self.text_body_depth = Some(elem_depth);
            }
            return Ok(());
        }

        if is_skipped_odt_element(name) {
            if !is_empty {
                self.skip_depth = Some(elem_depth);
            }
            return Ok(());
        }

        match name {
            b"h" if !is_empty && self.paragraph_depth.is_none() => {
                let level = parse_outline_level(e)?.unwrap_or(1);
                self.paragraph_depth = Some(elem_depth);
                self.paragraph.heading = Some(level);
                self.paragraph.text.clear();
            }
            b"p" if !is_empty && self.paragraph_depth.is_none() => {
                self.paragraph_depth = Some(elem_depth);
                self.paragraph.heading = None;
                self.paragraph.text.clear();
            }
            b"s" if self.paragraph_depth.is_some() => {
                let count = parse_usize_attr(e, b"c")?.unwrap_or(1);
                if count > 0 && !self.paragraph.text.ends_with(' ') {
                    self.paragraph.text.push(' ');
                }
            }
            b"tab" if self.paragraph_depth.is_some() => {
                self.paragraph
                    .text
                    .push(if self.in_table_cell() { ' ' } else { '\t' });
            }
            b"line-break" if self.paragraph_depth.is_some() => {
                self.paragraph
                    .text
                    .push(if self.in_table_cell() { ' ' } else { '\n' });
            }
            b"table" if !is_empty => {
                if self.table_stack.len() >= MAX_TABLE_NESTING {
                    return Err(limit_exceeded_error(format!(
                        "ODT nested table depth exceeded limit ({MAX_TABLE_NESTING})"
                    )));
                }
                self.table_stack.push(OdtTableState::default());
            }
            b"table-header-rows" if !is_empty => {
                if let Some(tbl) = self.table_stack.last_mut() {
                    tbl.in_header_section = true;
                }
            }
            b"table-row" if !is_empty => {
                if let Some(tbl) = self.table_stack.last_mut() {
                    tbl.in_row = true;
                    tbl.current_row.clear();
                }
            }
            b"table-cell" => {
                let repeat = parse_usize_attr(e, b"number-columns-repeated")?.unwrap_or(1);
                if is_empty {
                    if let Some(tbl) = self.table_stack.last_mut()
                        && tbl.in_row
                    {
                        self.push_repeated_cell("", repeat)?;
                    }
                } else if let Some(tbl) = self.table_stack.last_mut()
                    && tbl.in_row
                {
                    tbl.cell = Some(String::new());
                    tbl.cell_repeat = repeat;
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

        if let Some(body_at) = self.text_body_depth
            && closing_depth == body_at
        {
            self.text_body_depth = None;
            return Ok(());
        }

        if self.text_body_depth.is_none() {
            return Ok(());
        }

        if let Some(para_at) = self.paragraph_depth
            && closing_depth == para_at
        {
            self.paragraph_depth = None;
            let cell = self
                .table_stack
                .last_mut()
                .and_then(|tbl| tbl.cell.as_mut());
            self.paragraph.finish(self.builder, cell)?;
            return Ok(());
        }

        match xml_local_name(raw_name) {
            b"table-cell" => {
                if let Some(tbl) = self.table_stack.last_mut()
                    && let Some(cell) = tbl.cell.take()
                {
                    let repeat = tbl.cell_repeat;
                    tbl.cell_repeat = 1;
                    self.push_repeated_cell(&cell, repeat)?;
                }
            }
            b"table-row" => {
                if let Some(tbl) = self.table_stack.last_mut()
                    && tbl.in_row
                {
                    let mut row = std::mem::take(&mut tbl.current_row);
                    while row.last().is_some_and(String::is_empty) {
                        row.pop();
                        self.pending_table_bytes = self.pending_table_bytes.saturating_sub(8);
                    }
                    tbl.rows.push_row(row, tbl.in_header_section);
                    tbl.in_row = false;
                }
            }
            b"table-header-rows" => {
                if let Some(tbl) = self.table_stack.last_mut() {
                    tbl.in_header_section = false;
                }
            }
            b"table" => {
                if let Some(finished) = self.table_stack.pop() {
                    finished.rows.finish(
                        self.table_stack.last_mut().map(|parent| &mut parent.rows),
                        self.builder,
                    )?;
                    if self.table_stack.is_empty() {
                        self.pending_table_bytes = 0;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn push_repeated_cell(&mut self, value: &str, raw_repeat: usize) -> Result<(), ConvertError> {
        let Some(tbl) = self.table_stack.last_mut() else {
            return Ok(());
        };
        // Avoid expanding huge trailing empty cell padding commonly written by
        // LibreOffice (`number-columns-repeated="1024"`).
        let repeat = if value.is_empty() {
            raw_repeat.min(8)
        } else {
            raw_repeat.min(MAX_CELL_REPEAT)
        };
        let per_cell_bytes = value.len().saturating_add(4).saturating_mul(2);
        for _ in 0..repeat {
            self.total_cells_seen = self.total_cells_seen.saturating_add(1);
            if self.total_cells_seen > MAX_TOTAL_TABLE_CELLS {
                return Err(limit_exceeded_error(format!(
                    "ODT table cell count exceeded limit ({MAX_TOTAL_TABLE_CELLS})"
                )));
            }
            self.pending_table_bytes = self.pending_table_bytes.saturating_add(per_cell_bytes);
            self.builder
                .check_pending_output_bytes(self.pending_table_bytes)?;
            tbl.current_row.push(value.to_owned());
        }
        Ok(())
    }

    fn in_table_cell(&self) -> bool {
        self.table_stack
            .last()
            .is_some_and(|tbl| tbl.cell.is_some())
    }
}

fn parse_odt_content(xml: &str, builder: &mut WordDocumentBuilder) -> Result<(), ConvertError> {
    let mut reader = Reader::from_str(xml);
    let mut state = OdtParserState {
        builder,
        depth: 0,
        text_body_depth: None,
        skip_depth: None,
        paragraph_depth: None,
        paragraph: XmlParagraph::default(),
        table_stack: Vec::new(),
        total_cells_seen: 0,
        pending_table_bytes: 0,
    };

    loop {
        match reader.read_event() {
            Ok(Event::Start(ref e)) => state.handle_start(e, false)?,
            Ok(Event::Empty(ref e)) => state.handle_start(e, true)?,
            Ok(Event::Text(ref t)) => {
                if state.skip_depth.is_none() && state.paragraph_depth.is_some() {
                    let content = t.xml10_content().map_err(|err| {
                        unreadable_document_error(format!("ODT text decode error: {err}"))
                    })?;
                    state.paragraph.text.push_str(&content);
                }
            }
            Ok(Event::CData(ref c)) => {
                if state.skip_depth.is_none() && state.paragraph_depth.is_some() {
                    let content = c.decode().map_err(|err| {
                        unreadable_document_error(format!("ODT CDATA decode error: {err}"))
                    })?;
                    state.paragraph.text.push_str(&content);
                }
            }
            Ok(Event::GeneralRef(ref r)) => {
                if state.skip_depth.is_none() && state.paragraph_depth.is_some() {
                    push_xml_ref(&mut state.paragraph.text, r)?;
                }
            }
            Ok(Event::End(ref e)) => state.handle_end(e.name().as_ref())?,
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => {
                return Err(unreadable_document_error(format!(
                    "ODT `content.xml` is malformed XML: {err}"
                )));
            }
        }
    }
    Ok(())
}

fn is_skipped_odt_element(local: &[u8]) -> bool {
    matches!(
        local,
        b"scripts"
            | b"script"
            | b"font-face-decls"
            | b"automatic-styles"
            | b"tracked-changes"
            | b"binary-data"
            | b"object"
            | b"object-ole"
            | b"annotation"
            | b"index-source-styles"
            | b"sequence-decls"
    )
}

fn parse_outline_level(elem: &BytesStart<'_>) -> Result<Option<u8>, ConvertError> {
    let Some(val) = parse_usize_attr(elem, b"outline-level")? else {
        return Ok(None);
    };
    let clamped = u8::try_from(val).unwrap_or(6).clamp(1, 6);
    Ok(Some(clamped))
}

fn parse_usize_attr(
    elem: &BytesStart<'_>,
    expected_local: &[u8],
) -> Result<Option<usize>, ConvertError> {
    Ok(attr_local(elem, expected_local)?.and_then(|val| val.trim().parse::<usize>().ok()))
}
