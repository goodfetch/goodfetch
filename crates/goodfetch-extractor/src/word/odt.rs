//! Bounded offline `.odt` (`OpenDocument` Text) parser (spec #4854).
//!
//! Reads `META-INF/manifest.xml`, `mimetype`, `meta.xml`, and `content.xml`
//! inside ONE shared [`ExpansionBudget`], rejects encrypted ODT packages,
//! XML DTD/XXE declarations, path traversal, and zip bombs, and never
//! executes scripts/embedded objects or follows `xlink:href` links.

use std::io::Cursor;

use goodfetch_protocol::page::Table;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use zip::ZipArchive;

use crate::bounded_io::{ExpansionBudget, limit_exceeded_error, unreadable_document_error};
use crate::convert_error::ConvertError;
use crate::whitespace::collapsed;

use super::render::{
    MAX_TOTAL_TABLE_CELLS, WordDocumentBuilder, decode_xml_bounded, enter_xml_depth,
    index_zip_entries, push_xml_general_ref, read_zip_member_bounded,
};
use super::{ODT_CONTENT_TYPE, ParsedWordDocument};

const MAX_TABLE_NESTING: usize = 32;
const MAX_SPACE_REPEAT: usize = 64;
const MAX_CELL_REPEAT: usize = 64;

/// Parses an `.odt` byte slice into a [`ParsedWordDocument`] using a single
/// [`ExpansionBudget`].
pub(super) fn parse_odt(
    bytes: &[u8],
    budget: &mut ExpansionBudget,
) -> Result<ParsedWordDocument, ConvertError> {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).map_err(|err| {
        unreadable_document_error(format!("ODT archive could not be opened: {err}"))
    })?;
    let entries = index_zip_entries(&mut archive, budget, "ODT")?;

    if let Some(&manifest_idx) = entries.get("META-INF/manifest.xml") {
        let manifest_bytes = read_zip_member_bounded(&mut archive, manifest_idx, budget, "ODT")?;
        let manifest_xml = decode_xml_bounded(&manifest_bytes)?;
        reject_encrypted_manifest(&manifest_xml.text)?;
    }

    if let Some(&mime_idx) = entries.get("mimetype") {
        let mime_bytes = read_zip_member_bounded(&mut archive, mime_idx, budget, "ODT")?;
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

    let Some(&content_idx) = entries.get("content.xml") else {
        return Err(unreadable_document_error(
            "ODT archive is missing required `content.xml`".to_owned(),
        ));
    };

    let mut builder = WordDocumentBuilder::new(ODT_CONTENT_TYPE, budget);

    if let Some(&meta_idx) = entries.get("meta.xml") {
        let meta_bytes = read_zip_member_bounded(&mut archive, meta_idx, budget, "ODT")?;
        let meta_xml = decode_xml_bounded(&meta_bytes)?;
        parse_odt_meta(&meta_xml.text, &mut builder)?;
    }

    let content_bytes = read_zip_member_bounded(&mut archive, content_idx, budget, "ODT")?;
    let content_xml = decode_xml_bounded(&content_bytes)?;
    builder.set_encoding(
        content_xml.resolved.encoding.name(),
        content_xml.encoding_source(),
    );
    parse_odt_content(&content_xml.text, &mut builder)?;

    Ok(builder.finish())
}

fn reject_encrypted_manifest(xml: &str) -> Result<(), ConvertError> {
    let mut reader = Reader::from_str(xml);
    let mut depth = 0usize;
    loop {
        match reader.read_event() {
            Ok(Event::Start(ref e)) => {
                enter_xml_depth(&mut depth)?;
                if local_name(e.name().as_ref()) == b"encryption-data" {
                    return Err(unreadable_document_error(
                        "ODT document is encrypted and cannot be read without a key".to_owned(),
                    ));
                }
            }
            Ok(Event::Empty(ref e)) => {
                if local_name(e.name().as_ref()) == b"encryption-data" {
                    return Err(unreadable_document_error(
                        "ODT document is encrypted and cannot be read without a key".to_owned(),
                    ));
                }
            }
            Ok(Event::End(_)) => depth = depth.saturating_sub(1),
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => {
                return Err(unreadable_document_error(format!(
                    "ODT `META-INF/manifest.xml` is malformed XML: {err}"
                )));
            }
        }
    }
    Ok(())
}

