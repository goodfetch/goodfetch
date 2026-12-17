//! Bounded offline PDF reader (`application/pdf`, spec #4755, #4853; ADR 0119).
//!
//! Pure over caller-supplied bytes: zero network I/O, zero filesystem I/O, zero
//! external references, zero active content, and zero OCR asset loading. Parses
//! each PDF once per document (`Row::PageDocumentParses`, zero `Row::PageParses`),
//! preserving `1..=N` page order, page status (`text`, `blank`, `scanned`,
//! `unreadable`), explicit omissions, optional per-page Markdown, and optional
//! reading-order layout blocks.

mod layout;
mod stream;

use std::collections::BTreeMap;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{
    ConvertFormats, ConvertInvalidReason, ConvertResult, ConvertUnsupportedReason,
    DocumentOmission, DocumentOmissionReason, DocumentPage, DocumentPageStatus, DocumentTextStatus,
    LayoutBlock,
};
use goodfetch_protocol::page::{FormatsRequest, Metadata, PageFormats};
use lopdf::{Dictionary, Document, Error as LopdfError, LoadOptions, Object};
use serde_json::Map;

use self::layout::{
    build_layout_blocks, compute_body_font_size, render_blocks_markdown, render_blocks_text,
};
use self::stream::{
    RawPageOutcome, decode_pdf_string_fallback, extract_raw_page, resolve_dictionary,
};
use crate::convert_error::ConvertError;

/// Maximum number of pages accepted in one PDF document.
pub const MAX_PDF_PAGES: usize = 2_000;

/// Aggregate decompressed stream budget across one PDF document (64 MiB).
pub const MAX_PDF_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

/// Maximum extracted UTF-8 text budget across one PDF document (16 MiB).
pub const MAX_PDF_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// Canonical MIME type essence for PDF documents.
pub const PDF_CONTENT_TYPE: &str = "application/pdf";

/// A PDF parsed once into bounded per-page text, Markdown, layout, omissions,
/// and `/Info` metadata so repeated `page.formats` or conversion projections
/// reuse the same single [`Row::PageDocumentParses`] parse.
#[derive(Clone, Debug)]
pub struct ParsedPdf {
    text_status: DocumentTextStatus,
    pages: Vec<ParsedPdfPage>,
    omissions: Vec<DocumentOmission>,
    combined_text: String,
    combined_markdown: String,
    metadata: Metadata,
}

#[derive(Clone, Debug)]
struct ParsedPdfPage {
    page: u32,
    status: DocumentPageStatus,
    text: Option<String>,
    markdown: Option<String>,
    layout: Option<Vec<LayoutBlock>>,
    omission_reason: Option<DocumentOmissionReason>,
}

/// Parses a PDF document once, counting one [`Row::PageDocumentParses`] and
/// zero [`Row::PageParses`].
///
/// # Errors
///
/// Returns [`ConvertError::Invalid`] with [`ConvertInvalidReason::UnreadableDocument`]
/// when the bytes are not a readable PDF (corrupt, truncated, locked encrypted,
/// or zero pages) or [`ConvertInvalidReason::LimitExceeded`] when page count,
/// aggregate stream decompression, or extracted text exceeds safety bounds.
pub fn parse_pdf_document(bytes: &[u8], work: &CountedWork) -> Result<ParsedPdf, ConvertError> {
    work.count(Row::PageDocumentParses);

    let options = LoadOptions::with_max_decompressed_size(MAX_PDF_DECOMPRESSED_BYTES);
    let doc =
        Document::load_mem_with_options(bytes, options).map_err(|err| map_load_error(&err))?;

    if doc.is_encrypted() {
        return Err(ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            detail: "PDF is encrypted and cannot be read without a key".to_owned(),
            fix: "Supply an unencrypted PDF or decrypt it before converting.".to_owned(),
        });
    }

    let page_map = doc.get_pages();
    if page_map.is_empty() {
        return Err(ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            detail: "PDF contains no readable pages".to_owned(),
            fix: "Supply a valid PDF with at least one page.".to_owned(),
        });
    }
    if page_map.len() > MAX_PDF_PAGES {
        return Err(ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            detail: format!(
                "PDF has {} pages, exceeding the {MAX_PDF_PAGES}-page limit",
                page_map.len()
            ),
            fix: format!("Supply a PDF with at most {MAX_PDF_PAGES} pages."),
        });
    }

    let mut budget = ParseBudget::new(MAX_PDF_DECOMPRESSED_BYTES, MAX_PDF_OUTPUT_BYTES);
    let mut raw_pages = Vec::with_capacity(page_map.len());
    for (page_num, page_id) in page_map {
        let outcome = extract_raw_page(&doc, page_id, &mut budget)?;
        raw_pages.push((page_num, outcome));
    }

    let body_font_size = compute_body_font_size(&raw_pages);
    let metadata = extract_pdf_metadata(&doc);
    assemble_parsed_pdf(raw_pages, body_font_size, metadata, &mut budget)
}

