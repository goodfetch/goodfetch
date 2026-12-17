//! Bounded offline PDF reader (`application/pdf`, spec #4755, #4853; ADR 0119).
//!
//! Pure over caller-supplied bytes: zero network I/O, zero filesystem I/O, zero
//! external references, zero active content, and zero OCR asset loading. Parses
//! each PDF once per document (`Row::PageDocumentParses`, zero `Row::PageParses`),
//! preserving `1..=N` page order, page status (`text`, `blank`, `scanned`,
//! `unreadable`), explicit omissions, optional per-page Markdown, and optional
//! reading-order layout blocks.

mod cmap;
mod decompress;
mod layout;
mod objstm;
mod preflight;
mod raw_lex;
mod resources;
mod stream;
mod text_decode;
mod tokens;
mod xref;

use std::cell::Cell;
use std::collections::BTreeMap;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{
    ConvertFormats, ConvertInvalidReason, ConvertResult, ConvertUnsupportedReason,
    DocumentOmission, DocumentOmissionReason, DocumentPage, DocumentPageStatus, DocumentTextStatus,
    LayoutBlock,
};
use goodfetch_protocol::page::passages::{
    ExtractionIdentity, PassageInvalidDetails, PassageRef, PassageRejectionReason,
    PassageSelection, ResolvedPassage,
};
use goodfetch_protocol::page::{FormatsRequest, Metadata, PageFormats};
use lopdf::{Dictionary, Document, Error as LopdfError, LoadOptions, Object};
use serde_json::Map;

use self::decompress::{ByteBudget, decompress_stream_bounded, is_limit_error};
use self::layout::{
    build_layout_blocks, compute_body_font_size, render_blocks_markdown, render_blocks_text,
};
use self::objstm::validate_objstm_bytes;
use self::preflight::{MAX_PDF_TOTAL_OBJECTS, preflight_pdf_bytes};
use self::resources::{DocumentCaches, resolve_dictionary};
use self::stream::{RawPageOutcome, extract_raw_page};
use self::text_decode::decode_pdf_string_fallback_truncated;
use crate::convert_error::ConvertError;
use crate::passages::{
    self, CanonicalExtraction, canonical_from_pages, extract_passages_with_selection,
    links::number_markdown_links, reader_extraction_identity, resolve_in_canonical, source_sha256,
};

/// Maximum number of pages accepted in one PDF document.
pub const MAX_PDF_PAGES: usize = 2_000;

/// Aggregate decompressed stream budget across one PDF document (64 MiB).
pub const MAX_PDF_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

/// Maximum extracted UTF-8 text budget across one PDF document (16 MiB).
pub const MAX_PDF_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// Per-stream decompression ceiling for `XRef` / `ObjStm` streams during initial
/// PDF loading (2 MiB); aggregate `ObjStm` decompression is also charged
/// against [`MAX_PDF_DECOMPRESSED_BYTES`].
pub(super) const MAX_PDF_LOAD_STREAM_BYTES: usize = 2 * 1024 * 1024;

/// Maximum number of compressed object streams (`ObjStm`) loaded in one PDF.
const MAX_PDF_OBJSTM_COUNT: usize = 256;

/// Maximum total Form `XObject` invocations across one PDF document.
const MAX_PDF_XOBJECT_INVOCATIONS: usize = 4_096;

/// Maximum total content-stream operations interpreted across one PDF document.
const MAX_PDF_OPERATIONS: usize = 2_000_000;

/// Maximum total content-stream tokens scanned across one PDF document.
const MAX_PDF_TOKENS: usize = 4_000_000;

/// Maximum cumulative content-stream bytes scanned across pages and repeated
/// Form `XObject` invocations in one PDF document (64 MiB).
const MAX_PDF_SCANNED_CONTENT_BYTES: usize = 64 * 1024 * 1024;

/// Maximum total `/Contents` stream entries across one PDF document.
const MAX_PDF_CONTENTS_TOTAL: usize = 16_384;

/// Maximum total `/Font` and `/XObject` resource entries collected across one PDF.
const MAX_PDF_RESOURCES_TOTAL: usize = 65_536;

