//! Bounded offline plain-text, Markdown, and source-code conversion
//! (spec #4755, #4859; ADR 0119).
//!
//! Pure over caller-supplied bytes: zero network I/O, zero filesystem I/O,
//! zero encoding guessing (strictly delegates to
//! [`crate::bounded_io::decode_text_bytes_for`]), exact code indentation
//! preservation, collision-safe code fences, fence-aware Markdown heading
//! extraction, malicious reference neutralization, and explicit binary refusal.

#![cfg_attr(
    not(test),
    expect(
        dead_code,
        unused_imports,
        reason = "wired into convert.rs and lib.rs by #4755-p2 integration worker"
    )
)]

mod code;
mod markdown;
mod sanitize;
mod types;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use encoding_rs::Encoding;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{
    ConvertEncodingSource, ConvertFormats, ConvertResult, ConvertUnsupportedReason,
    DocumentTextStatus,
};
use goodfetch_protocol::page::{FormatsRequest, Metadata, PageFormats};
use serde_json::Map;

pub(crate) use self::types::{
    SUPPORTED_SOURCE_TYPES, SourceKind, SourceTypeSpec, is_supported_source_content_type,
    sniff_source_content_type, source_type_for_content_type, source_type_for_extension,
};
use self::types::{
    contains_binary_control_chars, refined_fence_language, reject_binary_payload_bytes,
};
use crate::bounded_io::{
    ExpansionBudget, ExpansionLimits, decode_text_bytes_for, limit_exceeded_error,
    unreadable_document_error,
};
use crate::convert_error::ConvertError;

/// Maximum extracted output bytes across text + Markdown (32 MiB).
pub(crate) const MAX_SOURCE_OUTPUT_BYTES: usize = 32 * 1024 * 1024;

/// One heading extracted from a Markdown document outside fenced code blocks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SourceHeading {
    /// Heading depth (`1..=6`).
    pub level: u8,
    /// Clean heading text.
    pub text: String,
    /// 1-based line number in the normalized Markdown input.
    pub line: usize,
}

/// Inputs to [`parse_source_document`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct SourceInput<'a> {
    /// Raw document bytes.
    pub bytes: &'a [u8],
    /// Declared or resolved MIME type essence (for example `text/markdown`, `text/x-rust`).
    pub content_type: &'a str,
    /// Optional filename hint used only for extension refinement or metadata.
    pub filename: Option<&'a str>,
    /// Optional forced WHATWG encoding label already resolved to an [`Encoding`].
    pub forced_encoding: Option<&'static Encoding>,
    /// Optional `charset` parameter from a declared `Content-Type` header.
    pub declared_charset: Option<&'a str>,
}

/// A parsed source, plain-text, or Markdown document ready for projection into
/// [`ConvertResult`] or [`PageFormats`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParsedSource {
    /// Resolved canonical MIME type essence.
    pub content_type: String,
    /// Semantic kind (`Markdown`, `PlainText`, or `Code`).
    pub kind: SourceKind,
    /// Markdown code-fence language (`""` for plain text / Markdown).
    pub language: String,
    /// Canonical WHATWG encoding name used to decode the bytes.
    pub encoding: String,
    /// ADR 0119 origin of the resolved encoding.
    pub encoding_source: ConvertEncodingSource,
    /// Extracted headings (non-empty for Markdown with headings).
    pub headings: Vec<SourceHeading>,
    /// Extracted plain text preserving code indentation verbatim.
    pub text: String,
    /// Rendered or sanitized Markdown preserving code indentation and safe fences.
    pub markdown: String,
    /// Document metadata (title from frontmatter/first heading, language, etc.).
    pub metadata: Metadata,
    /// Number of malicious links/references neutralized (Markdown).
    pub neutralized_references: usize,
}

