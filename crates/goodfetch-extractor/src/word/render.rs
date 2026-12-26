//! Shared bounded document assembly, Markdown/plain-text rendering, XML
//! decoding, and bounded ZIP entry helpers for word-processing parsers.

use std::collections::BTreeMap;
use std::io::{Read, Seek};

use goodfetch_protocol::convert::{ConvertEncodingSource, DocumentOmission, DocumentTextStatus};
use goodfetch_protocol::page::{Metadata, Table};
use quick_xml::Reader;
use quick_xml::events::{BytesRef, Event};
use zip::ZipArchive;

use crate::bounded_io::{
    DEFAULT_MAX_MEMBER_BYTES, ExpansionBudget, limit_exceeded_error, read_bounded,
    sanitize_archive_path, unreadable_document_error, xml_local_name,
};
use crate::convert_error::ConvertError;
use crate::whitespace::collapsed;

use super::{ParsedWordDocument, WordHeading};

/// Maximum XML element nesting depth accepted inside `.docx` and `.odt` parts.
pub(super) const MAX_XML_DEPTH: usize = 256;

/// Maximum number of open tables inside a DOCX or ODT part.
pub(super) const MAX_TABLE_NESTING: usize = 32;

/// Maximum extracted text+Markdown output budget per word-processing document (16 MiB).
const MAX_WORD_OUTPUT_BYTES: usize = DEFAULT_MAX_MEMBER_BYTES;

/// Maximum number of blocks retained in one word-processing document.
const MAX_WORD_BLOCKS: usize = 250_000;

/// Maximum number of tables retained in one word-processing document.
const MAX_WORD_TABLES: usize = 16_384;

/// Maximum number of cells across all tables in one word-processing document.
pub(super) const MAX_TOTAL_TABLE_CELLS: usize = 500_000;

/// One structured block emitted in document order by a word-processing parser.
#[derive(Clone, Debug, PartialEq, Eq)]
enum WordBlock {
    Heading { level: u8, text: String },
    Paragraph(String),
    Table(Table),
}

/// Bounded accumulator converting blocks and metadata from any word-processing
/// format into a [`ParsedWordDocument`].
pub(super) struct WordDocumentBuilder {
    content_type: &'static str,
    blocks: Vec<WordBlock>,
    omissions: Vec<DocumentOmission>,
    metadata: Metadata,
    encoding: Option<String>,
    encoding_source: Option<ConvertEncodingSource>,
    output_limit: usize,
    output_bytes: usize,
    table_count: usize,
    total_table_cells: usize,
}

impl WordDocumentBuilder {
    /// Creates a new builder whose output ceiling respects `budget.limits().max_total_bytes`.
    pub(super) fn new(content_type: &'static str, budget: &ExpansionBudget) -> Self {
        let output_limit = budget.limits().max_total_bytes.min(MAX_WORD_OUTPUT_BYTES);
        Self {
            content_type,
            blocks: Vec::new(),
            omissions: Vec::new(),
            metadata: empty_metadata(),
            encoding: None,
            encoding_source: None,
            output_limit,
            output_bytes: 0,
            table_count: 0,
            total_table_cells: 0,
        }
    }

    pub(super) fn set_encoding(&mut self, name: &str, source: ConvertEncodingSource) {
        self.encoding = Some(name.to_owned());
        self.encoding_source = Some(source);
    }

    pub(super) fn set_title(&mut self, title: &str) {
        let clean = collapsed(title);
        if !clean.is_empty() && self.metadata.title.is_none() {
            self.metadata.title = Some(clean);
        }
    }

    pub(super) fn set_description(&mut self, description: &str) {
        let clean = collapsed(description);
        if !clean.is_empty() && self.metadata.description.is_none() {
            self.metadata.description = Some(clean);
        }
    }

    pub(super) fn set_lang(&mut self, lang: &str) {
        let clean = collapsed(lang);
        if !clean.is_empty() && self.metadata.lang.is_none() {
            self.metadata.lang = Some(clean);
        }
    }

    pub(super) fn push_omission(&mut self, omission: DocumentOmission) {
        self.omissions.push(omission);
    }

