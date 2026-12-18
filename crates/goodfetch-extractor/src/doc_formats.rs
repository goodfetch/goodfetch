//! Shared format-compatibility validation and `ConvertResult` / `PageFormats`
//! projection helpers for built-in non-HTML document parsers (`word`,
//! `spreadsheet`, `feeds`, `archive`, `mail`, `ebook`, `source`; spec #4755).

use std::collections::BTreeMap;

use goodfetch_protocol::convert::{
    ConvertEncodingSource, ConvertFormats, ConvertResult, ConvertUnsupportedReason,
    DocumentOmission, DocumentOmissionReason, DocumentPage, DocumentTextStatus,
};
use goodfetch_protocol::page::{FormatsRequest, Metadata, PageFormats, Table};
use serde_json::Map;

use crate::convert_error::ConvertError;

/// Extracted content produced by dispatching one admitted archive member or
/// email attachment through Goodfetch's offline document parsers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DispatchedContent {
    /// Resolved MIME type essence of the nested document.
    pub(crate) content_type: String,
    /// Extracted plain text from the nested document.
    pub(crate) text: String,
    /// Extracted Markdown from the nested document.
    pub(crate) markdown: String,
    /// Extracted structured tables from the nested document.
    pub(crate) tables: Vec<Table>,
    /// Explicit omissions reported while parsing the nested document.
    pub(crate) omissions: Vec<DocumentOmission>,
}

/// Outcome of dispatching one archive member or email attachment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NestedDispatchOutcome {
    /// Member or attachment was already refused during container extraction.
    Refused,
    /// Extracted payload was parsed cleanly by a built-in document parser.
    Parsed(DispatchedContent),
    /// Extracted payload had no built-in converter or failed per-member parsing
    /// without violating container safety/expansion budgets.
    Skipped {
        /// Diagnostic reason recorded as an explicit omission.
        detail: String,
    },
}

/// Collects structured tables across dispatched nested outcomes in order.
pub(crate) fn collect_nested_tables(outcomes: &[NestedDispatchOutcome]) -> Vec<Table> {
    outcomes
        .iter()
        .filter_map(|outcome| match outcome {
            NestedDispatchOutcome::Parsed(content) => Some(content.tables.as_slice()),
            NestedDispatchOutcome::Refused | NestedDispatchOutcome::Skipped { .. } => None,
        })
        .flatten()
        .cloned()
        .collect()
}

/// Appends nested document omissions and skipped-member diagnostics with parent
/// provenance onto `omissions`.
pub(crate) fn append_nested_omissions<'a>(
    omissions: &mut Vec<DocumentOmission>,
    items: impl Iterator<Item = (usize, &'a str, &'a NestedDispatchOutcome)>,
) {
    for (position, origin, outcome) in items {
        let pos = Some(u32::try_from(position).unwrap_or(u32::MAX));
        match outcome {
            NestedDispatchOutcome::Refused => {}
            NestedDispatchOutcome::Parsed(content) => {
                for nested in &content.omissions {
                    let detail = match &nested.detail {
                        Some(d) => format!("{origin}: {d}"),
                        None => origin.to_owned(),
                    };
                    omissions.push(DocumentOmission {
                        page: pos,
                        reason: nested.reason,
                        detail: Some(detail),
                    });
                }
            }
            NestedDispatchOutcome::Skipped { detail } => {
                omissions.push(DocumentOmission {
                    page: pos,
                    reason: DocumentOmissionReason::UnreadablePage,
                    detail: Some(format!("{origin}: {detail}")),
                });
            }
        }
    }
}

/// Returns whether any dispatched nested outcome produced non-empty text.
pub(crate) fn any_nested_text(outcomes: &[NestedDispatchOutcome]) -> bool {
    outcomes.iter().any(|outcome| match outcome {
        NestedDispatchOutcome::Parsed(content) => !content.text.trim().is_empty(),
        NestedDispatchOutcome::Refused | NestedDispatchOutcome::Skipped { .. } => false,
    })
}

/// Declared `document.convert` and `page.formats` capabilities for one
/// non-HTML document family.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FamilyFormatPolicy {
    /// Human-readable family label used in actionable fix messages.
    pub(crate) family: &'static str,
    /// Whether structured `tables` are supported.
    pub(crate) tables: bool,
    /// Whether `per_page_markdown` is supported.
    pub(crate) per_page_markdown: bool,
    /// Comma-separated list of supported format names for fix messages.
    pub(crate) supported_list: &'static str,
}