/// Parses a Markdown, plain-text, or source-code document once, counting one
/// [`Row::PageDocumentParses`] and zero [`Row::PageParses`].
///
/// Explicitly refuses unsupported MIME types and binary payloads, and decodes
/// strictly via [`crate::bounded_io::decode_text_bytes_for`] (never guessing).
pub(crate) fn parse_source_document(
    input: &SourceInput<'_>,
    limits: ExpansionLimits,
    work: &CountedWork,
) -> Result<ParsedSource, ConvertError> {
    let Some(mut spec) = source_type_for_content_type(input.content_type) else {
        return Err(ConvertError::Unsupported {
            content_type: Some(input.content_type.trim().to_ascii_lowercase()),
            reason: ConvertUnsupportedReason::UnsupportedContentType,
            fix: format!(
                "`{}` is not a supported source or Markdown content type; supply `text/markdown`, `text/plain`, or a supported source-code MIME type.",
                input.content_type
            ),
        });
    };

    if spec.content_type == "text/plain"
        && let Some(name) = input.filename
        && let Some(ext_spec) = source_type_for_extension(name)
    {
        spec = ext_spec;
    }

    let mut budget = ExpansionBudget::new(limits, input.bytes.len());
    budget.reserve_bytes(input.bytes.len())?;

    reject_binary_payload_bytes(input.bytes, input.forced_encoding, input.declared_charset)?;

    let decoded = decode_text_bytes_for(
        input.bytes,
        spec.content_type,
        input.forced_encoding,
        input.declared_charset,
    )?;

    if contains_binary_control_chars(&decoded.text) {
        return Err(unreadable_document_error(
            "source payload appears to be binary (contains NUL or disallowed control characters)"
                .to_owned(),
        ));
    }

    work.count(Row::PageDocumentParses);

    let normalized = code::normalize_line_endings(&decoded.text);
    let encoding = decoded.resolved.encoding.name().to_owned();
    let encoding_source = decoded.encoding_source();

    let rendered = render_source_kind(spec, &normalized, input.filename);
    let output_total = rendered.text.len().saturating_add(rendered.markdown.len());
    if output_total > MAX_SOURCE_OUTPUT_BYTES {
        return Err(limit_exceeded_error(format!(
            "source output ({output_total} bytes) exceeded limit ({MAX_SOURCE_OUTPUT_BYTES} bytes)"
        )));
    }

    Ok(ParsedSource {
        content_type: spec.content_type.to_owned(),
        kind: spec.kind,
        language: rendered.language,
        encoding,
        encoding_source,
        headings: rendered.headings,
        text: rendered.text,
        markdown: rendered.markdown,
        metadata: rendered.metadata,
        neutralized_references: rendered.neutralized_references,
    })
}

struct RenderedSource {
    language: String,
    headings: Vec<SourceHeading>,
    text: String,
    markdown: String,
    metadata: Metadata,
    neutralized_references: usize,
}

fn render_source_kind(
    spec: &'static SourceTypeSpec,
    normalized: &str,
    filename: Option<&str>,
) -> RenderedSource {
    match spec.kind {
        SourceKind::Markdown => {
            let parsed_md = markdown::parse_markdown(normalized);
            let mut meta = parsed_md.frontmatter_meta;
            meta.entry("source_kind".to_owned())
                .or_insert_with(|| "markdown".to_owned());
            RenderedSource {
                language: String::new(),
                headings: parsed_md.headings,
                text: parsed_md.text,
                markdown: parsed_md.markdown,
                metadata: Metadata {
                    title: parsed_md.title,
                    description: parsed_md.description,
                    canonical: None,
                    lang: parsed_md.lang,
                    open_graph: Vec::new(),
                    twitter: Vec::new(),
                    json_ld: Vec::new(),
                    microdata: Vec::new(),
                    meta,
                },
                neutralized_references: parsed_md.neutralized_references,
            }
        }
        SourceKind::PlainText => {
            let mut meta = BTreeMap::new();
            meta.insert("source_kind".to_owned(), "plain_text".to_owned());
            RenderedSource {
                language: String::new(),
                headings: Vec::new(),
                text: normalized.to_owned(),
                markdown: normalized.to_owned(),
                metadata: Metadata {
                    title: None,
                    description: None,
                    canonical: None,
                    lang: None,
                    open_graph: Vec::new(),
                    twitter: Vec::new(),
                    json_ld: Vec::new(),
                    microdata: Vec::new(),
                    meta,
                },
                neutralized_references: 0,
            }
        }
        SourceKind::Code => {
            let fence_lang = refined_fence_language(spec, filename);
            let fenced_md = code::wrap_fenced_code(normalized, fence_lang);
            let mut meta = BTreeMap::new();
            meta.insert("source_kind".to_owned(), "code".to_owned());
            if !fence_lang.is_empty() {
                meta.insert("language".to_owned(), fence_lang.to_owned());
            }
            RenderedSource {
                language: fence_lang.to_owned(),
                headings: Vec::new(),
                text: normalized.to_owned(),
                markdown: fenced_md,
                metadata: Metadata {
                    title: None,
                    description: None,
                    canonical: None,
                    lang: None,
                    open_graph: Vec::new(),
                    twitter: Vec::new(),
                    json_ld: Vec::new(),
                    microdata: Vec::new(),
                    meta,
                },
                neutralized_references: 0,
            }
        }
    }
}