    pub(super) fn insert_meta(&mut self, key: &str, value: &str) {
        let clean = collapsed(value);
        if !clean.is_empty() {
            self.metadata
                .meta
                .entry(key.to_ascii_lowercase())
                .or_insert(clean);
        }
    }

    fn push_heading(&mut self, level: u8, raw_text: &str) -> Result<(), ConvertError> {
        let clean = collapsed(raw_text);
        if clean.is_empty() {
            return Ok(());
        }
        let clamped_level = level.clamp(1, 6);
        self.charge_block(clean.len() * 2 + usize::from(clamped_level) + 4)?;
        self.blocks.push(WordBlock::Heading {
            level: clamped_level,
            text: clean,
        });
        Ok(())
    }

    pub(super) fn push_paragraph(
        &mut self,
        raw_text: &str,
        heading: Option<u8>,
    ) -> Result<(), ConvertError> {
        if let Some(level) = heading {
            return self.push_heading(level, raw_text);
        }
        let clean = normalize_paragraph_text(raw_text);
        if clean.is_empty() {
            return Ok(());
        }
        self.charge_block(clean.len() * 2 + 4)?;
        self.blocks.push(WordBlock::Paragraph(clean));
        Ok(())
    }

    pub(super) fn push_table(&mut self, mut table: Table) -> Result<(), ConvertError> {
        // Drop rows that have zero cells.
        table.header_rows.retain(|row| !row.is_empty());
        table.body_rows.retain(|row| !row.is_empty());
        if table.header_rows.is_empty() && table.body_rows.is_empty() {
            return Ok(());
        }

        if self.table_count >= MAX_WORD_TABLES {
            return Err(limit_exceeded_error(format!(
                "document table count exceeded limit ({MAX_WORD_TABLES})"
            )));
        }
        self.table_count += 1;

        let mut cell_count = 0usize;
        let mut cell_bytes = 0usize;
        for row in table
            .header_rows
            .iter_mut()
            .chain(table.body_rows.iter_mut())
        {
            for cell in row.iter_mut() {
                *cell = collapsed(cell);
                cell_count += 1;
                cell_bytes = cell_bytes.saturating_add(cell.len() + 4);
            }
        }
        self.total_table_cells = self.total_table_cells.saturating_add(cell_count);
        if self.total_table_cells > MAX_TOTAL_TABLE_CELLS {
            return Err(limit_exceeded_error(format!(
                "document table cell count exceeded limit ({MAX_TOTAL_TABLE_CELLS})"
            )));
        }
        self.charge_block(cell_bytes.saturating_mul(2))?;
        self.blocks.push(WordBlock::Table(table));
        Ok(())
    }

    /// Verifies that `pending_bytes` buffered in an in-progress structure (such
    /// as an open table) plus already committed `output_bytes` does not exceed
    /// `output_limit`, failing closed before unbounded pre-flush allocation.
    pub(super) fn check_pending_output_bytes(
        &self,
        pending_bytes: usize,
    ) -> Result<(), ConvertError> {
        if self.output_bytes.saturating_add(pending_bytes) > self.output_limit {
            return Err(limit_exceeded_error(format!(
                "extracted document output exceeded {} bytes",
                self.output_limit
            )));
        }
        Ok(())
    }

    fn charge_block(&mut self, bytes: usize) -> Result<(), ConvertError> {
        if self.blocks.len() >= MAX_WORD_BLOCKS {
            return Err(limit_exceeded_error(format!(
                "document block count exceeded limit ({MAX_WORD_BLOCKS})"
            )));
        }
        let next = self.output_bytes.saturating_add(bytes);
        if next > self.output_limit {
            return Err(limit_exceeded_error(format!(
                "extracted document output exceeded {} bytes",
                self.output_limit
            )));
        }
        self.output_bytes = next;
        Ok(())
    }

