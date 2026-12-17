//! Bounded offline PDF reader (`application/pdf`, spec #4755, #4853; ADR 0119).
//!
//! Pure over caller-supplied bytes: zero network I/O, zero filesystem I/O, zero
//! external references, zero active content, and zero OCR asset loading. Parses
//! each PDF once per document (`Row::PageDocumentParses`, zero `Row::PageParses`),
//! preserving `1..=N` page order, page status (`text`, `blank`, `scanned`,
//! `unreadable`), explicit omissions, optional per-page Markdown, and optional
//! reading-order layout blocks.

use std::collections::BTreeMap;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{
    ConvertFormats, ConvertInvalidReason, ConvertResult, ConvertUnsupportedReason,
    DocumentOmission, DocumentOmissionReason, DocumentPage, DocumentPageStatus, DocumentTextStatus,
    LayoutBlock, LayoutBlockKind,
};
use goodfetch_protocol::page::{FormatsRequest, Metadata, PageFormats};
use lopdf::content::Content;
use lopdf::{Dictionary, Document, Encoding, Error as LopdfError, LoadOptions, Object, ObjectId};
use serde_json::Map;

use crate::convert::ConvertError;

/// Maximum number of pages accepted in one PDF document.
pub const MAX_PDF_PAGES: usize = 2_000;

/// Aggregate decompressed stream budget across one PDF document (64 MiB).
pub const MAX_PDF_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

/// Maximum extracted UTF-8 text budget across one PDF document (16 MiB).
pub const MAX_PDF_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// Maximum Form XObject nesting depth while walking a page content stream.
const MAX_XOBJECT_DEPTH: usize = 8;

/// Default page height in PDF points (US Letter) when MediaBox/CropBox is absent.
const DEFAULT_PAGE_HEIGHT_PT: f64 = 792.0;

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
    let doc = Document::load_mem_with_options(bytes, options).map_err(map_load_error)?;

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
    let metadata = extract_pdf_metadata(&doc);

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

