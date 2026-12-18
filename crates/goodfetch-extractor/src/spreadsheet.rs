//! Bounded offline workbook and presentation parsers (`.xlsx`, `.xls`,
//! `.ods`, `.pptx`, `.odp`; spec #4755, #4855; ADR 0119).
//!
//! Pure over caller-supplied bytes: zero network I/O, zero filesystem I/O,
//! zero formula/macro evaluation, zero external entity resolution, and one
//! [`ExpansionBudget`] + one [`Row::PageDocumentParses`] count per document.
//! Preserves sheet and slide order, declared headings, table order, empty
//! cells, and explicit partial/blank/unreadable omissions.

mod cfb_preflight;
mod odp;
mod ods;
mod pptx;
mod table_render;
mod xls;
mod xls_codec;
mod xlsx;
mod zip_xml;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{
    ConvertFormats, ConvertResult, ConvertUnsupportedReason, DocumentOmission,
    DocumentOmissionReason, DocumentPage, DocumentPageStatus, DocumentTextStatus,
};
use goodfetch_protocol::page::{FormatsRequest, Metadata, PageFormats, Table};
use serde_json::Map;

use self::table_render::OutputBudget;
pub(crate) use self::table_render::SheetLimits;
use crate::bounded_io::{ExpansionBudget, ExpansionLimits};
use crate::convert_error::ConvertError;

/// Canonical MIME type essence for OOXML `.xlsx` workbooks.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "wired into convert.rs by integration worker")
)]
pub(crate) const XLSX_CONTENT_TYPE: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";

/// Canonical MIME type essence for legacy BIFF8 `.xls` workbooks.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "wired into convert.rs by integration worker")
)]
pub(crate) const XLS_CONTENT_TYPE: &str = "application/vnd.ms-excel";

/// Canonical MIME type essence for `OpenDocument` `.ods` workbooks.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "wired into convert.rs by integration worker")
)]
pub(crate) const ODS_CONTENT_TYPE: &str = "application/vnd.oasis.opendocument.spreadsheet";

/// Canonical MIME type essence for OOXML `.pptx` presentations.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "wired into convert.rs by integration worker")
)]
pub(crate) const PPTX_CONTENT_TYPE: &str =
    "application/vnd.openxmlformats-officedocument.presentationml.presentation";

/// Canonical MIME type essence for `OpenDocument` `.odp` presentations.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "wired into convert.rs by integration worker")
)]
pub(crate) const ODP_CONTENT_TYPE: &str = "application/vnd.oasis.opendocument.presentation";

/// Supported workbook and presentation container formats (`#4855`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "wired into convert.rs by integration worker")
)]
pub(crate) enum SpreadsheetFormat {
    /// OOXML `SpreadsheetML` workbook (`.xlsx`).
    Xlsx,
    /// Legacy OLE2/BIFF8 workbook (`.xls`).
    Xls,
    /// `OpenDocument` Spreadsheet workbook (`.ods`).
    Ods,
    /// OOXML `PresentationML` deck (`.pptx`).
    Pptx,
    /// `OpenDocument` Presentation deck (`.odp`).
    Odp,
}

/// High-level document kind for a [`SpreadsheetFormat`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "wired into convert.rs by integration worker")
)]
pub(crate) enum DocumentKind {
    /// Multi-sheet spreadsheet workbook (`.xlsx`, `.xls`, `.ods`).
    Workbook,
    /// Multi-slide presentation deck (`.pptx`, `.odp`).
    Presentation,
}