    pub(super) fn finish(self) -> ParsedWordDocument {
        let mut headings = Vec::new();
        let mut tables = Vec::new();
        let mut text_parts = Vec::new();
        let mut markdown_parts = Vec::new();

        for block in self.blocks {
            match block {
                WordBlock::Heading { level, text } => {
                    headings.push(WordHeading {
                        level,
                        text: text.clone(),
                    });
                    let hashes = "#".repeat(usize::from(level));
                    markdown_parts.push(format!("{hashes} {text}"));
                    text_parts.push(text);
                }
                WordBlock::Paragraph(paragraph) => {
                    markdown_parts.push(paragraph.clone());
                    text_parts.push(paragraph);
                }
                WordBlock::Table(table) => {
                    let md_table = render_markdown_table(&table);
                    let plain_table = render_plain_table(&table);
                    if !md_table.is_empty() {
                        markdown_parts.push(md_table);
                    }
                    if !plain_table.is_empty() {
                        text_parts.push(plain_table);
                    }
                    tables.push(table);
                }
            }
        }

        let text = text_parts.join("\n\n");
        let markdown = markdown_parts.join("\n\n");
        let text_status = if text.trim().is_empty() {
            DocumentTextStatus::InsufficientText
        } else {
            DocumentTextStatus::Present
        };
        let title = self
            .metadata
            .title
            .clone()
            .or_else(|| headings.first().map(|h| h.text.clone()));

        ParsedWordDocument {
            content_type: self.content_type,
            title,
            headings,
            text,
            markdown,
            tables,
            encoding: self.encoding,
            encoding_source: self.encoding_source,
            metadata: self.metadata,
            text_status,
            omissions: self.omissions,
        }
    }
}

pub(super) fn empty_metadata() -> Metadata {
    Metadata {
        title: None,
        description: None,
        canonical: None,
        lang: None,
        open_graph: Vec::new(),
        twitter: Vec::new(),
        json_ld: Vec::new(),
        microdata: Vec::new(),
        meta: BTreeMap::new(),
    }
}

/// Normalizes a paragraph while preserving intentional line breaks (`\n`) and
/// collapsing runs of horizontal ASCII whitespace on each line.
fn normalize_paragraph_text(raw: &str) -> String {
    let mut lines = Vec::new();
    for line in raw.split('\n') {
        let clean = collapsed(line);
        if !clean.is_empty() {
            lines.push(clean);
        }
    }
    lines.join("\n")
}

/// Renders a [`Table`] as a valid GitHub-Flavored Markdown pipe table.
fn render_markdown_table(table: &Table) -> String {
    let col_count = table
        .header_rows
        .iter()
        .chain(table.body_rows.iter())
        .map(Vec::len)
        .max()
        .unwrap_or(0);
    if col_count == 0 {
        return String::new();
    }

    let (header, rest): (&[String], Vec<&[String]>) =
        if let Some((first, extra_headers)) = table.header_rows.split_first() {
            let mut body: Vec<&[String]> = extra_headers.iter().map(Vec::as_slice).collect();
            body.extend(table.body_rows.iter().map(Vec::as_slice));
            (first.as_slice(), body)
        } else if let Some((first, remaining)) = table.body_rows.split_first() {
            (
                first.as_slice(),
                remaining.iter().map(Vec::as_slice).collect(),
            )
        } else {
            return String::new();
        };

    let mut out = String::new();
    if let Some(caption) = &table.caption {
        let clean_caption = collapsed(caption);
        if !clean_caption.is_empty() {
            out.push_str(&clean_caption);
            out.push_str("\n\n");
        }
    }

    append_md_row(&mut out, header, col_count);
    out.push('\n');
    out.push('|');
    for _ in 0..col_count {
        out.push_str(" --- |");
    }
    for row in rest {
        out.push('\n');
        append_md_row(&mut out, row, col_count);
    }
    out
}

fn append_md_row(out: &mut String, row: &[String], col_count: usize) {
    out.push('|');
    for idx in 0..col_count {
        out.push(' ');
        if let Some(cell) = row.get(idx) {
            for ch in cell.chars() {
                match ch {
                    '|' => out.push_str("\\|"),
                    '\r' | '\n' => out.push(' '),
                    other => out.push(other),
                }
            }
        }
        out.push_str(" |");
    }
}