fn map_load_error(err: LopdfError) -> ConvertError {
    if is_limit_error(&err) {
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

fn is_limit_error(err: &LopdfError) -> bool {
    matches!(
        err,
        LopdfError::Decompress(lopdf::DecompressError::MemoryLimitExceeded { .. })
    )
}

struct ParseBudget {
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

    fn charge_decompressed(&mut self, bytes: usize) -> Result<(), ConvertError> {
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

#[derive(Clone, Debug)]
struct TextSpan {
    x_pt: f64,
    top_y_pt: f64,
    width_pt: f64,
    font_size_pt: f64,
    text: String,
}

enum RawPageOutcome {
    Parsed {
        spans: Vec<TextSpan>,
        has_visual_content: bool,
    },
    Unreadable(String),
}

fn extract_raw_page(
    doc: &Document,
    page_id: ObjectId,
    budget: &mut ParseBudget,
) -> Result<RawPageOutcome, ConvertError> {
    let Ok(page_dict) = doc.get_dictionary(page_id) else {
        return Ok(RawPageOutcome::Unreadable(
            "page dictionary is missing or invalid".to_owned(),
        ));
    };

    let page_height = page_height_pt(doc, page_dict);
    let content_bytes = match read_page_contents_strict(doc, page_dict, budget)? {
        Ok(bytes) => bytes,
        Err(detail) => return Ok(RawPageOutcome::Unreadable(detail)),
    };

    if content_bytes.is_empty() {
        return Ok(RawPageOutcome::Parsed {
            spans: Vec::new(),
            has_visual_content: false,
        });
    }

    let Ok(content) = Content::decode(&content_bytes) else {
        return Ok(RawPageOutcome::Unreadable(
            "page content stream could not be decoded".to_owned(),
        ));
    };

    let font_encodings = load_page_font_encodings(doc, page_id, budget)?;
    let xobjects = collect_page_xobjects(doc, page_id);

    let mut ctx = StreamInterpreter {
        doc,
        page_height,
        budget,
        spans: Vec::new(),
        has_visual_content: false,
        depth: 0,
    };

    if let Err(detail) = ctx.interpret(
        &content.operations,
        &font_encodings,
        &xobjects,
        Matrix::IDENTITY,
    )? {
        return Ok(RawPageOutcome::Unreadable(detail));
    }

    Ok(RawPageOutcome::Parsed {
        spans: ctx.spans,
        has_visual_content: ctx.has_visual_content,
    })
}

/// Strictly decompresses all `/Contents` streams of a page without falling back
/// to raw compressed bytes on stream corruption.
fn read_page_contents_strict(
    doc: &Document,
    page_dict: &Dictionary,
    budget: &mut ParseBudget,
) -> Result<Result<Vec<u8>, String>, ConvertError> {
    let Ok(contents_obj) = page_dict.get(b"Contents") else {
        return Ok(Ok(Vec::new()));
    };

    let mut stream_ids = Vec::new();
    let mut inline_streams = Vec::new();

    match contents_obj {
        Object::Reference(id) => match doc.get_object(*id) {
            Ok(Object::Stream(_)) => stream_ids.push(*id),
            Ok(Object::Array(items)) => {
                for item in items {
                    match item {
                        Object::Reference(sid) => stream_ids.push(*sid),
                        Object::Stream(stream) => inline_streams.push(stream),
                        _ => {
                            return Ok(Err(
                                "page /Contents array holds a non-stream entry".to_owned()
                            ));
                        }
                    }
                }
            }
            Ok(Object::Null) => return Ok(Ok(Vec::new())),
            _ => {
                return Ok(Err(
                    "page /Contents reference does not resolve to a stream".to_owned()
                ));
            }
        },
        Object::Array(items) => {
            for item in items {
                match item {
                    Object::Reference(sid) => stream_ids.push(*sid),
                    Object::Stream(stream) => inline_streams.push(stream),
                    _ => {
                        return Ok(Err(
                            "page /Contents array holds a non-stream entry".to_owned()
                        ));
                    }
                }
            }
        }
        Object::Stream(stream) => inline_streams.push(stream),
        Object::Null => return Ok(Ok(Vec::new())),
        _ => return Ok(Err("page /Contents has an unsupported type".to_owned())),
    }

    let mut combined = Vec::new();
    for sid in stream_ids {
        let Ok(Object::Stream(stream)) = doc.get_object(sid) else {
            return Ok(Err(format!(
                "page content stream object {} {} is missing or invalid",
                sid.0, sid.1
            )));
        };
        match decompress_stream_strict(stream, budget)? {
            Ok(data) => {
                if !combined.is_empty() {
                    combined.push(b'\n');
                }
                combined.extend_from_slice(&data);
            }
            Err(detail) => return Ok(Err(detail)),
        }
    }
    for stream in inline_streams {
        match decompress_stream_strict(stream, budget)? {
            Ok(data) => {
                if !combined.is_empty() {
                    combined.push(b'\n');
                }
                combined.extend_from_slice(&data);
            }
            Err(detail) => return Ok(Err(detail)),
        }
    }

    Ok(Ok(combined))
}

fn decompress_stream_strict(
    stream: &lopdf::Stream,
    budget: &mut ParseBudget,
) -> Result<Result<Vec<u8>, String>, ConvertError> {
    if stream.is_compressed() {
        match stream.decompressed_content_with_limit(budget.remaining_decompressed) {
            Ok(data) => {
                if data.is_empty()
                    && !stream.content.is_empty()
                    && !is_valid_empty_compressed_stream(stream)
                {
                    return Ok(Err(
                        "compressed content stream could not be decompressed".to_owned()
                    ));
                }
                budget.charge_decompressed(data.len())?;
                Ok(Ok(data))
            }
            Err(err) if is_limit_error(&err) => Err(ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                detail: format!("PDF content stream exceeded decompression limit: {err}"),
                fix: "Supply a smaller PDF within the decompression safety budget.".to_owned(),
            }),
            Err(err) => Ok(Err(format!("content stream failed to decompress: {err}"))),
        }
    } else {
        budget.charge_decompressed(stream.content.len())?;
        Ok(Ok(stream.content.clone()))
    }
}

/// Detects when `lopdf`'s lenient Flate/LZW decoder swallowed a stream error
/// and yielded zero bytes from non-empty compressed input.
fn is_valid_empty_compressed_stream(stream: &lopdf::Stream) -> bool {
    let Ok(filters) = stream.filters() else {
        return true;
    };
    let bytes = stream.content.as_slice();
    match filters.as_slice() {
        [b"FlateDecode" | b"Fl"] => {
            // Valid empty zlib stream (RFC 1950): valid CMF/FLG check + Adler-32(b"") == 1.
            let valid_zlib_empty = bytes.len() >= 8
                && (bytes[0] & 0x0F) == 8
                && (u16::from(bytes[0]) * 256 + u16::from(bytes[1])).is_multiple_of(31)
                && bytes.ends_with(&[0x00, 0x00, 0x00, 0x01]);
            // Valid empty raw deflate blocks.
            let valid_raw_empty = matches!(bytes, [0x03, 0x00] | [0x01, 0x00, 0x00, 0xFF, 0xFF]);
            valid_zlib_empty || valid_raw_empty
        }
        [b"LZWDecode" | b"LZW"] => bytes.len() <= 3,
        _ => true,
    }
}

fn load_page_font_encodings<'a>(
    doc: &'a Document,
    page_id: ObjectId,
    budget: &mut ParseBudget,
) -> Result<BTreeMap<Vec<u8>, Encoding<'a>>, ConvertError> {
    let mut out = BTreeMap::new();
    let Ok(fonts) = doc.get_page_fonts(page_id) else {
        return Ok(out);
    };
    for (name, font_dict) in fonts {
        match font_dict.get_font_encoding_with_limit(doc, budget.remaining_decompressed) {
            Ok(encoding) => {
                out.insert(name, encoding);
            }
            Err(err) if is_limit_error(&err) => {
                return Err(ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    detail: format!("PDF font encoding stream exceeded limit: {err}"),
                    fix: "Supply a smaller PDF within the decompression safety budget.".to_owned(),
                });
            }
            Err(_) => {}
        }
    }
    Ok(out)
}

