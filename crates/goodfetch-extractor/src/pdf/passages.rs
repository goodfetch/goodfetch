//! PDF `page.formats` projection, passage provenance, citation resolution, and
//! local selection / token budgeting (spec #4757, ticket #4865).

use goodfetch_protocol::convert::DocumentPageStatus;
use goodfetch_protocol::page::passages::{
    ExtractionIdentity, PassageInvalidDetails, PassageRef, PassageRejectionReason,
    PassageSelection, ResolvedPassage,
};
use goodfetch_protocol::page::{FormatsRequest, PageFormats};

use super::{PDF_CONTENT_TYPE, ParsedPdf};
use crate::convert_error::ConvertError;
use crate::doc_formats::{
    DocumentOutput, PDF_FORMAT_POLICY, PagePassageProjection, project_page_formats,
    validate_family_page_formats,
};
use crate::passages::{
    self, CanonicalExtraction, canonical_from_pages, extract_passages_with_selection,
    reader_extraction_identity, resolve_in_canonical, source_sha256,
};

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

/// Validates PDF format compatibility for `page.formats` on an explicitly
/// selected crawl Label PDF response BEFORE parsing.
///
/// # Errors
///
/// Returns [`ConvertError::Unsupported`] when `ocr` is requested or when HTML
/// / DOM-only formats (`html`, `links`, `images`, `media`, `tables`,
/// `contacts`) are requested on a PDF.
pub fn validate_pdf_page_formats(request: &FormatsRequest) -> Result<(), ConvertError> {
    validate_family_page_formats(PDF_CONTENT_TYPE, request, None, None, &PDF_FORMAT_POLICY)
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
    validate_family_page_formats(
        PDF_CONTENT_TYPE,
        request,
        resolve,
        selection,
        &PDF_FORMAT_POLICY,
    )?;

    let passages = parsed.project_passages(raw_bytes, request, resolve, selection)?;

    Ok(project_page_formats(
        &DocumentOutput {
            content_type: PDF_CONTENT_TYPE,
            encoding: None,
            encoding_source: None,
            markdown: &parsed.combined_markdown,
            text: &parsed.combined_text,
            tables: None,
            text_status: Some(parsed.text_status),
            omissions: &parsed.omissions,
        },
        request,
        url,
        passages,
        || parsed.metadata.clone(),
        |include_md, include_layout| Some(parsed.project_pages(include_md, include_layout)),
    ))
}

impl ParsedPdf {
    pub(crate) fn project_passages(
        &self,
        raw_bytes: Option<&[u8]>,
        request: &FormatsRequest,
        resolve: Option<&PassageRef>,
        selection: Option<&PassageSelection>,
    ) -> Result<PagePassageProjection, ConvertError> {
        let wants_passages = request.passages.is_some() || selection.is_some();
        let needs_provenance = wants_passages || resolve.is_some();
        if !needs_provenance {
            return Ok(PagePassageProjection::default());
        }
        let bytes = raw_bytes.ok_or_else(missing_pdf_source_evidence)?;
        let canonical = self.canonical_extraction();
        let source_digest = source_sha256(bytes);
        let extraction = pdf_extraction_identity();
        let resolved = match resolve {
            Some(citation) => Some(
                resolve_in_canonical(citation, &canonical, &source_digest, extraction.clone())
                    .map_err(ConvertError::PassageInvalid)?,
            ),
            None => None,
        };
        let passages = wants_passages.then(|| {
            extract_passages_with_selection(&canonical, source_digest, extraction, selection)
        });
        Ok(PagePassageProjection { passages, resolved })
    }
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
}
