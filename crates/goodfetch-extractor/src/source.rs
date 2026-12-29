//! Bounded offline plain-text, Markdown, and source-code conversion
//! (spec #4755, #4859; ADR 0119).
//!
//! Pure over caller-supplied bytes: zero network I/O, zero filesystem I/O,
//! zero encoding guessing (strictly delegates to
//! [`crate::bounded_io::decode_text_bytes_for`]), exact code indentation
//! preservation, collision-safe code fences, fence-aware Markdown heading
//! extraction, malicious reference neutralization, and explicit binary refusal.

mod markdown;
mod sanitize;
mod types;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use encoding_rs::Encoding;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{
    ConvertEncodingSource, ConvertUnsupportedReason, DocumentTextStatus,
};
use goodfetch_protocol::page::Metadata;

pub(crate) use self::types::{
    SourceKind, SourceTypeSpec, is_supported_source_content_type, sniff_source_content_type,
    source_type_for_content_type, source_type_for_extension,
};
use self::types::{
    contains_binary_control_chars, refined_fence_language, reject_binary_payload_bytes,
};
use crate::bounded_io::{
    ExpansionBudget, decode_text_bytes_for, limit_exceeded_error, unreadable_document_error,
};
use crate::convert_error::ConvertError;
use crate::doc_formats::code;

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

/// Parses a Markdown, plain-text, or source-code document while honoring a
/// caller-supplied [`ExpansionBudget`].
pub(crate) fn parse_source_document_with_budget(
    input: &SourceInput<'_>,
    budget: &mut ExpansionBudget,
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

    if budget.depth() == 0 {
        budget.reserve_bytes(input.bytes.len())?;
    }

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
                    lang: parsed_md.lang,
                    meta,
                    ..Metadata::default()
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
                    meta,
                    ..Metadata::default()
                },
                neutralized_references: 0,
            }
        }
        SourceKind::Code => {
            let fence_lang = refined_fence_language(spec, filename);
            let mut markdown = String::new();
            code::append_fenced(&mut markdown, normalized, fence_lang);
            let mut meta = BTreeMap::new();
            meta.insert("source_kind".to_owned(), "code".to_owned());
            if !fence_lang.is_empty() {
                meta.insert("language".to_owned(), fence_lang.to_owned());
            }
            RenderedSource {
                language: fence_lang.to_owned(),
                headings: Vec::new(),
                text: normalized.to_owned(),
                markdown,
                metadata: Metadata {
                    meta,
                    ..Metadata::default()
                },
                neutralized_references: 0,
            }
        }
    }
}

pub(crate) fn source_text_status(parsed: &ParsedSource) -> DocumentTextStatus {
    if parsed.text.trim().is_empty() {
        DocumentTextStatus::InsufficientText
    } else {
        DocumentTextStatus::Present
    }
}