fn parse_odt_meta(xml: &str, builder: &mut WordDocumentBuilder) -> Result<(), ConvertError> {
    let mut reader = Reader::from_str(xml);
    let mut depth = 0usize;
    let mut active_field: Option<&'static str> = None;
    let mut buf = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(ref e)) => {
                enter_xml_depth(&mut depth)?;
                active_field = match local_name(e.name().as_ref()) {
                    b"title" => Some("title"),
                    b"description" => Some("description"),
                    b"creator" | b"initial-creator" => Some("author"),
                    b"subject" => Some("subject"),
                    b"language" => Some("language"),
                    _ => None,
                };
                buf.clear();
            }
            Ok(Event::Text(ref t)) => {
                if active_field.is_some() {
                    let content = t.xml10_content().map_err(|err| {
                        unreadable_document_error(format!("ODT meta.xml text error: {err}"))
                    })?;
                    buf.push_str(&content);
                }
            }
            Ok(Event::GeneralRef(ref r)) => {
                if active_field.is_some() {
                    push_xml_general_ref(&mut buf, r)?;
                }
            }
            Ok(Event::End(_)) => {
                depth = depth.saturating_sub(1);
                if let Some(field) = active_field.take() {
                    match field {
                        "title" => builder.set_title(&buf),
                        "description" => builder.set_description(&buf),
                        "language" => builder.set_lang(&buf),
                        other => builder.insert_meta(other, &buf),
                    }
                    buf.clear();
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => {
                return Err(unreadable_document_error(format!(
                    "ODT `meta.xml` is malformed XML: {err}"
                )));
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct OdtTableState {
    header_rows: Vec<Vec<String>>,
    body_rows: Vec<Vec<String>>,
    nested_tables: Vec<Table>,
    in_header_section: bool,
    in_row: bool,
    in_cell: bool,
    cell_repeat: usize,
    current_row: Vec<String>,
    cell_paragraphs: Vec<String>,
}

struct OdtParserState<'a> {
    builder: &'a mut WordDocumentBuilder,
    depth: usize,
    text_body_depth: Option<usize>,
    skip_depth: Option<usize>,
    paragraph_depth: Option<usize>,
    paragraph_heading: Option<u8>,
    paragraph_text: String,
    table_stack: Vec<OdtTableState>,
    total_cells_seen: usize,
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
        let name = local_name(full_bytes);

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
                self.paragraph_heading = Some(level);
                self.paragraph_text.clear();
            }
            b"p" if !is_empty && self.paragraph_depth.is_none() => {
                self.paragraph_depth = Some(elem_depth);
                self.paragraph_heading = None;
                self.paragraph_text.clear();
            }
            b"s" if self.paragraph_depth.is_some() => {
                let count = parse_usize_attr(e, b"c")?
                    .unwrap_or(1)
                    .min(MAX_SPACE_REPEAT);
                for _ in 0..count {
                    self.paragraph_text.push(' ');
                }
            }
            b"tab" if self.paragraph_depth.is_some() => {
                self.paragraph_text
                    .push(if self.in_table_cell() { ' ' } else { '\t' });
            }
            b"line-break" if self.paragraph_depth.is_some() => {
                self.paragraph_text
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
                    tbl.in_cell = true;
                    tbl.cell_repeat = repeat;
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
            self.flush_paragraph()?;
            return Ok(());
        }

        match local_name(raw_name) {
            b"table-cell" => {
                if let Some(tbl) = self.table_stack.last_mut()
                    && tbl.in_cell
                {
                    let joined = collapsed(&tbl.cell_paragraphs.join(" "));
                    let repeat = tbl.cell_repeat;
                    tbl.cell_paragraphs.clear();
                    tbl.in_cell = false;
                    tbl.cell_repeat = 1;
                    self.push_repeated_cell(&joined, repeat)?;
                }
            }
            b"table-row" => {
                if let Some(tbl) = self.table_stack.last_mut()
                    && tbl.in_row
                {
                    let mut row = std::mem::take(&mut tbl.current_row);
                    while row.last().is_some_and(String::is_empty) {
                        row.pop();
                    }
                    if !row.is_empty() {
                        if tbl.in_header_section {
                            tbl.header_rows.push(row);
                        } else {
                            tbl.body_rows.push(row);
                        }
                    }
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
        for _ in 0..repeat {
            self.total_cells_seen = self.total_cells_seen.saturating_add(1);
            if self.total_cells_seen > MAX_TOTAL_TABLE_CELLS {
                return Err(limit_exceeded_error(format!(
                    "ODT table cell count exceeded limit ({MAX_TOTAL_TABLE_CELLS})"
                )));
            }
            tbl.current_row.push(value.to_owned());
        }
        Ok(())
    }

    fn in_table_cell(&self) -> bool {
        self.table_stack.last().is_some_and(|tbl| tbl.in_cell)
    }

    fn flush_paragraph(&mut self) -> Result<(), ConvertError> {
        let text = std::mem::take(&mut self.paragraph_text);
        let heading = self.paragraph_heading.take();
        self.paragraph_depth = None;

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

fn parse_odt_content(xml: &str, builder: &mut WordDocumentBuilder) -> Result<(), ConvertError> {
    let mut reader = Reader::from_str(xml);
    let mut state = OdtParserState {
        builder,
        depth: 0,
        text_body_depth: None,
        skip_depth: None,
        paragraph_depth: None,
        paragraph_heading: None,
        paragraph_text: String::new(),
        table_stack: Vec::new(),
        total_cells_seen: 0,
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
                    state.paragraph_text.push_str(&content);
                }
            }
            Ok(Event::CData(ref c)) => {
                if state.skip_depth.is_none() && state.paragraph_depth.is_some() {
                    let content = c.decode().map_err(|err| {
                        unreadable_document_error(format!("ODT CDATA decode error: {err}"))
                    })?;
                    state.paragraph_text.push_str(&content);
                }
            }
            Ok(Event::GeneralRef(ref r)) => {
                if state.skip_depth.is_none() && state.paragraph_depth.is_some() {
                    push_xml_general_ref(&mut state.paragraph_text, r)?;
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
    for attr in elem.attributes() {
        let attr = attr
            .map_err(|err| unreadable_document_error(format!("ODT XML attribute error: {err}")))?;
        if local_name(attr.key.as_ref()) == expected_local {
            let val = attr
                .normalized_value(XmlVersion::Implicit1_0)
                .map_err(|err| {
                    unreadable_document_error(format!("ODT XML attribute value error: {err}"))
                })?;
            if let Ok(parsed) = val.trim().parse::<usize>() {
                return Ok(Some(parsed));
            }
        }
    }
    Ok(None)
}

fn local_name(full: &[u8]) -> &[u8] {
    match full.iter().rposition(|&b| b == b':') {
        Some(pos) => &full[pos + 1..],
        None => full,
    }
}