fn assemble_parsed_pdf(
    raw_pages: Vec<(u32, RawPageOutcome)>,
    body_font_size: f64,
    metadata: Metadata,
    budget: &mut ParseBudget,
) -> Result<ParsedPdf, ConvertError> {
    let mut pages = Vec::with_capacity(raw_pages.len());
    let mut omissions = Vec::new();
    let mut combined_text_parts = Vec::new();
    let mut combined_markdown_parts = Vec::new();
    let mut has_any_text = false;

    for (page_num, outcome) in raw_pages {
        match outcome {
            RawPageOutcome::Unreadable(detail) => {
                omissions.push(DocumentOmission {
                    page: Some(page_num),
                    reason: DocumentOmissionReason::UnreadablePage,
                    detail: Some(detail),
                });
                pages.push(ParsedPdfPage {
                    page: page_num,
                    status: DocumentPageStatus::Unreadable,
                    text: None,
                    markdown: None,
                    layout: None,
                    omission_reason: Some(DocumentOmissionReason::UnreadablePage),
                });
            }
            RawPageOutcome::Parsed {
                spans,
                has_visual_content,
            } => {
                let blocks = build_layout_blocks(page_num, &spans, body_font_size);
                if blocks.is_empty() {
                    let (status, reason) = if has_visual_content {
                        (
                            DocumentPageStatus::Scanned,
                            DocumentOmissionReason::ScannedNoSelectableText,
                        )
                    } else {
                        (DocumentPageStatus::Blank, DocumentOmissionReason::BlankPage)
                    };
                    omissions.push(DocumentOmission {
                        page: Some(page_num),
                        reason,
                        detail: None,
                    });
                    pages.push(ParsedPdfPage {
                        page: page_num,
                        status,
                        text: None,
                        markdown: None,
                        layout: None,
                        omission_reason: Some(reason),
                    });
                } else {
                    has_any_text = true;
                    let page_text = render_blocks_text(&blocks);
                    let page_markdown = render_blocks_markdown(&blocks, body_font_size);
                    budget.charge_output(page_text.len() + page_markdown.len())?;
                    combined_text_parts.push(page_text.clone());
                    combined_markdown_parts.push(page_markdown.clone());
                    pages.push(ParsedPdfPage {
                        page: page_num,
                        status: DocumentPageStatus::Text,
                        text: Some(page_text),
                        markdown: Some(page_markdown),
                        layout: Some(blocks),
                        omission_reason: None,
                    });
                }
            }
        }
    }

    let text_status = if has_any_text {
        DocumentTextStatus::Present
    } else {
        DocumentTextStatus::InsufficientText
    };

    Ok(ParsedPdf {
        text_status,
        pages,
        omissions,
        combined_text: combined_text_parts.join("\n\n"),
        combined_markdown: combined_markdown_parts.join("\n\n"),
        metadata,
    })
}

/// Validates PDF format compatibility for `document.convert` BEFORE parsing so
/// incompatible combinations and unavailable OCR fail at the earliest point.
///
/// # Errors
///
/// Returns [`ConvertError::Unsupported`] when `ocr` is requested, when `html`
/// or other HTML/DOM-only formats are requested (including combined `markdown`
/// and `html`), or when HTML `fields` are supplied.
pub fn validate_pdf_convert_formats(
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
) -> Result<(), ConvertError> {
    if formats.ocr == Some(true) {
        return Err(ocr_unavailable_error());
    }
    if formats.html.is_some() {
        return Err(incompatible_pdf_format(
            "PDF documents have no HTML/DOM representation; request `markdown`, `text`, `per_page_markdown`, `layout`, or `metadata` without `html`.",
        ));
    }
    if !fields.is_empty() {
        return Err(incompatible_pdf_format(
            "CSS/XPath `fields` apply only to HTML documents; omit `fields` for PDF inputs.",
        ));
    }
    if formats.links == Some(true)
        || formats.images == Some(true)
        || formats.tables == Some(true)
        || formats.contacts == Some(true)
    {
        return Err(incompatible_pdf_format(
            "PDF conversion supports `markdown`, `text`, `per_page_markdown`, `layout`, and `metadata`; omit HTML-only formats (`links`, `images`, `tables`, `contacts`).",
        ));
    }
    Ok(())
}

