//! Unified cached document parsing (`ParsedDocument`), format validation,
//! `ConvertResult` / `PageFormats` projection, and bounded recursive
//! archive/mail member dispatch across all built-in non-HTML document families
//! (spec #4755, #4853–#4859; ADR 0119).

use std::collections::BTreeMap;

use encoding_rs::Encoding;
use goodfetch_counted_work::CountedWork;
use goodfetch_protocol::convert::{
    ConvertFormats, ConvertInvalidReason, ConvertResult, ConvertUnsupportedReason, DocumentPage,
    DocumentTextStatus,
};
use goodfetch_protocol::page::passages::{PassageRef, PassageSelection};
use goodfetch_protocol::page::{FormatsRequest, Metadata, PageFormats};

use super::classify::classify_convert_content_type;
use crate::archive::{
    ArchiveFormat, DispatchedArchive, DispatchedContent, NestedDispatchOutcome,
    parse_archive_with_dispatch,
};
use crate::bounded_io::{ExpansionBudget, ExpansionLimits, decode_text_bytes_for};
use crate::convert_error::ConvertError;
use crate::doc_formats::{
    ARCHIVE_FORMAT_POLICY, DispatchedContainer, DocumentOutput, EBOOK_FORMAT_POLICY,
    FEED_FORMAT_POLICY, FamilyFormatPolicy, MAIL_FORMAT_POLICY, PDF_FORMAT_POLICY,
    PagePassageProjection, SOURCE_FORMAT_POLICY, SPREADSHEET_FORMAT_POLICY, WORD_FORMAT_POLICY,
    project_convert_result, project_dispatched_convert, project_dispatched_page,
    project_page_formats, validate_family_convert_formats, validate_family_page_formats,
};
use crate::ebook::{
    ParsedEbook, is_supported_ebook_content_type, parse_ebook_document_with_budget,
};
use crate::feeds::{
    FeedDocument, FeedKind, FeedParseOptions, default_feed_limits, feed_text_status, parse_feed,
};
use crate::mail::{DispatchedMailbox, MailFormat, parse_mail_with_dispatch};
use crate::pdf::{PDF_CONTENT_TYPE, ParsedPdf, parse_pdf_document};
use crate::source::{
    ParsedSource, SourceInput, is_supported_source_content_type, parse_source_document_with_budget,
    source_text_status,
};
use crate::spreadsheet::{
    ParsedSpreadsheet, SheetLimits, SpreadsheetFormat, parse_spreadsheet_document_with_budget,
};
use crate::word::{ParsedWordDocument, WordFormat, parse_word_document_with_budget};

/// Optional hints and bounds for [`parse_document`].
#[derive(Clone, Copy, Debug, Default)]
pub struct DocumentParseOptions<'a> {
    /// Optional filename or URL path hint for extension refinement and provenance.
    pub filename: Option<&'a str>,
    /// Optional forced WHATWG encoding (step 2 of ADR 0119).
    pub forced_encoding: Option<&'static Encoding>,
    /// Optional `charset` parameter from a declared `Content-Type` header.
    pub declared_charset: Option<&'a str>,
    /// Bounded expansion limits for container/archive/document readers.
    pub limits: ExpansionLimits,
}

/// A built-in non-HTML document parsed once (`Row::PageDocumentParses`, zero
/// `Row::PageParses`) so `document.convert` and `page.formats` can project
/// multiple views from one cached parse without re-parsing.
#[derive(Clone, Debug)]
pub struct ParsedDocument {
    inner: ParsedDocumentInner,
}

#[derive(Clone, Debug)]
enum ParsedDocumentInner {
    Pdf(Box<ParsedPdf>),
    Word(Box<ParsedWordDocument>),
    Spreadsheet(Box<ParsedSpreadsheet>),
    Ebook(Box<ParsedEbook>),
    Feed(Box<FeedDocument>),
    Archive(Box<DispatchedArchive<NestedDispatchOutcome>>),
    Mail(Box<DispatchedMailbox<NestedDispatchOutcome>>),
    Source(Box<ParsedSource>),
}