impl SpreadsheetFormat {
    /// Resolves a MIME essence (ASCII case-insensitive) into a supported format.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "wired into convert.rs by integration worker")
    )]
    pub(crate) fn from_content_type(essence: &str) -> Option<Self> {
        let lower = essence.trim().to_ascii_lowercase();
        match lower.as_str() {
            XLSX_CONTENT_TYPE => Some(Self::Xlsx),
            XLS_CONTENT_TYPE => Some(Self::Xls),
            ODS_CONTENT_TYPE => Some(Self::Ods),
            PPTX_CONTENT_TYPE => Some(Self::Pptx),
            ODP_CONTENT_TYPE => Some(Self::Odp),
            _ => None,
        }
    }

    /// Canonical MIME essence for this format.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "wired into convert.rs by integration worker")
    )]
    pub(crate) const fn content_type(self) -> &'static str {
        match self {
            Self::Xlsx => XLSX_CONTENT_TYPE,
            Self::Xls => XLS_CONTENT_TYPE,
            Self::Ods => ODS_CONTENT_TYPE,
            Self::Pptx => PPTX_CONTENT_TYPE,
            Self::Odp => ODP_CONTENT_TYPE,
        }
    }

    /// Whether this format is a workbook or presentation.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "wired into convert.rs by integration worker")
    )]
    pub(crate) const fn kind(self) -> DocumentKind {
        match self {
            Self::Xlsx | Self::Xls | Self::Ods => DocumentKind::Workbook,
            Self::Pptx | Self::Odp => DocumentKind::Presentation,
        }
    }
}

/// Returns whether `essence` is handled by this workbook/presentation module.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "wired into convert.rs by integration worker")
)]
pub(crate) fn is_spreadsheet_content_type(essence: &str) -> bool {
    SpreadsheetFormat::from_content_type(essence).is_some()
}

/// One parsed sheet (for workbooks) or slide (for presentations) in original
/// `1..=N` declared order.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "wired into convert.rs by integration worker")
)]
pub(crate) struct ParsedSection {
    /// Original 1-based sheet or slide index, never shifted by omissions.
    pub(crate) index: u32,
    /// Sheet name or declared slide title (or `"Slide N"` fallback).
    pub(crate) title: String,
    /// Declared headings in order.
    pub(crate) headings: Vec<String>,
    /// Extracted text paragraphs (including speaker notes on slides) in order.
    pub(crate) paragraphs: Vec<String>,
    /// Extracted tables in document order, preserving empty cells.
    pub(crate) tables: Vec<Table>,
    /// Outcome status for this sheet/slide (`text`, `blank`, or `unreadable`).
    pub(crate) status: DocumentPageStatus,
    /// Explicit omission reason when this sheet/slide yielded no text.
    pub(crate) omission_reason: Option<DocumentOmissionReason>,
    /// Extracted plain text for this sheet/slide when present.
    pub(crate) text: Option<String>,
    /// Extracted Markdown for this sheet/slide when present.
    pub(crate) markdown: Option<String>,
}

/// A workbook or presentation parsed once under one [`ExpansionBudget`] and one
/// [`Row::PageDocumentParses`] count so repeated `document.convert` or
/// `page.formats` projections reuse the same analysis.
#[derive(Clone, Debug)]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "wired into convert.rs by integration worker")
)]
pub(crate) struct ParsedSpreadsheet {
    format: SpreadsheetFormat,
    text_status: DocumentTextStatus,
    sections: Vec<ParsedSection>,
    tables: Vec<Table>,
    omissions: Vec<DocumentOmission>,
    combined_text: String,
    combined_markdown: String,
    metadata: Metadata,
}

impl ParsedSpreadsheet {
    /// Format of the parsed workbook or presentation.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "wired into convert.rs by integration worker")
    )]
    pub(crate) const fn format(&self) -> SpreadsheetFormat {
        self.format
    }

    /// Canonical MIME type essence of the parsed document.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "wired into convert.rs by integration worker")
    )]
    pub(crate) const fn content_type(&self) -> &'static str {
        self.format.content_type()
    }

    /// Sheets or slides in original `1..=N` declared order.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "wired into convert.rs by integration worker")
    )]
    pub(crate) fn sections(&self) -> &[ParsedSection] {
        &self.sections
    }

    /// All extracted tables across all sheets/slides in document order.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "wired into convert.rs by integration worker")
    )]
    pub(crate) fn tables(&self) -> &[Table] {
        &self.tables
    }

    /// Overall selectable-text status (`present` or `insufficient_text`).
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "wired into convert.rs by integration worker")
    )]
    pub(crate) const fn text_status(&self) -> DocumentTextStatus {
        self.text_status
    }

    /// Explicit omissions for blank or unreadable sheets/slides.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "wired into convert.rs by integration worker")
    )]
    pub(crate) fn omissions(&self) -> &[DocumentOmission] {
        &self.omissions
    }

    /// Combined plain text across all readable sheets/slides in order.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "wired into convert.rs by integration worker")
    )]
    pub(crate) fn combined_text(&self) -> &str {
        &self.combined_text
    }

    /// Combined Markdown across all readable sheets/slides in order.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "wired into convert.rs by integration worker")
    )]
    pub(crate) fn combined_markdown(&self) -> &str {
        &self.combined_markdown
    }

    /// Extracted document metadata.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "wired into convert.rs by integration worker")
    )]
    pub(crate) fn metadata(&self) -> &Metadata {
        &self.metadata
    }

    /// Projects sheets/slides into protocol [`DocumentPage`] entries in `1..=N`
    /// declared order.
    pub(crate) fn project_pages(&self, include_per_page_markdown: bool) -> Vec<DocumentPage> {
        self.sections
            .iter()
            .map(|section| DocumentPage {
                page: section.index,
                status: section.status,
                text: section.text.clone(),
                markdown: include_per_page_markdown
                    .then(|| section.markdown.clone())
                    .flatten(),
                layout: None,
                omission_reason: section.omission_reason,
            })
            .collect()
    }
}