fn render_plain_table(table: &Table) -> String {
    let mut lines = Vec::new();
    if let Some(caption) = &table.caption {
        let clean_caption = collapsed(caption);
        if !clean_caption.is_empty() {
            lines.push(clean_caption);
        }
    }
    for row in table.header_rows.iter().chain(table.body_rows.iter()) {
        lines.push(row.join("\t"));
    }
    lines.join("\n")
}

/// Resolves an XML general or numeric character reference into `out`.
/// Rejects custom entities because DTD/ENTITY declarations are disallowed.
pub(super) fn push_xml_general_ref(
    out: &mut String,
    reference: &BytesRef<'_>,
) -> Result<(), ConvertError> {
    if let Some(ch) = reference.resolve_char_ref().map_err(|err| {
        unreadable_document_error(format!(
            "XML contains an invalid character reference: {err}"
        ))
    })? {
        out.push(ch);
        return Ok(());
    }
    let decoded = reference.decode().map_err(|err| {
        unreadable_document_error(format!("XML entity reference could not be decoded: {err}"))
    })?;
    match decoded.as_ref() {
        "lt" => out.push('<'),
        "gt" => out.push('>'),
        "amp" => out.push('&'),
        "apos" => out.push('\''),
        "quot" => out.push('"'),
        other => {
            return Err(unreadable_document_error(format!(
                "XML contains unsupported entity reference `&{other};`"
            )));
        }
    }
    Ok(())
}

/// Pre-scans every entry in a ZIP container once (`O(N)`), enforcing
/// `max_entries`, rejecting path traversal / unsafe paths, and rejecting
/// ZIP-encrypted entries before any member is decompressed.
pub(super) fn index_zip_entries<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    budget: &mut ExpansionBudget,
    format_label: &str,
) -> Result<BTreeMap<String, usize>, ConvertError> {
    let count = archive.len();
    if count > budget.limits().max_entries {
        return Err(limit_exceeded_error(format!(
            "{format_label} archive has {count} entries, exceeding limit ({})",
            budget.limits().max_entries
        )));
    }

    let mut entries = BTreeMap::new();
    for idx in 0..count {
        budget.reserve_entry()?;
        let entry = archive.by_index_raw(idx).map_err(|err| {
            unreadable_document_error(format!(
                "{format_label} archive entry #{idx} could not be inspected: {err}"
            ))
        })?;
        let raw_name = entry
            .name()
            .map_err(|err| {
                unreadable_document_error(format!(
                    "{format_label} archive entry #{idx} has invalid filename: {err}"
                ))
            })?
            .into_owned();
        if entry.encrypted() {
            return Err(unreadable_document_error(format!(
                "{format_label} document is encrypted (`{raw_name}`) and cannot be read without a key"
            )));
        }
        let is_dir = entry.is_dir();
        let clean_name = sanitize_archive_path(&raw_name)?;
        if !is_dir {
            entries.entry(clean_name).or_insert(idx);
        }
    }
    Ok(entries)
}

/// Decompresses one ZIP entry at `index` strictly within `budget`.
pub(super) fn read_zip_member_bounded<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    index: usize,
    budget: &mut ExpansionBudget,
    format_label: &str,
) -> Result<Vec<u8>, ConvertError> {
    let entry = archive.by_index(index).map_err(|err| match err {
        zip::result::ZipError::UnsupportedArchive(msg)
            if msg.to_ascii_lowercase().contains("encrypt")
                || msg.to_ascii_lowercase().contains("password") =>
        {
            unreadable_document_error(format!(
                "{format_label} document is encrypted and cannot be read without a key"
            ))
        }
        other => unreadable_document_error(format!(
            "{format_label} archive member #{index} could not be opened: {other}"
        )),
    })?;
    if entry.encrypted() {
        return Err(unreadable_document_error(format!(
            "{format_label} document is encrypted and cannot be read without a key"
        )));
    }
    read_bounded(entry, budget.limits().max_member_bytes, budget)
}