impl ParsedDocument {
    /// Canonical MIME type essence of the parsed document.
    #[must_use]
    pub fn content_type(&self) -> &str {
        match &self.inner {
            ParsedDocumentInner::Pdf(_) => PDF_CONTENT_TYPE,
            ParsedDocumentInner::Word(doc) => doc.content_type,
            ParsedDocumentInner::Spreadsheet(doc) => doc.content_type(),
            ParsedDocumentInner::Ebook(doc) => &doc.content_type,
            ParsedDocumentInner::Feed(doc) => &doc.content_type,
            ParsedDocumentInner::Archive(doc) => doc.archive.format.content_type(),
            ParsedDocumentInner::Mail(doc) => doc.mailbox.format.content_type(),
            ParsedDocumentInner::Source(doc) => &doc.content_type,
        }
    }

    /// Overall selectable-text status of the parsed document.
    #[must_use]
    pub fn text_status(&self) -> DocumentTextStatus {
        match &self.inner {
            ParsedDocumentInner::Pdf(doc) => doc.text_status,
            ParsedDocumentInner::Word(doc) => doc.text_status,
            ParsedDocumentInner::Spreadsheet(doc) => doc.text_status(),
            ParsedDocumentInner::Ebook(doc) => doc.text_status,
            ParsedDocumentInner::Feed(doc) => feed_text_status(doc),
            ParsedDocumentInner::Archive(doc) => doc.text_status(),
            ParsedDocumentInner::Mail(doc) => doc.text_status(),
            ParsedDocumentInner::Source(doc) => source_text_status(doc),
        }
    }