/// Extracted document fields projected into [`ConvertResult`] or [`PageFormats`].
pub(crate) struct DocumentOutput<'a> {
    /// Canonical MIME type essence.
    pub(crate) content_type: &'a str,
    /// Canonical WHATWG encoding name when decoded from text bytes.
    pub(crate) encoding: Option<String>,
    /// ADR 0119 encoding origin when decoded from text bytes.
    pub(crate) encoding_source: Option<ConvertEncodingSource>,
    /// Combined Markdown rendering.
    pub(crate) markdown: &'a str,
    /// Combined plain-text rendering.
    pub(crate) text: &'a str,
    /// Extracted structured tables when supported by the family.
    pub(crate) tables: Option<&'a [Table]>,
    /// Overall selectable-text status.
    pub(crate) text_status: DocumentTextStatus,
    /// Explicit omissions recorded during parsing.
    pub(crate) omissions: &'a [DocumentOmission],
}

/// Validates requested `document.convert` formats and CSS `fields` against
/// `policy` BEFORE parsing so incompatible requests fail immediately.
pub(crate) fn validate_family_convert_formats(
    content_type: &str,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
    policy: &FamilyFormatPolicy,
) -> Result<(), ConvertError> {
    if formats.ocr == Some(true) {
        return Err(ocr_unavailable(content_type, policy.family));
    }
    if formats.html.is_some()
        || !fields.is_empty()
        || formats.links == Some(true)
        || formats.images == Some(true)
        || formats.contacts == Some(true)
        || formats.layout == Some(true)
        || (!policy.tables && formats.tables == Some(true))
        || (!policy.per_page_markdown && formats.per_page_markdown == Some(true))
    {
        return Err(ConvertError::Unsupported {
            content_type: Some(content_type.to_owned()),
            reason: ConvertUnsupportedReason::IncompatibleFormats,
            fix: format!(
                "{} conversion supports {}; omit unsupported HTML, CSS `fields`, or layout formats.",
                policy.family, policy.supported_list
            ),
        });
    }
    Ok(())
}

/// Validates requested `page.formats` options against `policy` BEFORE parsing.
pub(crate) fn validate_family_page_formats(
    content_type: &str,
    request: &FormatsRequest,
    policy: &FamilyFormatPolicy,
) -> Result<(), ConvertError> {
    if request.ocr.is_some() {
        return Err(ocr_unavailable(content_type, policy.family));
    }
    if request.html.is_some()
        || request.links.is_some()
        || request.images.is_some()
        || request.media.is_some()
        || request.contacts.is_some()
        || request.passages.is_some()
        || request.layout.is_some()
        || (!policy.tables && request.tables.is_some())
        || (!policy.per_page_markdown && request.per_page_markdown.is_some())
    {
        return Err(ConvertError::Unsupported {
            content_type: Some(content_type.to_owned()),
            reason: ConvertUnsupportedReason::IncompatibleFormats,
            fix: format!(
                "{} `page.formats` supports {}; omit unsupported HTML, passage, or layout formats.",
                policy.family, policy.supported_list
            ),
        });
    }
    Ok(())
}

/// Projects extracted document data into a [`ConvertResult`].
pub(crate) fn project_convert_result(
    output: DocumentOutput<'_>,
    formats: ConvertFormats,
    base_url: Option<String>,
    raw_bytes_length: u64,
    metadata: impl FnOnce() -> Metadata,
    pages: impl FnOnce(bool) -> Option<Vec<DocumentPage>>,
) -> ConvertResult {
    ConvertResult {
        content_type: output.content_type.to_owned(),
        encoding: output.encoding,
        encoding_source: output.encoding_source,
        base_url,
        main_content: None,
        markdown: (formats.markdown == Some(true)).then(|| output.markdown.to_owned()),
        text: (formats.text == Some(true)).then(|| output.text.to_owned()),
        html: None,
        links: None,
        images: None,
        tables: (formats.tables == Some(true))
            .then(|| output.tables.map(<[Table]>::to_vec))
            .flatten(),
        metadata: (formats.metadata == Some(true)).then(metadata),
        contacts: None,
        fields: Map::new(),
        text_status: Some(output.text_status),
        pages: pages(formats.per_page_markdown == Some(true)),
        omissions: output.omissions.to_vec(),
        raw_bytes_length,
    }
}