/// Validates requested `document.convert` formats for a source/Markdown file BEFORE parsing.
pub(crate) fn validate_source_convert_formats(
    content_type: &str,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
) -> Result<(), ConvertError> {
    if formats.ocr == Some(true) {
        return Err(ConvertError::Unsupported {
            content_type: Some(content_type.to_owned()),
            reason: ConvertUnsupportedReason::OcrAssetsUnavailable,
            fix: "Local OCR is not available in this build; omit `ocr` for text/source files."
                .to_owned(),
        });
    }
    if formats.html.is_some()
        || formats.per_page_markdown == Some(true)
        || formats.layout == Some(true)
    {
        return Err(incompatible_source_format(
            content_type,
            "Source and Markdown conversion supports `markdown`, `text`, and `metadata`; omit `html`, `per_page_markdown`, and `layout`.",
        ));
    }
    if !fields.is_empty() {
        return Err(incompatible_source_format(
            content_type,
            "CSS `fields` apply only to HTML documents; omit `fields` for source and Markdown inputs.",
        ));
    }
    if formats.links == Some(true)
        || formats.images == Some(true)
        || formats.tables == Some(true)
        || formats.contacts == Some(true)
    {
        return Err(incompatible_source_format(
            content_type,
            "Source and Markdown conversion supports `markdown`, `text`, and `metadata`; omit HTML-only formats (`links`, `images`, `tables`, `contacts`).",
        ));
    }
    Ok(())
}

/// Projects a [`ParsedSource`] into a protocol [`ConvertResult`].
pub(crate) fn source_convert_result(
    parsed: &ParsedSource,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
    base_url: Option<String>,
    raw_bytes_length: u64,
) -> Result<ConvertResult, ConvertError> {
    validate_source_convert_formats(&parsed.content_type, formats, fields)?;
    let text_status = if parsed.text.trim().is_empty() {
        DocumentTextStatus::InsufficientText
    } else {
        DocumentTextStatus::Present
    };

    Ok(ConvertResult {
        content_type: parsed.content_type.clone(),
        encoding: Some(parsed.encoding.clone()),
        encoding_source: Some(parsed.encoding_source),
        base_url,
        main_content: None,
        markdown: (formats.markdown == Some(true)).then(|| parsed.markdown.clone()),
        text: (formats.text == Some(true)).then(|| parsed.text.clone()),
        html: None,
        links: None,
        images: None,
        tables: None,
        metadata: (formats.metadata == Some(true)).then(|| parsed.metadata.clone()),
        contacts: None,
        fields: Map::new(),
        text_status: Some(text_status),
        pages: None,
        omissions: Vec::new(),
        raw_bytes_length,
    })
}

/// Validates `page.formats` compatibility for a source/Markdown file BEFORE parsing.
pub(crate) fn validate_source_page_formats(
    content_type: &str,
    request: &FormatsRequest,
) -> Result<(), ConvertError> {
    if request.ocr.is_some() {
        return Err(ConvertError::Unsupported {
            content_type: Some(content_type.to_owned()),
            reason: ConvertUnsupportedReason::OcrAssetsUnavailable,
            fix: "Local OCR is not available in this build; omit `ocr` for text/source files."
                .to_owned(),
        });
    }
    if request.html.is_some() || request.per_page_markdown.is_some() || request.layout.is_some() {
        return Err(incompatible_source_format(
            content_type,
            "Source and Markdown `page.formats` supports `markdown`, `text`, and `metadata`; omit `html`, `per_page_markdown`, and `layout`.",
        ));
    }
    if request.links.is_some()
        || request.images.is_some()
        || request.media.is_some()
        || request.tables.is_some()
        || request.contacts.is_some()
        || request.passages.is_some()
    {
        return Err(incompatible_source_format(
            content_type,
            "Source and Markdown `page.formats` supports `markdown`, `text`, and `metadata`; omit HTML-only formats (`links`, `images`, `media`, `tables`, `contacts`, `passages`).",
        ));
    }
    Ok(())
}

/// Projects a [`ParsedSource`] into a [`PageFormats`] answer.
pub(crate) fn source_page_formats(
    parsed: &ParsedSource,
    request: &FormatsRequest,
    url: &str,
) -> Result<PageFormats, ConvertError> {
    validate_source_page_formats(&parsed.content_type, request)?;
    let text_status = if parsed.text.trim().is_empty() {
        DocumentTextStatus::InsufficientText
    } else {
        DocumentTextStatus::Present
    };

    Ok(PageFormats {
        url: url.to_owned(),
        base_url: url.to_owned(),
        main_content: None,
        markdown: request.markdown.map(|_| parsed.markdown.clone()),
        html: None,
        text: request.text.map(|_| parsed.text.clone()),
        links: None,
        images: None,
        media: None,
        tables: None,
        metadata: request.metadata.map(|_| parsed.metadata.clone()),
        contacts: None,
        passages: None,
        resolved: None,
        text_status: Some(text_status),
        pages: None,
        omissions: None,
    })
}

fn incompatible_source_format(content_type: &str, fix: &str) -> ConvertError {
    ConvertError::Unsupported {
        content_type: Some(content_type.to_owned()),
        reason: ConvertUnsupportedReason::IncompatibleFormats,
        fix: fix.to_owned(),
    }
}
