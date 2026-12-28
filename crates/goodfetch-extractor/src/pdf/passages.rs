//! PDF passage provenance, citation resolution, and local selection / token
//! budgeting projected through [`crate::ParsedDocument::page_formats_with_options`]
//! (spec #4757, #4865, #5152).

use goodfetch_protocol::convert::DocumentPageStatus;
use goodfetch_protocol::page::FormatsRequest;
use goodfetch_protocol::page::passages::{
    ExtractionIdentity, PassageInvalidDetails, PassageRef, PassageRejectionReason, PassageSelection,
};

use super::ParsedPdf;
use crate::convert_error::ConvertError;
use crate::doc_formats::PagePassageProjection;
use crate::passages::{
    self, CanonicalExtraction, canonical_from_pages, extract_passages_with_selection,
    reader_extraction_identity, resolve_in_canonical, source_sha256,
};

/// Canonical extractor name identifying Goodfetch's offline PDF reader in
/// passage [`ExtractionIdentity`] values (spec #4757, ticket #4865).
pub(super) const PDF_EXTRACTOR_NAME: &str = "pdf_reader";

/// Version string of Goodfetch's offline PDF reader rules for passage
/// citations (spec #4757, ticket #4865).
pub(super) const PDF_EXTRACTOR_VERSION: &str = "1";

/// Canonical [`ExtractionIdentity`] for Goodfetch's offline PDF reader (#4865).
#[must_use]
pub(super) fn pdf_extraction_identity() -> ExtractionIdentity {
    reader_extraction_identity(PDF_EXTRACTOR_NAME, PDF_EXTRACTOR_VERSION)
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

    /// Builds the canonical paginated Markdown representation for passage
    /// extraction and citation resolution, preserving original `1..=N` page
    /// numbers across blank, scanned, and unreadable pages (#4865).
    ///
    /// Invoked strictly on demand when passages, selection, or citation
    /// resolution are requested.
    #[must_use]
    pub(super) fn canonical_extraction(&self) -> CanonicalExtraction {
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

fn missing_pdf_source_evidence() -> ConvertError {
    ConvertError::PassageInvalid(PassageInvalidDetails {
        reason: PassageRejectionReason::UnavailableContent,
        message: "observed PDF source bytes are unavailable; passage provenance requires authorized caller-supplied source evidence without fetching".to_owned(),
    })
}