/// Maximum decoded UTF-8 byte length for each `/Info` metadata string (64 KiB).
const MAX_PDF_INFO_STRING_BYTES: usize = 64 * 1024;

/// Maximum total extracted [`TextSpan`] records kept in memory for one PDF.
const MAX_PDF_SPANS: usize = 500_000;

/// Canonical MIME type essence for PDF documents.
pub const PDF_CONTENT_TYPE: &str = "application/pdf";

/// Canonical extractor name identifying Goodfetch's offline PDF reader in
/// passage [`ExtractionIdentity`] values (spec #4757, ticket #4865).
pub const PDF_EXTRACTOR_NAME: &str = "pdf_reader";

/// Version string of Goodfetch's offline PDF reader rules for passage
/// citations (spec #4757, ticket #4865).
pub const PDF_EXTRACTOR_VERSION: &str = "1";

/// Canonical [`ExtractionIdentity`] for Goodfetch's offline PDF reader (#4865).
#[must_use]
pub fn pdf_extraction_identity() -> ExtractionIdentity {
    reader_extraction_identity(PDF_EXTRACTOR_NAME, PDF_EXTRACTOR_VERSION)
}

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

    let (doc, load_decompressed_bytes) = load_pdf_bounded(bytes)?;

    if doc.is_encrypted() {
        return Err(ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            detail: "PDF is encrypted and cannot be read without a key".to_owned(),
            fix: "Supply an unencrypted PDF or decrypt it before converting.".to_owned(),
        });
    }

    let mut page_ids = Vec::new();
    for page_id in doc.page_iter() {
        if page_ids.len() >= MAX_PDF_PAGES {
            return Err(ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                detail: format!(
                    "PDF has more than {MAX_PDF_PAGES} pages, exceeding the {MAX_PDF_PAGES}-page limit"
                ),
                fix: format!("Supply a PDF with at most {MAX_PDF_PAGES} pages."),
            });
        }
        page_ids.push(page_id);
    }
    if page_ids.is_empty() {
        return Err(ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            detail: "PDF contains no readable pages".to_owned(),
            fix: "Supply a valid PDF with at least one page.".to_owned(),
        });
    }

    let mut budget = ParseBudget::new(MAX_PDF_DECOMPRESSED_BYTES, MAX_PDF_OUTPUT_BYTES);
    budget.charge_decompressed(load_decompressed_bytes)?;
    let mut caches = DocumentCaches::default();
    let mut raw_pages = Vec::with_capacity(page_ids.len());
    for (idx, page_id) in page_ids.into_iter().enumerate() {
        let page_num = u32::try_from(idx + 1).unwrap_or(u32::MAX);
        let outcome = extract_raw_page(&doc, page_id, &mut budget, &mut caches)?;
        raw_pages.push((page_num, outcome));
    }

    let body_font_size = compute_body_font_size(&raw_pages);
    let metadata = extract_pdf_metadata(&doc, &mut budget)?;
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
            "CSS `fields` apply only to HTML documents; omit `fields` for PDF inputs.",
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
/// `contacts`) are requested on a PDF.
pub fn validate_pdf_page_formats(request: &FormatsRequest) -> Result<(), ConvertError> {
    if request.ocr.is_some() {
        return Err(ocr_unavailable_error());
    }
    if request.html.is_some() {
        return Err(incompatible_pdf_format(
            "PDF documents have no HTML/DOM representation; request `markdown`, `text`, `per_page_markdown`, `layout`, `metadata`, or `passages` without `html`.",
        ));
    }
    if request.links.is_some()
        || request.images.is_some()
        || request.media.is_some()
        || request.tables.is_some()
        || request.contacts.is_some()
    {
        return Err(incompatible_pdf_format(
            "PDF `page.formats` supports `markdown`, `text`, `per_page_markdown`, `layout`, `metadata`, and `passages`; omit HTML-only formats (`html`, `links`, `images`, `media`, `tables`, `contacts`).",
        ));
    }
    Ok(())
}