fn load_dict_font_encodings<'a>(
    doc: &'a Document,
    resources: &'a Dictionary,
    budget: &mut ParseBudget,
) -> Result<BTreeMap<Vec<u8>, Encoding<'a>>, ConvertError> {
    let mut out = BTreeMap::new();
    let Ok(font_obj) = resources.get(b"Font") else {
        return Ok(out);
    };
    let Ok(font_dict) = resolve_dictionary(doc, font_obj) else {
        return Ok(out);
    };
    for (name, entry) in font_dict {
        let Ok(dict) = resolve_dictionary(doc, entry) else {
            continue;
        };
        match dict.get_font_encoding_with_limit(doc, budget.remaining_decompressed) {
            Ok(encoding) => {
                out.insert(name.clone(), encoding);
            }
            Err(err) if is_limit_error(&err) => {
                return Err(ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    detail: format!("PDF XObject font encoding exceeded limit: {err}"),
                    fix: "Supply a smaller PDF within the decompression safety budget.".to_owned(),
                });
            }
            Err(_) => {}
        }
    }
    Ok(out)
}

fn collect_page_xobjects(doc: &Document, page_id: ObjectId) -> BTreeMap<Vec<u8>, ObjectId> {
    let mut map = BTreeMap::new();
    let Ok((maybe_dict, resource_ids)) = doc.get_page_resources(page_id) else {
        return map;
    };
    if let Some(dict) = maybe_dict {
        collect_xobjects_from_resources(doc, dict, &mut map);
    }
    for id in resource_ids {
        if let Ok(dict) = doc.get_dictionary(id) {
            collect_xobjects_from_resources(doc, dict, &mut map);
        }
    }
    map
}

fn collect_xobjects_from_resources(
    doc: &Document,
    resources: &Dictionary,
    out: &mut BTreeMap<Vec<u8>, ObjectId>,
) {
    let Ok(xobj) = resources.get(b"XObject") else {
        return;
    };
    let Ok(xobj_dict) = resolve_dictionary(doc, xobj) else {
        return;
    };
    for (name, value) in xobj_dict {
        if let Ok(id) = value.as_reference() {
            out.entry(name.clone()).or_insert(id);
        }
    }
}