/// Projects a [`ParsedPdf`] into a [`ConvertResult`].
///
/// # Errors
///
/// Returns [`ConvertError::Unsupported`] when requested formats or `fields`
/// are incompatible with PDF.
pub fn pdf_convert_result(
    parsed: &ParsedPdf,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
    base_url: Option<String>,
    raw_bytes_length: u64,
) -> Result<ConvertResult, ConvertError> {
    validate_pdf_convert_formats(formats, fields)?;

    let include_per_page_markdown = formats.per_page_markdown == Some(true);
    let include_layout = formats.layout == Some(true);

    Ok(ConvertResult {
        content_type: PDF_CONTENT_TYPE.to_owned(),
        encoding: None,
        encoding_source: None,
        base_url,
        main_content: None,
        markdown: (formats.markdown == Some(true)).then(|| parsed.combined_markdown.clone()),
        text: (formats.text == Some(true)).then(|| parsed.combined_text.clone()),
        html: None,
        links: None,
        images: None,
        tables: None,
        metadata: (formats.metadata == Some(true)).then(|| parsed.metadata.clone()),
        contacts: None,
        fields: Map::new(),
        text_status: Some(parsed.text_status),
        pages: Some(parsed.project_pages(include_per_page_markdown, include_layout)),
        omissions: parsed.omissions.clone(),
        raw_bytes_length,
    })
}

/// Validates PDF format compatibility for `page.formats` on an explicitly
/// selected crawl Label PDF response BEFORE parsing.
///
/// # Errors
///
/// Returns [`ConvertError::Unsupported`] when `ocr` is requested or when HTML
/// / DOM-only formats (`html`, `links`, `images`, `media`, `tables`,
/// `contacts`, `passages`) are requested on a PDF.
pub fn validate_pdf_page_formats(request: &FormatsRequest) -> Result<(), ConvertError> {
    if request.ocr.is_some() {
        return Err(ocr_unavailable_error());
    }
    if request.html.is_some() {
        return Err(incompatible_pdf_format(
            "PDF documents have no HTML/DOM representation; request `markdown`, `text`, `per_page_markdown`, `layout`, or `metadata` without `html`.",
        ));
    }
    if request.links.is_some()
        || request.images.is_some()
        || request.media.is_some()
        || request.tables.is_some()
        || request.contacts.is_some()
        || request.passages.is_some()
    {
        return Err(incompatible_pdf_format(
            "PDF `page.formats` supports `markdown`, `text`, `per_page_markdown`, `layout`, and `metadata`; omit HTML-only formats (`html`, `links`, `images`, `media`, `tables`, `contacts`, `passages`).",
        ));
    }
    Ok(())
}

/// Projects a [`ParsedPdf`] into a [`PageFormats`] answer for `page.formats`.
///
/// # Errors
///
/// Returns [`ConvertError::Unsupported`] when `request` names incompatible
/// formats or unavailable OCR.
pub fn pdf_page_formats(
    parsed: &ParsedPdf,
    request: &FormatsRequest,
    url: &str,
) -> Result<PageFormats, ConvertError> {
    validate_pdf_page_formats(request)?;

    let include_per_page_markdown = request.per_page_markdown.is_some();
    let include_layout = request.layout.is_some();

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
        tables: None,
        metadata: request.metadata.map(|_| parsed.metadata.clone()),
        contacts: None,
        passages: None,
        resolved: None,
        text_status: Some(parsed.text_status),
        pages: Some(parsed.project_pages(include_per_page_markdown, include_layout)),
        omissions: (!parsed.omissions.is_empty()).then(|| parsed.omissions.clone()),
    })
}

impl ParsedPdf {
    fn project_pages(
        &self,
        include_per_page_markdown: bool,
        include_layout: bool,
    ) -> Vec<DocumentPage> {
        self.pages
            .iter()
            .map(|page| DocumentPage {
                page: page.page,
                status: page.status,
                text: page.text.clone(),
                markdown: include_per_page_markdown
                    .then(|| page.markdown.clone())
                    .flatten(),
                layout: include_layout.then(|| page.layout.clone()).flatten(),
                omission_reason: page.omission_reason,
            })
            .collect()
    }
}