/// Projects a [`ParsedPdf`] into a [`PageFormats`] answer for `page.formats`
/// without passage provenance options.
///
/// Plain output (`markdown`, `text`, `per_page_markdown`, `layout`, `metadata`)
/// performs zero SHA-256 fingerprinting, passage segmentation, or tokenization.
///
/// # Errors
///
/// Returns [`ConvertError::Unsupported`] when `request` names incompatible
/// formats or unavailable OCR, or [`ConvertError::PassageInvalid`] if
/// `request.passages` is requested without observed source bytes.
pub fn pdf_page_formats(
    parsed: &ParsedPdf,
    request: &FormatsRequest,
    url: &str,
) -> Result<PageFormats, ConvertError> {
    pdf_page_formats_with_options(parsed, None, request, None, None, url)
}

/// Projects a [`ParsedPdf`] into a [`PageFormats`] answer for `page.formats`
/// with optional passage provenance, citation resolution, and local selection
/// / token budgeting (spec #4757, ticket #4865).
///
/// Computes `source_sha256` on demand from `raw_bytes` ONLY when `passages`,
/// `selection`, or `resolve` are requested; plain output never hashes or copies
/// raw PDF bytes and never loads a tokenizer.
///
/// # Errors
///
/// Returns [`ConvertError::Unsupported`] when `request` names incompatible
/// formats or unavailable OCR, or [`ConvertError::PassageInvalid`] when source
/// evidence is missing or `resolve` fails verification.
pub fn pdf_page_formats_with_options(
    parsed: &ParsedPdf,
    raw_bytes: Option<&[u8]>,
    request: &FormatsRequest,
    resolve: Option<&PassageRef>,
    selection: Option<&PassageSelection>,
    url: &str,
) -> Result<PageFormats, ConvertError> {
    validate_pdf_page_formats(request)?;

    let include_per_page_markdown = request.per_page_markdown.is_some();
    let include_layout = request.layout.is_some();
    let wants_passages = request.passages.is_some() || selection.is_some();
    let needs_provenance = wants_passages || resolve.is_some();

    let (passages_out, resolved_out) = if needs_provenance {
        let bytes = raw_bytes.ok_or_else(missing_pdf_source_evidence)?;
        let canonical = parsed.canonical_extraction();
        let source_digest = source_sha256(bytes);
        let extraction = pdf_extraction_identity();
        let passages_out = wants_passages.then(|| {
            extract_passages_with_selection(
                &canonical,
                source_digest.clone(),
                extraction.clone(),
                selection,
            )
        });
        let resolved_out = match resolve {
            Some(citation) => Some(
                resolve_in_canonical(citation, &canonical, &source_digest, extraction)
                    .map_err(ConvertError::PassageInvalid)?,
            ),
            None => None,
        };
        (passages_out, resolved_out)
    } else {
        (None, None)
    };

    let markdown = request.markdown.map(|format| {
        if format.numbered_links() {
            number_markdown_links(&parsed.combined_markdown)
        } else {
            parsed.combined_markdown.clone()
        }
    });

    Ok(PageFormats {
        url: url.to_owned(),
        base_url: url.to_owned(),
        main_content: None,
        markdown,
        html: None,
        text: request.text.map(|_| parsed.combined_text.clone()),
        links: None,
        images: None,
        media: None,
        tables: None,
        metadata: request.metadata.map(|_| parsed.metadata.clone()),
        contacts: None,
        passages: passages_out,
        resolved: resolved_out,
        text_status: Some(parsed.text_status),
        pages: Some(parsed.project_pages(include_per_page_markdown, include_layout)),
        omissions: (!parsed.omissions.is_empty()).then(|| parsed.omissions.clone()),
    })
}

/// Resolves `citation` against an authorized, already-parsed PDF and its
/// observed raw bytes without network I/O or re-parsing (#4865).
///
/// # Errors
///
/// Returns [`ConvertError::PassageInvalid`] when source evidence is missing,
/// the source digest changed, extraction rules differ, the UTF-8 byte range is
/// invalid or bisects a character, the range crosses unavailable content, the
/// cited page does not match, or the excerpt differs.
pub fn resolve_pdf_passage(
    parsed: &ParsedPdf,
    raw_bytes: Option<&[u8]>,
    citation: &PassageRef,
) -> Result<ResolvedPassage, ConvertError> {
    let bytes = raw_bytes.ok_or_else(missing_pdf_source_evidence)?;
    let canonical = parsed.canonical_extraction();
    let source_digest = source_sha256(bytes);
    resolve_in_canonical(
        citation,
        &canonical,
        &source_digest,
        pdf_extraction_identity(),
    )
    .map_err(ConvertError::PassageInvalid)
}