fn resolve_dictionary<'a>(doc: &'a Document, obj: &'a Object) -> Result<&'a Dictionary, ()> {
    match obj {
        Object::Dictionary(dict) => Ok(dict),
        Object::Reference(id) => doc.get_dictionary(*id).map_err(|_| ()),
        _ => Err(()),
    }
}

fn page_height_pt(doc: &Document, page_dict: &Dictionary) -> f64 {
    for key in [b"CropBox".as_slice(), b"MediaBox".as_slice()] {
        if let Some(height) = box_height_pt(doc, page_dict, key) {
            return height;
        }
    }
    // Check inherited MediaBox from parent /Pages tree.
    let mut current = page_dict;
    for _ in 0..16 {
        let Ok(parent_ref) = current.get(b"Parent").and_then(Object::as_reference) else {
            break;
        };
        let Ok(parent_dict) = doc.get_dictionary(parent_ref) else {
            break;
        };
        if let Some(height) = box_height_pt(doc, parent_dict, b"MediaBox") {
            return height;
        }
        current = parent_dict;
    }
    DEFAULT_PAGE_HEIGHT_PT
}

fn box_height_pt(doc: &Document, dict: &Dictionary, key: &[u8]) -> Option<f64> {
    let obj = dict.get(key).ok()?;
    let arr = match obj {
        Object::Array(arr) => arr,
        Object::Reference(id) => doc.get_object(*id).ok()?.as_array().ok()?,
        _ => return None,
    };
    if arr.len() != 4 {
        return None;
    }
    let y0 = obj_as_f64(&arr[1])?;
    let y1 = obj_as_f64(&arr[3])?;
    let height = (y1 - y0).abs();
    (height > 1.0 && height.is_finite()).then_some(height)
}

fn obj_as_f64(obj: &Object) -> Option<f64> {
    match obj {
        Object::Integer(v) => Some(f64::from(i32::try_from(*v).unwrap_or(0))),
        Object::Real(v) => Some(f64::from(*v)),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug)]
struct Matrix {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    e: f64,
    f: f64,
}

impl Matrix {
    const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    fn from_operands(ops: &[Object]) -> Option<Self> {
        if ops.len() < 6 {
            return None;
        }
        Some(Self {
            a: obj_as_f64(&ops[0])?,
            b: obj_as_f64(&ops[1])?,
            c: obj_as_f64(&ops[2])?,
            d: obj_as_f64(&ops[3])?,
            e: obj_as_f64(&ops[4])?,
            f: obj_as_f64(&ops[5])?,
        })
    }

    fn mul(self, rhs: Self) -> Self {
        Self {
            a: self.a * rhs.a + self.b * rhs.c,
            b: self.a * rhs.b + self.b * rhs.d,
            c: self.c * rhs.a + self.d * rhs.c,
            d: self.c * rhs.b + self.d * rhs.d,
            e: self.e * rhs.a + self.f * rhs.c + rhs.e,
            f: self.e * rhs.b + self.f * rhs.d + rhs.f,
        }
    }

    fn translate(tx: f64, ty: f64) -> Self {
        Self {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            e: tx,
            f: ty,
        }
    }

    fn scale_y(self) -> f64 {
        let s = self.c.hypot(self.d);
        if s > 0.001 && s.is_finite() { s } else { 1.0 }
    }
}

#[derive(Clone)]
struct GraphicsState {
    ctm: Matrix,
    font_name: Option<Vec<u8>>,
    font_size: f64,
    leading: f64,
    horizontal_scale: f64,
}

impl GraphicsState {
    const fn new(ctm: Matrix) -> Self {
        Self {
            ctm,
            font_name: None,
            font_size: 12.0,
            leading: 0.0,
            horizontal_scale: 1.0,
        }
    }
}

struct StreamInterpreter<'a, 'b> {
    doc: &'a Document,
    page_height: f64,
    budget: &'b mut ParseBudget,
    spans: Vec<TextSpan>,
    has_visual_content: bool,
    depth: usize,
}