/// Internal parsed document returned by format-specific submodules before
/// final assembly into [`ParsedSpreadsheet`].
pub(super) struct RawDocument {
    pub(super) sections: Vec<RawSection>,
    pub(super) metadata: Metadata,
}

/// Internal per-sheet or per-slide record returned by format submodules.
pub(super) struct RawSection {
    pub(super) index: u32,
    pub(super) title: String,
    pub(super) headings: Vec<String>,
    pub(super) paragraphs: Vec<String>,
    pub(super) tables: Vec<Table>,
    pub(super) status: DocumentPageStatus,
    pub(super) omission_reason: Option<DocumentOmissionReason>,
    pub(super) omission_detail: Option<String>,
    pub(super) text: Option<String>,
    pub(super) markdown: Option<String>,
}

impl RawSection {
    pub(super) fn blank(index: u32, title: String) -> Self {
        Self {
            index,
            title,
            headings: Vec::new(),
            paragraphs: Vec::new(),
            tables: Vec::new(),
            status: DocumentPageStatus::Blank,
            omission_reason: Some(DocumentOmissionReason::BlankPage),
            omission_detail: None,
            text: None,
            markdown: None,
        }
    }

    pub(super) fn unreadable(index: u32, title: String, detail: String) -> Self {
        Self {
            index,
            title,
            headings: Vec::new(),
            paragraphs: Vec::new(),
            tables: Vec::new(),
            status: DocumentPageStatus::Unreadable,
            omission_reason: Some(DocumentOmissionReason::UnreadablePage),
            omission_detail: Some(detail),
            text: None,
            markdown: None,
        }
    }
}

/// Parses a workbook or presentation once using default [`ExpansionLimits`] and
/// [`SheetLimits`], counting one [`Row::PageDocumentParses`] and zero
/// [`Row::PageParses`].
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "wired into convert.rs by integration worker")
)]
pub(crate) fn parse_spreadsheet_document(
    bytes: &[u8],
    content_type: &str,
    work: &CountedWork,
) -> Result<ParsedSpreadsheet, ConvertError> {
    parse_spreadsheet_document_with_limits(
        bytes,
        content_type,
        ExpansionLimits::default(),
        SheetLimits::default(),
        work,
    )
}