/// Checks XML nesting depth, failing closed when `depth > MAX_XML_DEPTH`.
pub(super) fn enter_xml_depth(depth: &mut usize) -> Result<(), ConvertError> {
    *depth = depth.saturating_add(1);
    if *depth > MAX_XML_DEPTH {
        return Err(limit_exceeded_error(format!(
            "XML nesting depth exceeded limit ({MAX_XML_DEPTH})"
        )));
    }
    Ok(())
}

/// Paragraph text and optional outline level collected from a DOCX or ODT part.
#[derive(Default)]
pub(super) struct XmlParagraph {
    pub(super) text: String,
    pub(super) heading: Option<u8>,
}

impl XmlParagraph {
    /// A heading in a table cell contributes text to that cell only. Join
    /// non-empty paragraphs with the same single space as a line break.
    pub(super) fn finish(
        &mut self,
        builder: &mut WordDocumentBuilder,
        cell: Option<&mut String>,
    ) -> Result<(), ConvertError> {
        let Self { text, heading } = std::mem::take(self);
        let Some(cell) = cell else {
            return builder.push_paragraph(&text, heading);
        };
        let clean = collapsed(&text);
        if cell.is_empty() {
            *cell = clean;
        } else if !clean.is_empty() {
            cell.push(' ');
            cell.push_str(&clean);
        }
        Ok(())
    }
}

/// Completed rows and descendant tables in one XML table. Each format
/// decides which rows are headers and how to expand its cells.
#[derive(Default)]
pub(super) struct XmlTable {
    header_rows: Vec<Vec<String>>,
    body_rows: Vec<Vec<String>>,
    nested: Vec<Table>,
}

impl XmlTable {
    pub(super) fn push_row(&mut self, row: Vec<String>, header: bool) {
        if row.is_empty() {
            return;
        }
        if header {
            self.header_rows.push(row);
        } else {
            self.body_rows.push(row);
        }
    }

    pub(super) fn has_body(&self) -> bool {
        !self.body_rows.is_empty()
    }

    /// Keep a table before its descendants, even when they close first.
    pub(super) fn finish(
        self,
        parent: Option<&mut Self>,
        builder: &mut WordDocumentBuilder,
    ) -> Result<(), ConvertError> {
        let table = Table {
            caption: None,
            header_rows: self.header_rows,
            body_rows: self.body_rows,
        };
        if let Some(parent) = parent {
            parent.nested.push(table);
            parent.nested.extend(self.nested);
        } else {
            builder.push_table(table)?;
            for nested in self.nested {
                builder.push_table(nested)?;
            }
        }
        Ok(())
    }
}

/// Parses Dublin Core / Office metadata XML (`docProps/core.xml` for DOCX or
/// `meta.xml` for ODT) into `builder`.
pub(super) fn parse_dc_metadata_xml(
    xml: &str,
    part_label: &str,
    map_field: fn(&[u8]) -> Option<&'static str>,
    builder: &mut WordDocumentBuilder,
) -> Result<(), ConvertError> {
    let mut reader = Reader::from_str(xml);
    let mut depth = 0usize;
    let mut active_field: Option<&'static str> = None;
    let mut buf = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(ref e)) => {
                enter_xml_depth(&mut depth)?;
                let qname = e.name();
                active_field = map_field(xml_local_name(qname.as_ref()));
                buf.clear();
            }
            Ok(Event::Text(ref t)) => {
                if active_field.is_some() {
                    let content = t.xml10_content().map_err(|err| {
                        unreadable_document_error(format!("{part_label} text error: {err}"))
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
                    "{part_label} is malformed XML: {err}"
                )));
            }
        }
    }
    Ok(())
}

/// Helper for parsing a heading style name (`"heading 1"`, `"Heading2"`,
/// `"Title"`, etc.) into a heading level `1..=6`.
pub(super) fn heading_level_from_style_name(raw: &str) -> Option<u8> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("title") {
        return Some(1);
    }
    let lower = trimmed.to_ascii_lowercase();
    let suffix = lower
        .strip_prefix("heading")
        .or_else(|| lower.strip_prefix("titre"))
        .map(str::trim)?;
    let num: u8 = suffix.parse().ok()?;
    if (1..=9).contains(&num) {
        Some(num.min(6))
    } else {
        None
    }
}