impl<'a> StreamInterpreter<'a, '_> {
    fn interpret(
        &mut self,
        operations: &[lopdf::content::Operation],
        fonts: &BTreeMap<Vec<u8>, Encoding<'a>>,
        xobjects: &BTreeMap<Vec<u8>, ObjectId>,
        initial_ctm: Matrix,
    ) -> Result<Result<(), String>, ConvertError> {
        let mut stack: Vec<GraphicsState> = Vec::new();
        let mut gs = GraphicsState::new(initial_ctm);
        let mut tm = Matrix::IDENTITY;
        let mut tlm = Matrix::IDENTITY;

        for op in operations {
            match op.operator.as_str() {
                "q" => {
                    if stack.len() < 64 {
                        stack.push(gs.clone());
                    }
                }
                "Q" => {
                    if let Some(prev) = stack.pop() {
                        gs = prev;
                    }
                }
                "cm" => {
                    if let Some(m) = Matrix::from_operands(&op.operands) {
                        gs.ctm = m.mul(gs.ctm);
                    }
                }
                "BT" => {
                    tm = Matrix::IDENTITY;
                    tlm = Matrix::IDENTITY;
                }
                "ET" => {}
                "Tf" => {
                    if op.operands.len() >= 2 {
                        if let Ok(name) = op.operands[0].as_name() {
                            gs.font_name = Some(name.to_vec());
                        }
                        if let Some(size) = obj_as_f64(&op.operands[1])
                            && size.abs() > 0.01
                        {
                            gs.font_size = size.abs();
                        }
                    }
                }
                "TL" => {
                    if let Some(leading) = op.operands.first().and_then(obj_as_f64) {
                        gs.leading = leading;
                    }
                }
                "Tz" => {
                    if let Some(scale) = op.operands.first().and_then(obj_as_f64)
                        && scale > 0.0
                    {
                        gs.horizontal_scale = scale / 100.0;
                    }
                }
                "Tm" => {
                    if let Some(m) = Matrix::from_operands(&op.operands) {
                        tm = m;
                        tlm = m;
                    }
                }
                "Td" => {
                    if op.operands.len() >= 2
                        && let (Some(tx), Some(ty)) =
                            (obj_as_f64(&op.operands[0]), obj_as_f64(&op.operands[1]))
                    {
                        tlm = Matrix::translate(tx, ty).mul(tlm);
                        tm = tlm;
                    }
                }
                "TD" => {
                    if op.operands.len() >= 2
                        && let (Some(tx), Some(ty)) =
                            (obj_as_f64(&op.operands[0]), obj_as_f64(&op.operands[1]))
                    {
                        gs.leading = -ty;
                        tlm = Matrix::translate(tx, ty).mul(tlm);
                        tm = tlm;
                    }
                }
                "T*" => {
                    tlm = Matrix::translate(0.0, -gs.leading).mul(tlm);
                    tm = tlm;
                }
                "Tj" => {
                    if let Some(Object::String(bytes, _)) = op.operands.first() {
                        let decoded = decode_pdf_text(bytes, gs.font_name.as_deref(), fonts);
                        self.push_span(&gs, &mut tm, decoded);
                    }
                }
                "'" => {
                    tlm = Matrix::translate(0.0, -gs.leading).mul(tlm);
                    tm = tlm;
                    if let Some(Object::String(bytes, _)) = op.operands.first() {
                        let decoded = decode_pdf_text(bytes, gs.font_name.as_deref(), fonts);
                        self.push_span(&gs, &mut tm, decoded);
                    }
                }
                "\"" => {
                    tlm = Matrix::translate(0.0, -gs.leading).mul(tlm);
                    tm = tlm;
                    if let Some(Object::String(bytes, _)) = op.operands.get(2) {
                        let decoded = decode_pdf_text(bytes, gs.font_name.as_deref(), fonts);
                        self.push_span(&gs, &mut tm, decoded);
                    }
                }
                "TJ" => {
                    if let Some(Object::Array(items)) = op.operands.first() {
                        let mut text = String::new();
                        for item in items {
                            match item {
                                Object::String(bytes, _) => {
                                    text.push_str(&decode_pdf_text(
                                        bytes,
                                        gs.font_name.as_deref(),
                                        fonts,
                                    ));
                                }
                                Object::Integer(adj) if *adj <= -120 => {
                                    if !text.ends_with(' ') && !text.is_empty() {
                                        text.push(' ');
                                    }
                                }
                                Object::Real(adj) if *adj <= -120.0 => {
                                    if !text.ends_with(' ') && !text.is_empty() {
                                        text.push(' ');
                                    }
                                }
                                _ => {}
                            }
                        }
                        self.push_span(&gs, &mut tm, text);
                    }
                }
                "Do" => {
                    if let Some(Ok(name)) = op.operands.first().map(Object::as_name)
                        && let Some(&xobj_id) = xobjects.get(name)
                        && let Err(detail) = self.invoke_xobject(xobj_id, gs.ctm, fonts)?
                    {
                        return Ok(Err(detail));
                    }
                }
                "BI" | "ID" | "EI" | "S" | "s" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*"
                | "sh" => {
                    self.has_visual_content = true;
                }
                _ => {}
            }
        }
        Ok(Ok(()))
    }

    fn push_span(&mut self, gs: &GraphicsState, tm: &mut Matrix, text: String) {
        if text.is_empty() {
            return;
        }
        let world = tm.mul(gs.ctm);
        let eff_size = (gs.font_size * world.scale_y()).clamp(1.0, 200.0);
        let char_count = f64::from(u32::try_from(text.chars().count()).unwrap_or(u32::MAX));
        let est_width = (char_count * eff_size * 0.52 * gs.horizontal_scale).max(1.0);
        let top_y = (self.page_height - world.f).max(0.0);

        self.spans.push(TextSpan {
            x_pt: world.e,
            top_y_pt: top_y,
            width_pt: est_width,
            font_size_pt: eff_size,
            text,
        });

        // Advance text matrix horizontally by estimated advance in text space.
        let advance_text_space = char_count * gs.font_size * 0.52 * gs.horizontal_scale;
        tm.e += advance_text_space * tm.a;
        tm.f += advance_text_space * tm.b;
    }

    fn invoke_xobject(
        &mut self,
        xobj_id: ObjectId,
        ctm: Matrix,
        parent_fonts: &BTreeMap<Vec<u8>, Encoding<'a>>,
    ) -> Result<Result<(), String>, ConvertError> {
        let Ok(Object::Stream(stream)) = self.doc.get_object(xobj_id) else {
            return Ok(Ok(()));
        };
        let subtype = stream
            .dict
            .get(b"Subtype")
            .ok()
            .and_then(|obj| obj.as_name().ok());
        match subtype {
            Some(b"Image") => {
                self.has_visual_content = true;
                Ok(Ok(()))
            }
            Some(b"Form") => {
                if self.depth >= MAX_XOBJECT_DEPTH {
                    return Ok(Ok(()));
                }
                let data = match decompress_stream_strict(stream, self.budget)? {
                    Ok(data) => data,
                    Err(detail) => return Ok(Err(detail)),
                };
                let Ok(content) = Content::decode(&data) else {
                    return Ok(Err(
                        "Form XObject content stream failed to decode".to_owned()
                    ));
                };
                let form_matrix = stream
                    .dict
                    .get(b"Matrix")
                    .ok()
                    .and_then(|obj| obj.as_array().ok())
                    .and_then(|arr| Matrix::from_operands(arr))
                    .unwrap_or(Matrix::IDENTITY);
                let next_ctm = form_matrix.mul(ctm);

                let mut form_fonts = BTreeMap::new();
                let mut form_xobjects = BTreeMap::new();
                if let Ok(res_obj) = stream.dict.get(b"Resources")
                    && let Ok(res_dict) = resolve_dictionary(self.doc, res_obj)
                {
                    form_fonts = load_dict_font_encodings(self.doc, res_dict, self.budget)?;
                    collect_xobjects_from_resources(self.doc, res_dict, &mut form_xobjects);
                }

                self.depth += 1;
                let res = if form_fonts.is_empty() {
                    self.interpret(&content.operations, parent_fonts, &form_xobjects, next_ctm)
                } else {
                    self.interpret(&content.operations, &form_fonts, &form_xobjects, next_ctm)
                };
                self.depth -= 1;
                res
            }
            _ => Ok(Ok(())),
        }
    }
}

