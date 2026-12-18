//! Bounded offline word-processing document parsing (`.docx`, `.doc`, `.odt`,
//! `.rtf`; spec #4755, #4854; ADR 0119).
//!
//! Pure over caller-supplied bytes: zero network I/O, zero filesystem I/O,
//! zero macro/active-content execution, zero external relationship/link
//! fetching, and one shared [`ExpansionBudget`] across all required container
//! parts. Counts one [`Row::PageDocumentParses`] and zero [`Row::PageParses`].

mod doc;
mod doc_cfb;
mod docx;
mod docx_parts;
mod odt;
mod render;
mod rtf;
mod rtf_tables;

use std::collections::BTreeMap;

use encoding_rs::Encoding;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{
    ConvertEncodingSource, ConvertFormats, ConvertResult, DocumentOmission, DocumentTextStatus,
};
use goodfetch_protocol::page::{FormatsRequest, Metadata, PageFormats, Table};

use crate::bounded_io::ExpansionBudget;
#[cfg(test)]
use crate::bounded_io::ExpansionLimits;
use crate::convert_error::ConvertError;
use crate::doc_formats::{
    DocumentOutput, FamilyFormatPolicy, project_convert_result, project_page_formats,
    validate_family_convert_formats, validate_family_page_formats,
};

/// Canonical MIME type essence for OOXML `WordprocessingML` (`.docx`).
pub(crate) const DOCX_CONTENT_TYPE: &str =
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document";

/// Canonical MIME type essence for legacy Word binary documents (`.doc`).
pub(crate) const DOC_CONTENT_TYPE: &str = "application/msword";

/// Canonical MIME type essence for `OpenDocument` Text (`.odt`).
pub(crate) const ODT_CONTENT_TYPE: &str = "application/vnd.oasis.opendocument.text";

/// Canonical MIME type essence for Rich Text Format (`.rtf`).
pub(crate) const RTF_CONTENT_TYPE: &str = "application/rtf";

/// Alternate MIME type essence for Rich Text Format (`.rtf`).
pub(crate) const TEXT_RTF_CONTENT_TYPE: &str = "text/rtf";

/// Supported word-processing document formats under `#4854`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum WordFormat {
    /// OOXML `WordprocessingML` (`.docx`).
    Docx,
    /// Legacy Word 97–2003 binary compound file (`.doc`).
    Doc,
    /// `OpenDocument` Text (`.odt`).
    Odt,
    /// Rich Text Format (`.rtf`).
    Rtf,
}

impl WordFormat {
    /// Maps a normalized MIME essence string to a [`WordFormat`].
    pub(crate) fn from_content_type(essence: &str) -> Option<Self> {
        match essence {
            DOCX_CONTENT_TYPE => Some(Self::Docx),
            DOC_CONTENT_TYPE => Some(Self::Doc),
            ODT_CONTENT_TYPE => Some(Self::Odt),
            RTF_CONTENT_TYPE | TEXT_RTF_CONTENT_TYPE => Some(Self::Rtf),
            _ => None,
        }
    }

    /// Returns the canonical MIME type essence for this format.
    #[cfg(test)]
    pub(crate) const fn content_type(self) -> &'static str {
        match self {
            Self::Docx => DOCX_CONTENT_TYPE,
            Self::Doc => DOC_CONTENT_TYPE,
            Self::Odt => ODT_CONTENT_TYPE,
            Self::Rtf => RTF_CONTENT_TYPE,
        }
    }
}

/// One extracted heading in document order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WordHeading {
    /// Heading level clamped to `1..=6`.
    pub(crate) level: u8,
    /// Collapsed heading text.
    pub(crate) text: String,
}

/// A word-processing document parsed once into bounded headings, text,
/// Markdown (with ATX headings and GFM tables), structured [`Table`] rows,
/// encoding metadata, and explicit omissions so repeated views reuse one
/// [`Row::PageDocumentParses`] parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParsedWordDocument {
    /// Canonical MIME type essence of the parsed document.
    pub(crate) content_type: &'static str,
    /// Document title from metadata, falling back to the first heading when absent.
    pub(crate) title: Option<String>,
    /// Extracted headings in document order.
    pub(crate) headings: Vec<WordHeading>,
    /// Extracted plain text in document order.
    pub(crate) text: String,
    /// Rendered Markdown in document order (headings, paragraphs, Markdown tables).
    pub(crate) markdown: String,
    /// Extracted structured tables in document order.
    pub(crate) tables: Vec<Table>,
    /// Canonical WHATWG encoding name used to decode text bytes when applicable.
    pub(crate) encoding: Option<String>,
    /// ADR 0119 source of `encoding` when applicable.
    pub(crate) encoding_source: Option<ConvertEncodingSource>,
    /// Extracted document metadata.
    pub(crate) metadata: Metadata,
    /// Overall selectable-text status (`Present` or `InsufficientText`).
    pub(crate) text_status: DocumentTextStatus,
    /// Explicit omissions for skipped or unreadable positions.
    pub(crate) omissions: Vec<DocumentOmission>,
}