/// Parses a workbook or presentation once with explicit [`ExpansionLimits`] and
/// [`SheetLimits`], counting one [`Row::PageDocumentParses`] and charging all
/// required package parts under one shared [`ExpansionBudget`].
pub(crate) fn parse_spreadsheet_document_with_limits(
    bytes: &[u8],
    content_type: &str,
    expansion_limits: ExpansionLimits,
    sheet_limits: SheetLimits,
    work: &CountedWork,
) -> Result<ParsedSpreadsheet, ConvertError> {
    let format = SpreadsheetFormat::from_content_type(content_type).ok_or_else(|| {
        ConvertError::Unsupported {
            content_type: Some(content_type.to_owned()),
            reason: ConvertUnsupportedReason::UnsupportedContentType,
            fix: format!(
                "`{content_type}` is not a supported workbook or presentation type; supply `.xlsx`, `.xls`, `.ods`, `.pptx`, or `.odp`."
            ),
        }
    })?;

    work.count(Row::PageDocumentParses);

    let mut budget = ExpansionBudget::new(expansion_limits, bytes.len());
    let mut output = OutputBudget::new(sheet_limits);

    let raw = match format {
        SpreadsheetFormat::Xlsx => xlsx::parse_xlsx(bytes, &mut budget, sheet_limits, &mut output)?,
        SpreadsheetFormat::Xls => xls::parse_xls(bytes, &mut budget, sheet_limits, &mut output)?,
        SpreadsheetFormat::Ods => ods::parse_ods(bytes, &mut budget, sheet_limits, &mut output)?,
        SpreadsheetFormat::Pptx => pptx::parse_pptx(bytes, &mut budget, sheet_limits, &mut output)?,
        SpreadsheetFormat::Odp => odp::parse_odp(bytes, &mut budget, sheet_limits, &mut output)?,
    };

    Ok(assemble_parsed_spreadsheet(format, raw))
}

fn assemble_parsed_spreadsheet(format: SpreadsheetFormat, raw: RawDocument) -> ParsedSpreadsheet {
    let mut sections = Vec::with_capacity(raw.sections.len());
    let mut tables = Vec::new();
    let mut omissions = Vec::new();
    let mut combined_text_parts = Vec::new();
    let mut combined_markdown_parts = Vec::new();
    let mut has_any_text = false;

    for section in raw.sections {
        if let Some(reason) = section.omission_reason {
            omissions.push(DocumentOmission {
                page: Some(section.index),
                reason,
                detail: section.omission_detail,
            });
        }
        if section.status == DocumentPageStatus::Text {
            has_any_text = true;
            if let Some(text) = &section.text
                && !text.is_empty()
            {
                combined_text_parts.push(text.clone());
            }
            if let Some(md) = &section.markdown
                && !md.is_empty()
            {
                combined_markdown_parts.push(md.clone());
            }
        }
        tables.extend(section.tables.iter().cloned());
        sections.push(ParsedSection {
            index: section.index,
            title: section.title,
            headings: section.headings,
            paragraphs: section.paragraphs,
            tables: section.tables,
            status: section.status,
            omission_reason: section.omission_reason,
            text: section.text,
            markdown: section.markdown,
        });
    }

    let text_status = if has_any_text {
        DocumentTextStatus::Present
    } else {
        DocumentTextStatus::InsufficientText
    };

    ParsedSpreadsheet {
        format,
        text_status,
        sections,
        tables,
        omissions,
        combined_text: combined_text_parts.join("\n\n"),
        combined_markdown: combined_markdown_parts.join("\n\n"),
        metadata: raw.metadata,
    }
}

/// Validates requested `document.convert` formats for a workbook or
/// presentation BEFORE parsing so incompatible combinations fail early.
pub(crate) fn validate_spreadsheet_convert_formats(
    content_type: &str,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
) -> Result<(), ConvertError> {
    if formats.ocr == Some(true) {
        return Err(ConvertError::Unsupported {
            content_type: Some(content_type.to_owned()),
            reason: ConvertUnsupportedReason::OcrAssetsUnavailable,
            fix: "Local OCR is not available in this build; omit `ocr`.".to_owned(),
        });
    }
    if formats.html.is_some() {
        return Err(incompatible_format(
            content_type,
            "Workbooks and presentations have no HTML/DOM representation; request `markdown`, `text`, `tables`, `per_page_markdown`, or `metadata` without `html`.",
        ));
    }
    if !fields.is_empty() {
        return Err(incompatible_format(
            content_type,
            "CSS `fields` apply only to HTML documents; omit `fields` for workbooks and presentations.",
        ));
    }
    if formats.links == Some(true)
        || formats.images == Some(true)
        || formats.contacts == Some(true)
        || formats.layout == Some(true)
    {
        return Err(incompatible_format(
            content_type,
            "Workbooks and presentations support `markdown`, `text`, `tables`, `per_page_markdown`, and `metadata`; omit unsupported formats (`links`, `images`, `contacts`, `layout`).",
        ));
    }
    Ok(())
}