fn decode_pdf_text(
    bytes: &[u8],
    font_name: Option<&[u8]>,
    fonts: &BTreeMap<Vec<u8>, Encoding<'_>>,
) -> String {
    if let Some(name) = font_name
        && let Some(encoding) = fonts.get(name)
        && let Ok(decoded) = Document::decode_text(encoding, bytes)
    {
        return decoded;
    }
    decode_pdf_string_fallback(bytes)
}

fn decode_pdf_string_fallback(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if let Ok(utf8) = std::str::from_utf8(bytes) {
        return utf8.to_owned();
    }
    encoding_rs::WINDOWS_1252.decode(bytes).0.into_owned()
}

fn compute_body_font_size(pages: &[(u32, RawPageOutcome)]) -> f64 {
    let mut histogram: BTreeMap<u32, usize> = BTreeMap::new();
    for (_, outcome) in pages {
        if let RawPageOutcome::Parsed { spans, .. } = outcome {
            for span in spans {
                let len = span.text.trim().chars().count();
                if len == 0 {
                    continue;
                }
                let bucket = to_centipt_u32(span.font_size_pt);
                *histogram.entry(bucket).or_insert(0) += len;
            }
        }
    }
    histogram
        .into_iter()
        .max_by_key(|(_, chars)| *chars)
        .map_or(12.0, |(centipt, _)| f64::from(centipt) / 100.0)
}