/// Parses a word-processing document once with a fresh [`ExpansionBudget`]
/// derived from `limits`, counting one [`Row::PageDocumentParses`] and zero
/// [`Row::PageParses`].
#[cfg(test)]
pub(crate) fn parse_word_document(
    bytes: &[u8],
    format: WordFormat,
    limits: ExpansionLimits,
    forced_encoding: Option<&'static Encoding>,
    declared_charset: Option<&str>,
    work: &CountedWork,
) -> Result<ParsedWordDocument, ConvertError> {
    let mut budget = ExpansionBudget::new(limits, bytes.len());
    parse_word_document_with_budget(
        bytes,
        format,
        &mut budget,
        forced_encoding,
        declared_charset,
        work,
    )
}

/// Parses a word-processing document while charging all container entries and
/// expanded bytes against a caller-supplied [`ExpansionBudget`] (so enclosing
/// archive/mail readers never reset the expansion limit).
pub(crate) fn parse_word_document_with_budget(
    bytes: &[u8],
    format: WordFormat,
    budget: &mut ExpansionBudget,
    forced_encoding: Option<&'static Encoding>,
    declared_charset: Option<&str>,
    work: &CountedWork,
) -> Result<ParsedWordDocument, ConvertError> {
    work.count(Row::PageDocumentParses);

    match format {
        WordFormat::Docx => docx::parse_docx(bytes, budget),
        WordFormat::Doc => doc::parse_doc(bytes, budget),
        WordFormat::Odt => odt::parse_odt(bytes, budget),
        WordFormat::Rtf => rtf::parse_rtf(bytes, budget, forced_encoding, declared_charset),
    }
}

const WORD_FORMAT_POLICY: FamilyFormatPolicy = FamilyFormatPolicy {
    family: "Word-processing",
    tables: true,
    per_page_markdown: false,
    supported_list: "`markdown`, `text`, `tables`, and `metadata`",
};

/// Validates word-processing format compatibility for `document.convert` BEFORE
/// parsing so incompatible representations and unavailable OCR fail immediately.
pub(crate) fn validate_word_convert_formats(
    content_type: &str,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
) -> Result<(), ConvertError> {
    validate_family_convert_formats(content_type, formats, fields, &WORD_FORMAT_POLICY)
}

/// Projects a [`ParsedWordDocument`] into a [`ConvertResult`].
pub(crate) fn word_convert_result(
    parsed: &ParsedWordDocument,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
    base_url: Option<String>,
    raw_bytes_length: u64,
) -> Result<ConvertResult, ConvertError> {
    validate_word_convert_formats(parsed.content_type, formats, fields)?;
    Ok(project_convert_result(
        DocumentOutput {
            content_type: parsed.content_type,
            encoding: parsed.encoding.clone(),
            encoding_source: parsed.encoding_source,
            markdown: &parsed.markdown,
            text: &parsed.text,
            tables: Some(&parsed.tables),
            text_status: parsed.text_status,
            omissions: &parsed.omissions,
        },
        formats,
        base_url,
        raw_bytes_length,
        || parsed.metadata.clone(),
        |_| None,
    ))
}

/// Validates word-processing format compatibility for `page.formats` BEFORE
/// parsing.
pub(crate) fn validate_word_page_formats(
    content_type: &str,
    request: &FormatsRequest,
) -> Result<(), ConvertError> {
    validate_family_page_formats(content_type, request, &WORD_FORMAT_POLICY)
}

/// Projects a [`ParsedWordDocument`] into a [`PageFormats`] answer for
/// `page.formats`.
pub(crate) fn word_page_formats(
    parsed: &ParsedWordDocument,
    request: &FormatsRequest,
    url: &str,
) -> Result<PageFormats, ConvertError> {
    validate_word_page_formats(parsed.content_type, request)?;
    Ok(project_page_formats(
        &DocumentOutput {
            content_type: parsed.content_type,
            encoding: parsed.encoding.clone(),
            encoding_source: parsed.encoding_source,
            markdown: &parsed.markdown,
            text: &parsed.text,
            tables: Some(&parsed.tables),
            text_status: parsed.text_status,
            omissions: &parsed.omissions,
        },
        request,
        url,
        || parsed.metadata.clone(),
        |_| None,
    ))
}

#[cfg(test)]
mod tests;