fn ocr_unavailable_error() -> ConvertError {
    ConvertError::Unsupported {
        content_type: Some(PDF_CONTENT_TYPE.to_owned()),
        reason: ConvertUnsupportedReason::OcrAssetsUnavailable,
        fix: "Local OCR is not available in this build; omit `ocr` or use a document with selectable text.".to_owned(),
    }
}

fn incompatible_pdf_format(fix: &str) -> ConvertError {
    ConvertError::Unsupported {
        content_type: Some(PDF_CONTENT_TYPE.to_owned()),
        reason: ConvertUnsupportedReason::IncompatibleFormats,
        fix: fix.to_owned(),
    }
}

fn map_load_error(err: &LopdfError) -> ConvertError {
    if is_limit_error(err) {
        return ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            detail: format!("PDF decompression exceeded safety limit: {err}"),
            fix: "Supply a smaller or less deeply compressed PDF.".to_owned(),
        };
    }
    ConvertError::Invalid {
        reason: ConvertInvalidReason::UnreadableDocument,
        detail: format!("PDF could not be loaded: {err}"),
        fix: "Verify the input is a valid, unencrypted PDF file.".to_owned(),
    }
}

pub(super) fn is_limit_error(err: &LopdfError) -> bool {
    matches!(
        err,
        LopdfError::Decompress(lopdf::DecompressError::MemoryLimitExceeded { .. })
    )
}

pub(super) struct ParseBudget {
    remaining_decompressed: usize,
    remaining_output: usize,
}

impl ParseBudget {
    const fn new(max_decompressed: usize, max_output: usize) -> Self {
        Self {
            remaining_decompressed: max_decompressed,
            remaining_output: max_output,
        }
    }

    pub(super) const fn remaining_decompressed(&self) -> usize {
        self.remaining_decompressed
    }

    pub(super) fn charge_decompressed(&mut self, bytes: usize) -> Result<(), ConvertError> {
        if bytes > self.remaining_decompressed {
            return Err(ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                detail: format!(
                    "PDF aggregate decompressed stream size exceeded {MAX_PDF_DECOMPRESSED_BYTES} bytes"
                ),
                fix: "Supply a smaller PDF within the decompression safety budget.".to_owned(),
            });
        }
        self.remaining_decompressed -= bytes;
        Ok(())
    }

    fn charge_output(&mut self, bytes: usize) -> Result<(), ConvertError> {
        if bytes > self.remaining_output {
            return Err(ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                detail: format!("PDF extracted text exceeded {MAX_PDF_OUTPUT_BYTES} bytes"),
                fix: "Supply a smaller PDF within the extracted text budget.".to_owned(),
            });
        }
        self.remaining_output -= bytes;
        Ok(())
    }
}

fn extract_pdf_metadata(doc: &Document) -> Metadata {
    let mut title = None;
    let mut description = None;
    let mut meta = BTreeMap::new();

    if let Ok(info_obj) = doc.trailer.get(b"Info")
        && let Ok(info_dict) = resolve_dictionary(doc, info_obj)
    {
        title = info_string(doc, info_dict, b"Title");
        description = info_string(doc, info_dict, b"Subject");
        for (pdf_key, meta_key) in [
            (b"Author".as_slice(), "author"),
            (b"Subject".as_slice(), "subject"),
            (b"Keywords".as_slice(), "keywords"),
            (b"Creator".as_slice(), "creator"),
            (b"Producer".as_slice(), "producer"),
        ] {
            if let Some(val) = info_string(doc, info_dict, pdf_key) {
                meta.insert(meta_key.to_owned(), val);
            }
        }
    }

    Metadata {
        title,
        description,
        canonical: None,
        lang: None,
        open_graph: Vec::new(),
        twitter: Vec::new(),
        json_ld: Vec::new(),
        microdata: Vec::new(),
        meta,
    }
}

fn info_string(doc: &Document, dict: &Dictionary, key: &[u8]) -> Option<String> {
    let obj = dict.get(key).ok()?;
    let resolved = match obj {
        Object::Reference(id) => doc.get_object(*id).ok()?,
        other => other,
    };
    let bytes = resolved.as_str().ok()?;
    let decoded = decode_pdf_string_fallback(bytes);
    let trimmed = decoded.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
mod tests;