#[derive(Clone, Debug)]
struct TextLine {
    x_pt: f64,
    top_y_pt: f64,
    right_pt: f64,
    font_size_pt: f64,
    text: String,
}

fn build_layout_blocks(page_num: u32, spans: &[TextSpan], body_font_size: f64) -> Vec<LayoutBlock> {
    let mut visible: Vec<&TextSpan> = spans
        .iter()
        .filter(|span| !span.text.trim().is_empty())
        .collect();
    if visible.is_empty() {
        return Vec::new();
    }

    // Sort top-to-bottom (y ascending), then left-to-right (x ascending).
    visible.sort_by(|a, b| {
        let y_tol = (a.font_size_pt.min(b.font_size_pt) * 0.45).max(2.0);
        if (a.top_y_pt - b.top_y_pt).abs() <= y_tol {
            a.x_pt.total_cmp(&b.x_pt)
        } else {
            a.top_y_pt.total_cmp(&b.top_y_pt)
        }
    });

    // Merge spans on the same horizontal line.
    let mut lines: Vec<TextLine> = Vec::new();
    for span in visible {
        let span_text = normalize_span_text(&span.text);
        if span_text.is_empty() {
            continue;
        }
        let span_right = span.x_pt + span.width_pt;
        if let Some(last) = lines.last_mut() {
            let y_tol = (last.font_size_pt.min(span.font_size_pt) * 0.45).max(2.0);
            if (span.top_y_pt - last.top_y_pt).abs() <= y_tol && span.x_pt >= last.x_pt - 2.0 {
                let gap = span.x_pt - last.right_pt;
                let needs_space = gap > (span.font_size_pt * 0.18).max(1.5)
                    && !last.text.ends_with(' ')
                    && !span_text.starts_with(' ');
                if needs_space {
                    last.text.push(' ');
                }
                last.text.push_str(&span_text);
                last.right_pt = last.right_pt.max(span_right);
                last.font_size_pt = last.font_size_pt.max(span.font_size_pt);
                continue;
            }
        }
        lines.push(TextLine {
            x_pt: span.x_pt,
            top_y_pt: span.top_y_pt,
            right_pt: span_right,
            font_size_pt: span.font_size_pt,
            text: span_text,
        });
    }

    // Group lines into reading-order blocks.
    let mut grouped: Vec<Vec<TextLine>> = Vec::new();
    for line in lines {
        let start_new = match grouped.last().and_then(|group| group.last()) {
            None => true,
            Some(prev) => {
                let line_height = prev.font_size_pt.max(line.font_size_pt).max(8.0);
                let vertical_gap = (line.top_y_pt - prev.top_y_pt).abs();
                let font_jump = (line.font_size_pt - prev.font_size_pt).abs() > 1.5;
                let heading_transition = is_heading_font(prev.font_size_pt, body_font_size)
                    != is_heading_font(line.font_size_pt, body_font_size);
                vertical_gap > line_height * 1.65 || font_jump || heading_transition
            }
        };
        if start_new {
            grouped.push(vec![line]);
        } else if let Some(group) = grouped.last_mut() {
            group.push(line);
        }
    }

    let mut blocks = Vec::with_capacity(grouped.len());
    for (idx, group) in grouped.into_iter().enumerate() {
        let min_x = group.iter().map(|l| l.x_pt).fold(f64::INFINITY, f64::min);
        let max_right = group
            .iter()
            .map(|l| l.right_pt)
            .fold(f64::NEG_INFINITY, f64::max);
        let top_y = group
            .iter()
            .map(|l| l.top_y_pt)
            .fold(f64::INFINITY, f64::min);
        let bottom_y = group
            .iter()
            .map(|l| l.top_y_pt + l.font_size_pt)
            .fold(f64::NEG_INFINITY, f64::max);
        let max_font = group.iter().map(|l| l.font_size_pt).fold(0.0_f64, f64::max);
        let text = group
            .iter()
            .map(|l| l.text.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if text.is_empty() {
            continue;
        }
        let kind = if is_heading_font(max_font, body_font_size) && text.chars().count() <= 160 {
            LayoutBlockKind::Heading
        } else {
            LayoutBlockKind::Paragraph
        };
        blocks.push(LayoutBlock {
            page: page_num,
            index: u32::try_from(idx).unwrap_or(u32::MAX),
            x_centipt: to_centipt_i32(min_x),
            y_centipt: to_centipt_i32(top_y),
            width_centipt: to_centipt_u32((max_right - min_x).max(0.0)),
            height_centipt: to_centipt_u32((bottom_y - top_y).max(max_font)),
            font_size_centipt: Some(to_centipt_u32(max_font)),
            kind,
            text,
        });
    }
    blocks
}

fn is_heading_font(font_size_pt: f64, body_font_size_pt: f64) -> bool {
    font_size_pt >= (body_font_size_pt * 1.25).max(body_font_size_pt + 2.0)
}

fn normalize_span_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_space = false;
    for ch in raw.chars() {
        if ch == '\0' {
            continue;
        }
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(ch);
            last_space = false;
        }
    }
    out.trim().to_owned()
}

fn render_blocks_text(blocks: &[LayoutBlock]) -> String {
    blocks
        .iter()
        .map(|block| block.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn render_blocks_markdown(blocks: &[LayoutBlock], body_font_size_pt: f64) -> String {
    blocks
        .iter()
        .map(|block| match block.kind {
            LayoutBlockKind::Heading => {
                let font_pt = block
                    .font_size_centipt
                    .map_or(body_font_size_pt, |c| f64::from(c) / 100.0);
                if font_pt >= body_font_size_pt * 1.55 {
                    format!("# {}", block.text)
                } else {
                    format!("## {}", block.text)
                }
            }
            LayoutBlockKind::Paragraph => block.text.clone(),
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "clamped to i32::MIN..=i32::MAX before conversion"
)]
fn to_centipt_i32(pt: f64) -> i32 {
    if !pt.is_finite() {
        return 0;
    }
    let scaled = (pt * 100.0).round();
    scaled.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped to 0.0..=u32::MAX before conversion"
)]
fn to_centipt_u32(pt: f64) -> u32 {
    if !pt.is_finite() || pt <= 0.0 {
        return 0;
    }
    let scaled = (pt * 100.0).round();
    scaled.clamp(0.0, f64::from(u32::MAX)) as u32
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