/// Projects extracted document data into a [`PageFormats`] answer.
pub(crate) fn project_page_formats(
    output: &DocumentOutput<'_>,
    request: &FormatsRequest,
    url: &str,
    metadata: impl FnOnce() -> Metadata,
    pages: impl FnOnce(bool) -> Option<Vec<DocumentPage>>,
) -> PageFormats {
    PageFormats {
        url: url.to_owned(),
        base_url: url.to_owned(),
        main_content: None,
        markdown: request.markdown.map(|_| output.markdown.to_owned()),
        html: None,
        text: request.text.map(|_| output.text.to_owned()),
        links: None,
        images: None,
        media: None,
        tables: request
            .tables
            .and_then(|_| output.tables.map(<[Table]>::to_vec)),
        metadata: request.metadata.map(|_| metadata()),
        contacts: None,
        passages: None,
        resolved: None,
        text_status: Some(output.text_status),
        pages: pages(request.per_page_markdown.is_some()),
        omissions: (!output.omissions.is_empty()).then(|| output.omissions.to_vec()),
    }
}

/// Projection interface implemented by dispatched containers (`archive`, `mail`).
pub(crate) trait DispatchedContainer {
    fn content_type(&self) -> &'static str;
    fn policy(&self) -> &'static FamilyFormatPolicy;
    fn text_status(&self) -> DocumentTextStatus;
    fn render_markdown(&self) -> String;
    fn render_text(&self) -> String;
    fn tables(&self) -> Vec<Table>;
    fn omissions(&self) -> Vec<DocumentOmission>;
    fn metadata(&self) -> Metadata;
}

/// Projects a dispatched container (`archive` or `mail`) into [`ConvertResult`].
pub(crate) fn project_dispatched_convert(
    parsed: &impl DispatchedContainer,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
    base_url: Option<String>,
    raw_bytes_length: u64,
) -> Result<ConvertResult, ConvertError> {
    let content_type = parsed.content_type();
    validate_family_convert_formats(content_type, formats, fields, parsed.policy())?;
    let md = (formats.markdown == Some(true)).then(|| parsed.render_markdown());
    let txt = (formats.text == Some(true)).then(|| parsed.render_text());
    let tbls = (formats.tables == Some(true)).then(|| parsed.tables());
    let omissions = parsed.omissions();
    Ok(project_convert_result(
        DocumentOutput {
            content_type,
            encoding: None,
            encoding_source: None,
            markdown: md.as_deref().unwrap_or(""),
            text: txt.as_deref().unwrap_or(""),
            tables: tbls.as_deref(),
            text_status: parsed.text_status(),
            omissions: &omissions,
        },
        formats,
        base_url,
        raw_bytes_length,
        || parsed.metadata(),
        |_| None,
    ))
}

/// Projects a dispatched container (`archive` or `mail`) into [`PageFormats`].
pub(crate) fn project_dispatched_page(
    parsed: &impl DispatchedContainer,
    request: &FormatsRequest,
    url: &str,
) -> Result<PageFormats, ConvertError> {
    let content_type = parsed.content_type();
    validate_family_page_formats(content_type, request, parsed.policy())?;
    let md = request.markdown.map(|_| parsed.render_markdown());
    let txt = request.text.map(|_| parsed.render_text());
    let tbls = request.tables.map(|_| parsed.tables());
    let omissions = parsed.omissions();
    Ok(project_page_formats(
        &DocumentOutput {
            content_type,
            encoding: None,
            encoding_source: None,
            markdown: md.as_deref().unwrap_or(""),
            text: txt.as_deref().unwrap_or(""),
            tables: tbls.as_deref(),
            text_status: parsed.text_status(),
            omissions: &omissions,
        },
        request,
        url,
        || parsed.metadata(),
        |_| None,
    ))
}

fn ocr_unavailable(content_type: &str, family: &str) -> ConvertError {
    ConvertError::Unsupported {
        content_type: Some(content_type.to_owned()),
        reason: ConvertUnsupportedReason::OcrAssetsUnavailable,
        fix: format!("Local OCR is not available in this build; omit `ocr` for {family}."),
    }
}