/// Projects a [`ParsedSpreadsheet`] into a [`ConvertResult`].
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "wired into convert.rs by integration worker")
)]
pub(crate) fn spreadsheet_convert_result(
    parsed: &ParsedSpreadsheet,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
    base_url: Option<String>,
    raw_bytes_length: u64,
) -> Result<ConvertResult, ConvertError> {
    let content_type = parsed.content_type();
    validate_spreadsheet_convert_formats(content_type, formats, fields)?;

    let include_per_page_markdown = formats.per_page_markdown == Some(true);

    Ok(ConvertResult {
        content_type: content_type.to_owned(),
        encoding: None,
        encoding_source: None,
        base_url,
        main_content: None,
        markdown: (formats.markdown == Some(true)).then(|| parsed.combined_markdown.clone()),
        text: (formats.text == Some(true)).then(|| parsed.combined_text.clone()),
        html: None,
        links: None,
        images: None,
        tables: (formats.tables == Some(true)).then(|| parsed.tables.clone()),
        metadata: (formats.metadata == Some(true)).then(|| parsed.metadata.clone()),
        contacts: None,
        fields: Map::new(),
        text_status: Some(parsed.text_status),
        pages: Some(parsed.project_pages(include_per_page_markdown)),
        omissions: parsed.omissions.clone(),
        raw_bytes_length,
    })
}

/// Validates requested `page.formats` for a selected crawl workbook or
/// presentation response BEFORE parsing.
pub(crate) fn validate_spreadsheet_page_formats(
    content_type: &str,
    request: &FormatsRequest,
) -> Result<(), ConvertError> {
    if request.ocr.is_some() {
        return Err(ConvertError::Unsupported {
            content_type: Some(content_type.to_owned()),
            reason: ConvertUnsupportedReason::OcrAssetsUnavailable,
            fix: "Local OCR is not available in this build; omit `ocr`.".to_owned(),
        });
    }
    if request.html.is_some() {
        return Err(incompatible_format(
            content_type,
            "Workbooks and presentations have no HTML/DOM representation; request `markdown`, `text`, `tables`, `per_page_markdown`, or `metadata` without `html`.",
        ));
    }
    if request.links.is_some()
        || request.images.is_some()
        || request.media.is_some()
        || request.contacts.is_some()
        || request.passages.is_some()
        || request.layout.is_some()
    {
        return Err(incompatible_format(
            content_type,
            "Workbooks and presentations `page.formats` supports `markdown`, `text`, `tables`, `per_page_markdown`, and `metadata`; omit unsupported formats (`html`, `links`, `images`, `media`, `contacts`, `passages`, `layout`).",
        ));
    }
    Ok(())
}

/// Projects a [`ParsedSpreadsheet`] into a [`PageFormats`] answer for
/// `page.formats`.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "wired into convert.rs by integration worker")
)]
pub(crate) fn spreadsheet_page_formats(
    parsed: &ParsedSpreadsheet,
    request: &FormatsRequest,
    url: &str,
) -> Result<PageFormats, ConvertError> {
    validate_spreadsheet_page_formats(parsed.content_type(), request)?;
    let include_per_page_markdown = request.per_page_markdown.is_some();

    Ok(PageFormats {
        url: url.to_owned(),
        base_url: url.to_owned(),
        main_content: None,
        markdown: request.markdown.map(|_| parsed.combined_markdown.clone()),
        html: None,
        text: request.text.map(|_| parsed.combined_text.clone()),
        links: None,
        images: None,
        media: None,
        tables: request.tables.map(|_| parsed.tables.clone()),
        metadata: request.metadata.map(|_| parsed.metadata.clone()),
        contacts: None,
        passages: None,
        resolved: None,
        text_status: Some(parsed.text_status),
        pages: Some(parsed.project_pages(include_per_page_markdown)),
        omissions: (!parsed.omissions.is_empty()).then(|| parsed.omissions.clone()),
    })
}

fn incompatible_format(content_type: &str, fix: &str) -> ConvertError {
    ConvertError::Unsupported {
        content_type: Some(content_type.to_owned()),
        reason: ConvertUnsupportedReason::IncompatibleFormats,
        fix: fix.to_owned(),
    }
}