fn missing_pdf_source_evidence() -> ConvertError {
    ConvertError::PassageInvalid(PassageInvalidDetails {
        reason: PassageRejectionReason::UnavailableContent,
        message: "observed PDF source bytes are unavailable; passage provenance requires authorized caller-supplied source evidence without fetching".to_owned(),
    })
}

impl ParsedPdf {
    /// Builds the canonical paginated Markdown representation for passage
    /// extraction and citation resolution, preserving original `1..=N` page
    /// numbers across blank, scanned, and unreadable pages (#4865).
    ///
    /// Invoked strictly on demand when passages, selection, or citation
    /// resolution are requested.
    #[must_use]
    pub fn canonical_extraction(&self) -> CanonicalExtraction {
        let mut pages = Vec::with_capacity(self.pages.len());
        for page in &self.pages {
            match page.status {
                DocumentPageStatus::Text => {
                    if let Some(markdown) = page.markdown.as_deref() {
                        pages.push(passages::DocumentPage::Available {
                            page: page.page,
                            markdown,
                        });
                    }
                }
                DocumentPageStatus::Scanned => {
                    pages.push(passages::DocumentPage::Unavailable {
                        page: page.page,
                        reason: "scanned_no_selectable_text",
                    });
                }
                DocumentPageStatus::Unreadable => {
                    pages.push(passages::DocumentPage::Unavailable {
                        page: page.page,
                        reason: "unreadable_page",
                    });
                }
                DocumentPageStatus::Blank => {}
            }
        }
        canonical_from_pages(&pages)
    }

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

#[derive(Clone, Copy)]
struct LoadObjStmState {
    remaining_decompressed: usize,
    charged_decompressed: usize,
    objstm_count: usize,
    object_count: usize,
    objstm_objects: usize,
    total_raw_stream_bytes: usize,
    exceeded: bool,
}

impl LoadObjStmState {
    const fn new(max_decompressed: usize) -> Self {
        Self {
            remaining_decompressed: max_decompressed,
            charged_decompressed: 0,
            objstm_count: 0,
            object_count: 0,
            objstm_objects: 0,
            total_raw_stream_bytes: 0,
            exceeded: false,
        }
    }
}

impl ByteBudget for LoadObjStmState {
    fn remaining(&self) -> usize {
        self.remaining_decompressed
    }

    fn charge(&mut self, bytes: usize) -> Result<(), ConvertError> {
        if bytes > self.remaining_decompressed {
            self.exceeded = true;
            return Err(ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                detail: format!(
                    "PDF object stream decompression exceeded {MAX_PDF_DECOMPRESSED_BYTES} bytes"
                ),
                fix: "Supply a smaller or less deeply compressed PDF.".to_owned(),
            });
        }
        self.remaining_decompressed -= bytes;
        self.charged_decompressed += bytes;
        Ok(())
    }
}

thread_local! {
    static LOAD_OBJSTM_STATE: Cell<Option<LoadObjStmState>> = const { Cell::new(None) };
}

struct LoadObjStmGuard;

impl LoadObjStmGuard {
    fn install(max_decompressed: usize) -> Self {
        LOAD_OBJSTM_STATE.with(|cell| cell.set(Some(LoadObjStmState::new(max_decompressed))));
        Self
    }

    fn finish(self) -> LoadObjStmState {
        let state = LOAD_OBJSTM_STATE
            .with(|cell| cell.replace(None))
            .unwrap_or_else(|| LoadObjStmState::new(0));
        std::mem::forget(self);
        state
    }
}

impl Drop for LoadObjStmGuard {
    fn drop(&mut self) {
        LOAD_OBJSTM_STATE.with(|cell| cell.set(None));
    }
}