    const fn policy(&self) -> &'static FamilyFormatPolicy {
        match &self.inner {
            ParsedDocumentInner::Pdf(_) => &PDF_FORMAT_POLICY,
            ParsedDocumentInner::Word(_) => &WORD_FORMAT_POLICY,
            ParsedDocumentInner::Spreadsheet(_) => &SPREADSHEET_FORMAT_POLICY,
            ParsedDocumentInner::Ebook(_) => &EBOOK_FORMAT_POLICY,
            ParsedDocumentInner::Feed(_) => &FEED_FORMAT_POLICY,
            ParsedDocumentInner::Archive(_) => &ARCHIVE_FORMAT_POLICY,
            ParsedDocumentInner::Mail(_) => &MAIL_FORMAT_POLICY,
            ParsedDocumentInner::Source(_) => &SOURCE_FORMAT_POLICY,
        }
    }

    fn direct_output(&self) -> Option<DocumentOutput<'_>> {
        match &self.inner {
            ParsedDocumentInner::Pdf(doc) => Some(DocumentOutput {
                content_type: PDF_CONTENT_TYPE,
                encoding: None,
                encoding_source: None,
                markdown: &doc.combined_markdown,
                text: &doc.combined_text,
                tables: None,
                text_status: Some(doc.text_status),
                omissions: &doc.omissions,
            }),
            ParsedDocumentInner::Word(doc) => Some(DocumentOutput {
                content_type: doc.content_type,
                encoding: doc.encoding.clone(),
                encoding_source: doc.encoding_source,
                markdown: &doc.markdown,
                text: &doc.text,
                tables: Some(&doc.tables),
                text_status: Some(doc.text_status),
                omissions: &doc.omissions,
            }),
            ParsedDocumentInner::Spreadsheet(doc) => Some(DocumentOutput {
                content_type: doc.content_type(),
                encoding: None,
                encoding_source: None,
                markdown: doc.combined_markdown(),
                text: doc.combined_text(),
                tables: Some(doc.tables()),
                text_status: Some(doc.text_status()),
                omissions: doc.omissions(),
            }),
            ParsedDocumentInner::Ebook(doc) => Some(DocumentOutput {
                content_type: &doc.content_type,
                encoding: None,
                encoding_source: None,
                markdown: &doc.combined_markdown,
                text: &doc.combined_text,
                tables: None,
                text_status: Some(doc.text_status),
                omissions: &doc.omissions,
            }),
            ParsedDocumentInner::Feed(doc) => Some(DocumentOutput {
                content_type: &doc.content_type,
                encoding: Some(doc.encoding.name.clone()),
                encoding_source: Some(doc.encoding.source),
                markdown: &doc.markdown,
                text: &doc.text,
                tables: Some(&doc.tables),
                text_status: Some(feed_text_status(doc)),
                omissions: &doc.omissions,
            }),
            ParsedDocumentInner::Source(doc) => Some(DocumentOutput {
                content_type: &doc.content_type,
                encoding: Some(doc.encoding.clone()),
                encoding_source: Some(doc.encoding_source),
                markdown: &doc.markdown,
                text: &doc.text,
                tables: None,
                text_status: Some(source_text_status(doc)),
                omissions: &[],
            }),
            ParsedDocumentInner::Archive(_) | ParsedDocumentInner::Mail(_) => None,
        }
    }

    fn metadata(&self) -> Metadata {
        match &self.inner {
            ParsedDocumentInner::Pdf(doc) => doc.metadata().clone(),
            ParsedDocumentInner::Word(doc) => doc.metadata.clone(),
            ParsedDocumentInner::Spreadsheet(doc) => doc.metadata().clone(),
            ParsedDocumentInner::Ebook(doc) => doc.metadata.clone(),
            ParsedDocumentInner::Feed(doc) => doc.metadata(),
            ParsedDocumentInner::Archive(doc) => doc.metadata(),
            ParsedDocumentInner::Mail(doc) => doc.metadata(),
            ParsedDocumentInner::Source(doc) => doc.metadata.clone(),
        }
    }

    fn project_pages(
        &self,
        include_per_page_markdown: bool,
        include_layout: bool,
    ) -> Option<Vec<DocumentPage>> {
        match &self.inner {
            ParsedDocumentInner::Pdf(doc) => {
                Some(doc.project_pages(include_per_page_markdown, include_layout))
            }
            ParsedDocumentInner::Spreadsheet(doc) => {
                Some(doc.project_pages(include_per_page_markdown))
            }
            ParsedDocumentInner::Ebook(doc) => Some(doc.project_pages(include_per_page_markdown)),
            ParsedDocumentInner::Word(_)
            | ParsedDocumentInner::Feed(_)
            | ParsedDocumentInner::Archive(_)
            | ParsedDocumentInner::Mail(_)
            | ParsedDocumentInner::Source(_) => None,
        }
    }

    /// Projects this cached parsed document into a [`PageFormats`] answer for
    /// `page.formats` with optional passage provenance, citation resolution,
    /// and local selection / token budgeting, without re-parsing.
    ///
    /// For PDF documents, computes `source_sha256` on demand from `raw_bytes`
    /// ONLY when `passages`, `selection`, or `resolve` are requested, without
    /// cloning raw bytes. For non-PDF families, refuses `passages`, `resolve`,
    /// or `selection` with [`ConvertUnsupportedReason::IncompatibleFormats`].
    ///
    /// # Errors
    ///
    /// Returns [`ConvertError::Unsupported`] when `request`, `resolve`, or
    /// `selection` are incompatible with this document's family or when OCR is
    /// requested, or [`ConvertError::PassageInvalid`] when PDF source evidence
    /// is missing or `resolve` fails verification.
    pub fn page_formats_with_options(
        &self,
        raw_bytes: Option<&[u8]>,
        request: &FormatsRequest,
        resolve: Option<&PassageRef>,
        selection: Option<&PassageSelection>,
        url: &str,
    ) -> Result<PageFormats, ConvertError> {
        match &self.inner {
            ParsedDocumentInner::Archive(doc) => {
                project_dispatched_page(doc.as_ref(), request, resolve, selection, url)
            }
            ParsedDocumentInner::Mail(doc) => {
                project_dispatched_page(doc.as_ref(), request, resolve, selection, url)
            }
            _ => {
                let output = self
                    .direct_output()
                    .expect("invariant: non-container parsed document always yields output");
                validate_family_page_formats(
                    output.content_type,
                    request,
                    resolve,
                    selection,
                    self.policy(),
                )?;
                let passages = match &self.inner {
                    ParsedDocumentInner::Pdf(doc) => {
                        doc.project_passages(raw_bytes, request, resolve, selection)?
                    }
                    _ => PagePassageProjection::default(),
                };
                Ok(project_page_formats(
                    &output,
                    request,
                    url,
                    passages,
                    || self.metadata(),
                    |include_md, include_layout| self.project_pages(include_md, include_layout),
                ))
            }
        }
    }

    fn into_dispatched_content(self) -> DispatchedContent {
        match self.inner {
            ParsedDocumentInner::Pdf(doc) => DispatchedContent {
                content_type: PDF_CONTENT_TYPE.to_owned(),
                text: doc.combined_text,
                markdown: doc.combined_markdown,
                tables: Vec::new(),
                omissions: doc.omissions,
            },
            ParsedDocumentInner::Word(doc) => DispatchedContent {
                content_type: doc.content_type.to_owned(),
                text: doc.text,
                markdown: doc.markdown,
                tables: doc.tables,
                omissions: doc.omissions,
            },
            ParsedDocumentInner::Spreadsheet(doc) => DispatchedContent {
                content_type: doc.content_type().to_owned(),
                text: doc.combined_text().to_owned(),
                markdown: doc.combined_markdown().to_owned(),
                tables: doc.tables().to_vec(),
                omissions: doc.omissions().to_vec(),
            },
            ParsedDocumentInner::Ebook(doc) => DispatchedContent {
                content_type: doc.content_type,
                text: doc.combined_text,
                markdown: doc.combined_markdown,
                tables: Vec::new(),
                omissions: doc.omissions,
            },
            ParsedDocumentInner::Feed(doc) => DispatchedContent {
                content_type: doc.content_type,
                text: doc.text,
                markdown: doc.markdown,
                tables: doc.tables,
                omissions: doc.omissions,
            },
            ParsedDocumentInner::Archive(doc) => DispatchedContent {
                content_type: doc.archive.format.content_type().to_owned(),
                text: doc.render_text(),
                markdown: doc.render_markdown(),
                tables: doc.tables(),
                omissions: doc.omissions(),
            },
            ParsedDocumentInner::Mail(doc) => DispatchedContent {
                content_type: doc.mailbox.format.content_type().to_owned(),
                text: doc.render_text(),
                markdown: doc.render_markdown(),
                tables: doc.tables(),
                omissions: doc.omissions(),
            },
            ParsedDocumentInner::Source(doc) => DispatchedContent {
                content_type: doc.content_type,
                text: doc.text,
                markdown: doc.markdown,
                tables: Vec::new(),
                omissions: Vec::new(),
            },
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum DocumentFamily {
    Pdf,
    Word(WordFormat),
    Spreadsheet,
    Ebook,
    Feed,
    Archive(ArchiveFormat),
    Mail(MailFormat),
    Source,
}

impl DocumentFamily {
    const fn policy(self) -> &'static FamilyFormatPolicy {
        match self {
            Self::Pdf => &PDF_FORMAT_POLICY,
            Self::Word(_) => &WORD_FORMAT_POLICY,
            Self::Spreadsheet => &SPREADSHEET_FORMAT_POLICY,
            Self::Ebook => &EBOOK_FORMAT_POLICY,
            Self::Feed => &FEED_FORMAT_POLICY,
            Self::Archive(_) => &ARCHIVE_FORMAT_POLICY,
            Self::Mail(_) => &MAIL_FORMAT_POLICY,
            Self::Source => &SOURCE_FORMAT_POLICY,
        }
    }
}

fn resolve_document_family(essence: &str) -> Option<DocumentFamily> {
    let lower = essence.trim().to_ascii_lowercase();
    let s = lower.as_str();
    if s == PDF_CONTENT_TYPE {
        return Some(DocumentFamily::Pdf);
    }
    if let Some(fmt) = WordFormat::from_content_type(s) {
        return Some(DocumentFamily::Word(fmt));
    }
    if SpreadsheetFormat::from_content_type(s).is_some() {
        return Some(DocumentFamily::Spreadsheet);
    }
    if is_supported_ebook_content_type(s) {
        return Some(DocumentFamily::Ebook);
    }
    if FeedKind::from_content_type(s).is_some() {
        return Some(DocumentFamily::Feed);
    }
    if let Some(fmt) = ArchiveFormat::from_content_type(s) {
        return Some(DocumentFamily::Archive(fmt));
    }
    if let Some(fmt) = MailFormat::from_content_type(s) {
        return Some(DocumentFamily::Mail(fmt));
    }
    if is_supported_source_content_type(s) {
        return Some(DocumentFamily::Source);
    }
    None
}

fn unsupported_content_type_error(essence: &str) -> ConvertError {
    ConvertError::Unsupported {
        content_type: Some(essence.to_owned()),
        reason: ConvertUnsupportedReason::UnsupportedContentType,
        fix: format!(
            "`{essence}` has no built-in offline converter in this build; supply HTML, PDF, Word, workbook/presentation, CSV/TSV/XML feed, archive, email, EPUB/FB2 e-book, Markdown, or supported source text."
        ),
    }
}

/// Validates `document.convert` formats for a built-in non-HTML document BEFORE
/// parsing so incompatible format combinations fail immediately.
///
/// # Errors
///
/// Returns [`ConvertError::Unsupported`] for unknown content types, unavailable
/// OCR, or incompatible format combinations.
pub fn validate_document_convert_formats(
    content_type: &str,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
) -> Result<(), ConvertError> {
    let Some(family) = resolve_document_family(content_type) else {
        return Err(unsupported_content_type_error(content_type));
    };
    validate_family_convert_formats(content_type, formats, fields, family.policy())
}

/// Validates `page.formats` compatibility (including optional `resolve` and
/// `selection`) for a built-in non-HTML document BEFORE parsing.
///
/// # Errors
///
/// Returns [`ConvertError::Unsupported`] for unknown content types, unavailable
/// OCR, or incompatible format combinations (including `resolve` or `selection`
/// on non-PDF families).
pub fn validate_document_page_formats(
    content_type: &str,
    request: &FormatsRequest,
    resolve: Option<&PassageRef>,
    selection: Option<&PassageSelection>,
) -> Result<(), ConvertError> {
    let Some(family) = resolve_document_family(content_type) else {
        return Err(unsupported_content_type_error(content_type));
    };
    validate_family_page_formats(content_type, request, resolve, selection, family.policy())
}

/// Parses a built-in non-HTML document once, counting one
/// [`Row::PageDocumentParses`] per standalone document (or one per container
/// envelope plus one per admitted nested document for archives/mail) and zero
/// [`Row::PageParses`].
///
/// # Errors
///
/// Returns [`ConvertError`] on unsupported content types, unresolved character
/// encodings, corrupt/encrypted inputs, or safety/expansion budget limits.
pub fn parse_document(
    bytes: &[u8],
    content_type: &str,
    options: &DocumentParseOptions<'_>,
    work: &CountedWork,
) -> Result<ParsedDocument, ConvertError> {
    let Some(family) = resolve_document_family(content_type) else {
        return Err(unsupported_content_type_error(content_type));
    };
    let limits =
        if matches!(family, DocumentFamily::Feed) && options.limits == ExpansionLimits::default() {
            default_feed_limits()
        } else {
            options.limits
        };
    let mut budget = ExpansionBudget::new(limits, bytes.len());
    parse_document_with_budget(
        bytes,
        content_type,
        family,
        options.filename,
        options.filename.unwrap_or("document"),
        options.forced_encoding,
        options.declared_charset,
        &mut budget,
        work,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal recursive document dispatcher threading shared ExpansionBudget and provenance"
)]
fn parse_document_with_budget(
    bytes: &[u8],
    content_type: &str,
    family: DocumentFamily,
    filename: Option<&str>,
    origin: &str,
    forced_encoding: Option<&'static Encoding>,
    declared_charset: Option<&str>,
    budget: &mut ExpansionBudget,
    work: &CountedWork,
) -> Result<ParsedDocument, ConvertError> {
    let inner = match family {
        DocumentFamily::Pdf => ParsedDocumentInner::Pdf(Box::new(parse_pdf_document(bytes, work)?)),
        DocumentFamily::Word(fmt) => {
            ParsedDocumentInner::Word(Box::new(parse_word_document_with_budget(
                bytes,
                fmt,
                budget,
                forced_encoding,
                declared_charset,
                work,
            )?))
        }
        DocumentFamily::Spreadsheet => {
            ParsedDocumentInner::Spreadsheet(Box::new(parse_spreadsheet_document_with_budget(
                bytes,
                content_type,
                budget,
                SheetLimits::default(),
                work,
            )?))
        }
        DocumentFamily::Ebook => ParsedDocumentInner::Ebook(Box::new(
            parse_ebook_document_with_budget(bytes, content_type, budget, work)?,
        )),
        DocumentFamily::Feed => {
            let opts = FeedParseOptions {
                forced_encoding,
                declared_charset,
                ..FeedParseOptions::default()
            };
            ParsedDocumentInner::Feed(Box::new(parse_feed(
                bytes,
                content_type,
                &opts,
                budget,
                work,
            )?))
        }
        DocumentFamily::Archive(fmt) => ParsedDocumentInner::Archive(Box::new(
            parse_archive_recursive(bytes, fmt, origin, forced_encoding, budget, work)?,
        )),
        DocumentFamily::Mail(fmt) => ParsedDocumentInner::Mail(Box::new(parse_mail_recursive(
            bytes,
            fmt,
            origin,
            forced_encoding,
            budget,
            work,
        )?)),
        DocumentFamily::Source => {
            let src_input = SourceInput {
                bytes,
                content_type,
                filename,
                forced_encoding,
                declared_charset,
            };
            ParsedDocumentInner::Source(Box::new(parse_source_document_with_budget(
                &src_input, budget, work,
            )?))
        }
    };
    Ok(ParsedDocument { inner })
}

fn parse_archive_recursive(
    bytes: &[u8],
    format: ArchiveFormat,
    origin: &str,
    forced_encoding: Option<&'static Encoding>,
    budget: &mut ExpansionBudget,
    work: &CountedWork,
) -> Result<DispatchedArchive<NestedDispatchOutcome>, ConvertError> {
    parse_archive_with_dispatch(bytes, format, origin, budget, work, |member, budget| {
        let Some(member_bytes) = member.extracted_bytes() else {
            return Ok(NestedDispatchOutcome::Refused);
        };
        dispatch_nested_payload(
            member_bytes,
            None,
            member.normalized_path.as_deref(),
            &member.origin,
            forced_encoding,
            budget,
            work,
        )
    })
}

fn parse_mail_recursive(
    bytes: &[u8],
    format: MailFormat,
    origin: &str,
    forced_encoding: Option<&'static Encoding>,
    budget: &mut ExpansionBudget,
    work: &CountedWork,
) -> Result<DispatchedMailbox<NestedDispatchOutcome>, ConvertError> {
    parse_mail_with_dispatch(
        bytes,
        format,
        origin,
        forced_encoding,
        budget,
        work,
        |attachment, budget| {
            let Some(att_bytes) = attachment.extracted_bytes() else {
                return Ok(NestedDispatchOutcome::Refused);
            };
            let att_filename = attachment
                .normalized_filename
                .as_deref()
                .or(attachment.raw_filename.as_deref());
            let declared_ct = (!attachment
                .content_type
                .eq_ignore_ascii_case("application/octet-stream"))
            .then_some(attachment.content_type.as_str());
            dispatch_nested_payload(
                att_bytes,
                declared_ct,
                att_filename,
                &attachment.origin,
                forced_encoding,
                budget,
                work,
            )
        },
    )
}

fn dispatch_nested_payload(
    bytes: &[u8],
    declared_ct: Option<&str>,
    filename: Option<&str>,
    origin: &str,
    forced_encoding: Option<&'static Encoding>,
    budget: &mut ExpansionBudget,
    work: &CountedWork,
) -> Result<NestedDispatchOutcome, ConvertError> {
    let (essence, header_charset) = classify_convert_content_type(declared_ct, bytes, filename);
    if matches!(essence.as_str(), "text/html" | "application/xhtml+xml") {
        return Ok(dispatch_nested_html(
            bytes,
            essence,
            header_charset.as_deref(),
            forced_encoding,
            work,
        ));
    }
    let Some(family) = resolve_document_family(&essence) else {
        return Ok(NestedDispatchOutcome::Skipped {
            detail: format!("unsupported nested content type `{essence}`"),
        });
    };
    match parse_document_with_budget(
        bytes,
        &essence,
        family,
        filename,
        origin,
        forced_encoding,
        header_charset.as_deref(),
        budget,
        work,
    ) {
        Ok(parsed) => Ok(NestedDispatchOutcome::Parsed(
            parsed.into_dispatched_content(),
        )),
        Err(err) if is_limit_exceeded(&err) => Err(err),
        Err(err) => Ok(NestedDispatchOutcome::Skipped {
            detail: err.to_string(),
        }),
    }
}

const fn is_limit_exceeded(err: &ConvertError) -> bool {
    matches!(
        err,
        ConvertError::LimitExceeded { .. }
            | ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                ..
            }
    )
}