/// `lopdf` load filter enforcing aggregate object count, raw stream bytes, and
/// `ObjStm` decompression/offset/token caps BEFORE `lopdf` invokes
/// `ObjectStream::new_with_limit`.
fn enforce_objstm_load_budget(id: (u32, u16), obj: &mut Object) -> Option<((u32, u16), Object)> {
    let mut state = LOAD_OBJSTM_STATE.with(Cell::get)?;
    if state.exceeded {
        return None;
    }

    state.object_count += 1;
    if state.object_count.saturating_add(state.objstm_objects) > MAX_PDF_TOTAL_OBJECTS {
        state.exceeded = true;
        LOAD_OBJSTM_STATE.with(|cell| cell.set(Some(state)));
        return None;
    }

    if let Object::Stream(stream) = obj {
        // Fail closed before `lopdf` can defer an uncharged post-filter
        // `zero_length_streams` read (`start_position.is_some()`, e.g. from
        // `Object::Real` or an unresolvable indirect `/Length`), or if `/Length`
        // is missing/non-integer/inconsistent with an empty buffer.
        let valid_length_entry =
            matches!(
                stream.dict.get(b"Length"),
                Ok(Object::Integer(len)) if *len >= 0
            ) || matches!(stream.dict.get(b"Length"), Ok(Object::Reference(_)));
        let deferred_zero_len = stream.start_position.is_some()
            || (stream.content.is_empty()
                && !matches!(
                    stream.dict.get(b"Length"),
                    Ok(Object::Integer(0) | Object::Reference(_))
                ));
        if !valid_length_entry || deferred_zero_len {
            state.exceeded = true;
            LOAD_OBJSTM_STATE.with(|cell| cell.set(Some(state)));
            return None;
        }

        state.total_raw_stream_bytes = state
            .total_raw_stream_bytes
            .saturating_add(stream.content.len());
        if state.total_raw_stream_bytes > MAX_PDF_DECOMPRESSED_BYTES {
            state.exceeded = true;
            LOAD_OBJSTM_STATE.with(|cell| cell.set(Some(state)));
            return None;
        }

        // Treat any stream with `/Type /ObjStm` OR integer `/N` + `/First` keys
        // as an object stream to close typeless `ObjStm` bypasses.
        let is_objstm = stream.dict.has_type(b"ObjStm")
            || (stream.dict.get(b"N").and_then(Object::as_i64).is_ok()
                && stream.dict.get(b"First").and_then(Object::as_i64).is_ok());

        if is_objstm {
            if state.objstm_count >= MAX_PDF_OBJSTM_COUNT {
                state.exceeded = true;
                LOAD_OBJSTM_STATE.with(|cell| cell.set(Some(state)));
                return None;
            }
            state.objstm_count += 1;

            let decompressed =
                match decompress_stream_bounded(stream, &mut state, MAX_PDF_LOAD_STREAM_BYTES) {
                    Ok(Ok(data)) => data,
                    Ok(Err(_)) => {
                        LOAD_OBJSTM_STATE.with(|cell| cell.set(Some(state)));
                        return None;
                    }
                    Err(_) => {
                        state.exceeded = true;
                        LOAD_OBJSTM_STATE.with(|cell| cell.set(Some(state)));
                        return None;
                    }
                };

            let remaining_objects = MAX_PDF_TOTAL_OBJECTS
                .saturating_sub(state.object_count.saturating_add(state.objstm_objects));
            if let Ok(n) = validate_objstm_bytes(&stream.dict, &decompressed, remaining_objects) {
                state.objstm_objects += n;
            } else {
                state.exceeded = true;
                LOAD_OBJSTM_STATE.with(|cell| cell.set(Some(state)));
                return None;
            }
        }
        LOAD_OBJSTM_STATE.with(|cell| cell.set(Some(state)));
        // Top-level `Object::Stream` hits only `filter_func(id, &mut obj).is_none()`,
        // which discards the returned `Object` and keeps `obj` in place (avoiding
        // cloning large streams). PDF 1.7 forbids streams inside `ObjStm`.
        return Some((id, Object::Null));
    }

    LOAD_OBJSTM_STATE.with(|cell| cell.set(Some(state)));
    Some((id, obj.clone()))
}