fn dispatch_nested_html(
    bytes: &[u8],
    essence: String,
    header_charset: Option<&str>,
    forced_encoding: Option<&'static Encoding>,
    work: &CountedWork,
) -> NestedDispatchOutcome {
    let Ok(decoded) = decode_text_bytes_for(bytes, &essence, forced_encoding, header_charset)
    else {
        return NestedDispatchOutcome::Skipped {
            detail: format!("unresolved character encoding for nested `{essence}`"),
        };
    };
    let parsed = crate::formats::parse_html_document(work, &decoded.text);
    let request = FormatsRequest {
        markdown: Some(goodfetch_protocol::page::MarkdownFormat::Asked(
            goodfetch_protocol::page::Asked,
        )),
        text: Some(goodfetch_protocol::page::Asked),
        tables: Some(goodfetch_protocol::page::TablesFormat::Asked(
            goodfetch_protocol::page::Asked,
        )),
        ..FormatsRequest::default()
    };
    let document = crate::formats::Document {
        html: &decoded.text,
        url: "",
        base_url: "",
        serialization: crate::formats::Serialization::Served,
    };
    let context = crate::formats::Context {
        work: work.clone(),
        ..crate::formats::Context::default()
    };
    let formats =
        crate::formats::measured_formats_of(&document, &parsed, &request, &context).formats;
    NestedDispatchOutcome::Parsed(DispatchedContent {
        content_type: essence,
        text: formats.text.unwrap_or_default(),
        markdown: formats.markdown.unwrap_or_default(),
        tables: formats.tables.unwrap_or_default(),
        omissions: Vec::new(),
    })
}