fn load_pdf_bounded(bytes: &[u8]) -> Result<(Document, usize), ConvertError> {
    preflight_pdf_bytes(bytes)?;

    let options = LoadOptions {
        strict: true,
        max_decompressed_size: Some(MAX_PDF_LOAD_STREAM_BYTES),
        filter: Some(enforce_objstm_load_budget),
        ..LoadOptions::default()
    };
    let guard = LoadObjStmGuard::install(MAX_PDF_DECOMPRESSED_BYTES);
    let loaded = Document::load_mem_with_options(bytes, options);
    let state = guard.finish();

    if state.exceeded {
        return Err(ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            detail: format!(
                "PDF object streams exceeded aggregate safety budget ({MAX_PDF_DECOMPRESSED_BYTES} bytes / {MAX_PDF_OBJSTM_COUNT} object streams)"
            ),
            fix: "Supply a smaller or less deeply compressed PDF.".to_owned(),
        });
    }

    let doc = loaded.map_err(|err| map_load_error(&err))?;
    Ok((doc, state.charged_decompressed))
}

pub(super) struct ParseBudget {
    decompressed: usize,
    output: usize,
    raw_text: usize,
    spans: usize,
    xobject_invocations: usize,
    operations: usize,
    tokens: usize,
    scanned_content_bytes: usize,
    contents_entries: usize,
    resources_entries: usize,
}

impl ParseBudget {
    const fn new(max_decompressed: usize, max_output: usize) -> Self {
        Self {
            decompressed: max_decompressed,
            output: max_output,
            raw_text: max_output,
            spans: MAX_PDF_SPANS,
            xobject_invocations: MAX_PDF_XOBJECT_INVOCATIONS,
            operations: MAX_PDF_OPERATIONS,
            tokens: MAX_PDF_TOKENS,
            scanned_content_bytes: MAX_PDF_SCANNED_CONTENT_BYTES,
            contents_entries: MAX_PDF_CONTENTS_TOTAL,
            resources_entries: MAX_PDF_RESOURCES_TOTAL,
        }
    }

    pub(super) const fn remaining_raw_text(&self) -> usize {
        self.raw_text
    }

    pub(super) fn charge_decompressed(&mut self, bytes: usize) -> Result<(), ConvertError> {
        if bytes > self.decompressed {
            return Err(ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                detail: format!(
                    "PDF aggregate decompressed stream size exceeded {MAX_PDF_DECOMPRESSED_BYTES} bytes"
                ),
                fix: "Supply a smaller PDF within the decompression safety budget.".to_owned(),
            });
        }
        self.decompressed -= bytes;
        Ok(())
    }

    pub(super) fn charge_xobject_invocation(&mut self) -> Result<(), ConvertError> {
        if self.xobject_invocations == 0 {
            return Err(ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                detail: format!(
                    "PDF Form XObject invocations exceeded {MAX_PDF_XOBJECT_INVOCATIONS} limit"
                ),
                fix: "Supply a PDF without excessive or recursive Form XObject expansion."
                    .to_owned(),
            });
        }
        self.xobject_invocations -= 1;
        Ok(())
    }

    pub(super) fn charge_operations(&mut self, count: usize) -> Result<(), ConvertError> {
        if count > self.operations {
            return Err(ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                detail: format!(
                    "PDF content-stream operations exceeded {MAX_PDF_OPERATIONS} limit"
                ),
                fix: "Supply a simpler PDF within the content-stream safety budget.".to_owned(),
            });
        }
        self.operations -= count;
        Ok(())
    }

    pub(super) fn charge_tokens(&mut self, count: usize) -> Result<(), ConvertError> {
        if count > self.tokens {
            return Err(ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                detail: format!("PDF content-stream tokens exceeded {MAX_PDF_TOKENS} limit"),
                fix: "Supply a simpler PDF within the content-stream token budget.".to_owned(),
            });
        }
        self.tokens -= count;
        Ok(())
    }

    pub(super) fn charge_scanned_content_bytes(
        &mut self,
        bytes: usize,
    ) -> Result<(), ConvertError> {
        if bytes > self.scanned_content_bytes {
            return Err(ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                detail: format!(
                    "PDF scanned content-stream bytes exceeded {MAX_PDF_SCANNED_CONTENT_BYTES}-byte limit"
                ),
                fix: "Supply a PDF with less repeated or oversized content-stream data.".to_owned(),
            });
        }
        self.scanned_content_bytes -= bytes;
        Ok(())
    }

    pub(super) fn charge_contents_entries(&mut self, count: usize) -> Result<(), ConvertError> {
        if count > self.contents_entries {
            return Err(ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                detail: format!(
                    "PDF /Contents entries exceeded {MAX_PDF_CONTENTS_TOTAL} document limit"
                ),
                fix: "Supply a PDF with fewer fragmented /Contents streams.".to_owned(),
            });
        }
        self.contents_entries -= count;
        Ok(())
    }

    pub(super) fn charge_resource_entries(&mut self, count: usize) -> Result<(), ConvertError> {
        if count > self.resources_entries {
            return Err(ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                detail: format!(
                    "PDF resource dictionary entries exceeded {MAX_PDF_RESOURCES_TOTAL} document limit"
                ),
                fix: "Supply a PDF with fewer font/XObject resource entries.".to_owned(),
            });
        }
        self.resources_entries -= count;
        Ok(())
    }

    pub(super) fn charge_span(&mut self, text_bytes: usize) -> Result<(), ConvertError> {
        if self.spans == 0 {
            return Err(ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                detail: format!("PDF extracted text spans exceeded {MAX_PDF_SPANS} limit"),
                fix: "Supply a smaller PDF within the extracted text span budget.".to_owned(),
            });
        }
        if text_bytes > self.raw_text {
            return Err(ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                detail: format!("PDF extracted text exceeded {MAX_PDF_OUTPUT_BYTES} bytes"),
                fix: "Supply a smaller PDF within the extracted text budget.".to_owned(),
            });
        }
        self.spans -= 1;
        self.raw_text -= text_bytes;
        Ok(())
    }

    fn charge_output(&mut self, bytes: usize) -> Result<(), ConvertError> {
        if bytes > self.output {
            return Err(ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                detail: format!("PDF extracted text exceeded {MAX_PDF_OUTPUT_BYTES} bytes"),
                fix: "Supply a smaller PDF within the extracted text budget.".to_owned(),
            });
        }
        self.output -= bytes;
        Ok(())
    }
}