/// Projects a cached [`ParsedDocument`] into a [`ConvertResult`] without
/// re-parsing.
///
/// # Errors
///
/// Propagates [`ConvertError::Unsupported`] when requested formats or `fields`
/// are incompatible with the document's family.
pub fn document_convert_result(
    parsed: &ParsedDocument,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
    base_url: Option<String>,
    raw_bytes_length: u64,
) -> Result<ConvertResult, ConvertError> {
    match &parsed.inner {
        ParsedDocumentInner::Archive(doc) => {
            project_dispatched_convert(doc.as_ref(), formats, fields, base_url, raw_bytes_length)
        }
        ParsedDocumentInner::Mail(doc) => {
            project_dispatched_convert(doc.as_ref(), formats, fields, base_url, raw_bytes_length)
        }
        _ => {
            let output = parsed
                .direct_output()
                .expect("invariant: non-container parsed document always yields output");
            validate_family_convert_formats(output.content_type, formats, fields, parsed.policy())?;
            Ok(project_convert_result(
                output,
                formats,
                base_url,
                raw_bytes_length,
                || parsed.metadata(),
                |include_md, include_layout| parsed.project_pages(include_md, include_layout),
            ))
        }
    }
}

/// Projects a cached [`ParsedDocument`] into a [`PageFormats`] answer for
/// `page.formats` without re-parsing.
///
/// # Errors
///
/// Propagates [`ConvertError::Unsupported`] when `request` names incompatible
/// formats or unavailable OCR, or [`ConvertError::PassageInvalid`] when PDF
/// passages are requested without raw source bytes.
pub fn document_page_formats(
    parsed: &ParsedDocument,
    request: &FormatsRequest,
    url: &str,
) -> Result<PageFormats, ConvertError> {
    parsed.page_formats_with_options(None, request, None, None, url)
}