impl ByteBudget for ParseBudget {
    fn remaining(&self) -> usize {
        self.decompressed
    }

    fn charge(&mut self, bytes: usize) -> Result<(), ConvertError> {
        self.charge_decompressed(bytes)
    }
}

fn extract_pdf_metadata(
    doc: &Document,
    budget: &mut ParseBudget,
) -> Result<Metadata, ConvertError> {
    let mut title = None;
    let mut description = None;
    let mut meta = BTreeMap::new();

    if let Ok(info_obj) = doc.trailer.get(b"Info")
        && let Ok(info_dict) = resolve_dictionary(doc, info_obj)
    {
        if let Some(val) = info_string(doc, info_dict, b"Title") {
            budget.charge_output(val.len())?;
            title = Some(val);
        }
        if let Some(subject) = info_string(doc, info_dict, b"Subject") {
            budget.charge_output(subject.len())?;
            meta.insert("subject".to_owned(), subject.clone());
            description = Some(subject);
        }
        for (pdf_key, meta_key) in [
            (b"Author".as_slice(), "author"),
            (b"Keywords".as_slice(), "keywords"),
            (b"Creator".as_slice(), "creator"),
            (b"Producer".as_slice(), "producer"),
        ] {
            if let Some(val) = info_string(doc, info_dict, pdf_key) {
                budget.charge_output(val.len())?;
                meta.insert(meta_key.to_owned(), val);
            }
        }
    }

    Ok(Metadata {
        title,
        description,
        canonical: None,
        lang: None,
        open_graph: Vec::new(),
        twitter: Vec::new(),
        json_ld: Vec::new(),
        microdata: Vec::new(),
        meta,
    })
}

fn info_string(doc: &Document, dict: &Dictionary, key: &[u8]) -> Option<String> {
    let obj = dict.get(key).ok()?;
    let resolved = match obj {
        Object::Reference(id) => doc.get_object(*id).ok()?,
        other => other,
    };
    let bytes = resolved.as_str().ok()?;
    let decoded = decode_pdf_string_fallback_truncated(bytes, MAX_PDF_INFO_STRING_BYTES);
    let trimmed = decoded.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
mod passage_tests;
#[cfg(test)]
mod tests;
