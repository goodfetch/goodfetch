//! Pure offline conversion of caller-supplied bytes (`document.convert`,
//! spec #4755, #4852, #4853; ADR 0119).
//!
//! Performs zero network I/O, zero filesystem I/O, zero browser launches, and
//! zero persistence. Character decoding follows ADR 0119's exact order via
//! `goodfetch_encoding::resolve_encoding`, and MIME sniffing caps untyped
//! inputs at `goodfetch_encoding::MAX_BYTES_TO_SNIFF` (1,024 bytes).

use std::collections::BTreeMap;

use encoding_rs::Encoding;
use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};
use goodfetch_encoding::{
    EncodingOrigin, Kind, content_type, declared_content_type, decode_with, resolve_encoding, sniff,
};
use goodfetch_protocol::convert::{
    ConvertEncodingSource, ConvertFormats, ConvertInvalidReason, ConvertResult,
    ConvertUnsupportedReason,
};
use goodfetch_protocol::page::{Asked, FormatsRequest, HtmlFormat, HtmlOptions, MarkdownFormat};
use serde_json::{Map, Value};
use url::Url;

use crate::formats::{Context, Document, Serialization, measured_formats_of, parse_html_document};
use crate::pdf::{
    PDF_CONTENT_TYPE, parse_pdf_document, pdf_convert_result, validate_pdf_convert_formats,
};

/// Inputs to pure offline conversion.
#[derive(Clone, Debug)]
pub struct ConvertInput<'a> {
    /// Raw bytes supplied by the caller.
    pub bytes: &'a [u8],
    /// Optional declared `Content-Type` header value.
    pub content_type: Option<&'a str>,
    /// Optional filename hint used only for sniffing when `content_type` is absent.
    pub filename: Option<&'a str>,
    /// Optional forced WHATWG encoding label.
    pub encoding: Option<&'a str>,
    /// Optional base URL used only to resolve relative references offline.
    pub base_url: Option<&'a str>,
    /// Requested output formats.
    pub formats: Option<ConvertFormats>,
    /// Named CSS or `xpath:` fields for HTML documents.
    pub fields: &'a BTreeMap<String, String>,
    /// Effective decoded input byte limit.
    pub max_bytes: u64,
}

/// Typed offline conversion errors mapped to `goodfetch-protocol` error codes
/// at the engine boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConvertError {
    /// Input bytes exceeded the effective byte limit.
    LimitExceeded {
        /// Actual byte count of the input.
        actual: u64,
        /// Effective limit in bytes.
        limit: u64,
    },
    /// Character encoding could not be determined offline without guessing.
    EncodingUnresolved {
        /// Resolved MIME type essence.
        content_type: String,
    },
    /// Content type, requested format combination, encoding label, base URL, or
    /// OCR asset requirement is unsupported.
    Unsupported {
        /// Resolved or declared MIME type when known.
        content_type: Option<String>,
        /// Typed refusal reason.
        reason: ConvertUnsupportedReason,
        /// Actionable fix message.
        fix: String,
    },
    /// Input document or field selector is malformed or exceeds safety limits.
    Invalid {
        /// Typed invalid reason.
        reason: ConvertInvalidReason,
        /// Diagnostic detail.
        detail: String,
        /// Actionable fix message.
        fix: String,
    },
}

/// Converts caller-supplied bytes offline into requested formats and fields.
///
/// # Errors
///
/// Returns [`ConvertError`] on input size limits, invalid `encoding` /
/// `base_url` / field selectors, unresolved offline character encoding,
/// incompatible or unsupported formats, unavailable OCR assets, or unreadable
/// document bytes.
pub fn convert_bytes(
    input: &ConvertInput<'_>,
    work: &CountedWork,
) -> Result<ConvertResult, ConvertError> {
    let raw_bytes_length = u64::try_from(input.bytes.len()).unwrap_or(u64::MAX);
    if raw_bytes_length > input.max_bytes {
        return Err(ConvertError::LimitExceeded {
            actual: raw_bytes_length,
            limit: input.max_bytes,
        });
    }

    let forced_encoding = match input.encoding {
        Some(label) => {
            let trimmed = label.trim();
            let Some(resolved) = Encoding::for_label(trimmed.as_bytes()) else {
                return Err(ConvertError::Unsupported {
                    content_type: None,
                    reason: ConvertUnsupportedReason::InvalidEncoding,
                    fix: format!(
                        "`{label}` is not a recognized WHATWG encoding label; pass a valid label such as `utf-8`, `windows-1252`, or `shift_jis`."
                    ),
                });
            };
            Some(resolved)
        }
        None => None,
    };

    let parsed_base_url = match input.base_url {
        Some(raw) => {
            let parsed = Url::parse(raw).map_err(|err| ConvertError::Unsupported {
                content_type: None,
                reason: ConvertUnsupportedReason::InvalidBaseUrl,
                fix: format!(
                    "`{raw}` is not a valid absolute URL ({err}); pass an absolute URL such as `https://example.com/page` or omit `base_url`."
                ),
            })?;
            Some(parsed)
        }
        None => None,
    };

    let formats = effective_formats(input.formats, input.fields);

    if formats.ocr == Some(true) {
        return Err(ConvertError::Unsupported {
            content_type: None,
            reason: ConvertUnsupportedReason::OcrAssetsUnavailable,
            fix: "Local OCR is not available in this build; omit `ocr` or use a document with selectable text.".to_owned(),
        });
    }

    let (essence, header_charset) = classify_input(input.content_type, input.bytes, input.filename);

    match essence.as_str() {
        "text/html" | "application/xhtml+xml" => convert_html(
            input,
            &essence,
            header_charset.as_deref(),
            forced_encoding,
            parsed_base_url.as_ref(),
            formats,
            raw_bytes_length,
            work,
        ),
        PDF_CONTENT_TYPE => {
            validate_pdf_convert_formats(formats, input.fields)?;
            let parsed = parse_pdf_document(input.bytes, work)?;
            pdf_convert_result(
                &parsed,
                formats,
                input.fields,
                parsed_base_url.map(String::from),
                raw_bytes_length,
            )
        }
        _ => Err(ConvertError::Unsupported {
            content_type: Some(essence.clone()),
            reason: ConvertUnsupportedReason::UnsupportedContentType,
            fix: format!(
                "`{essence}` has no built-in offline converter in this build; supply `text/html`, `application/xhtml+xml`, or `application/pdf`."
            ),
        }),
    }
}

fn effective_formats(
    requested: Option<ConvertFormats>,
    fields: &BTreeMap<String, String>,
) -> ConvertFormats {
    match requested {
        Some(formats) if !formats.is_empty() => formats,
        _ if !fields.is_empty() => ConvertFormats::default(),
        _ => ConvertFormats {
            markdown: Some(true),
            ..ConvertFormats::default()
        },
    }
}

fn classify_input(
    declared_header: Option<&str>,
    bytes: &[u8],
    filename: Option<&str>,
) -> (String, Option<String>) {
    match declared_content_type(declared_header) {
        Some(header) => {
            let (essence, charset) = content_type(header);
            (essence, charset.map(str::to_owned))
        }
        None if bytes.is_empty() => ("text/html".to_owned(), None),
        None => (sniff(bytes, filename.unwrap_or("")).to_owned(), None),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal HTML conversion pipeline keeping validated boundary inputs separate"
)]
fn convert_html(
    input: &ConvertInput<'_>,
    essence: &str,
    header_charset: Option<&str>,
    forced_encoding: Option<&'static Encoding>,
    base_url: Option<&Url>,
    formats: ConvertFormats,
    raw_bytes_length: u64,
    work: &CountedWork,
) -> Result<ConvertResult, ConvertError> {
    if formats.per_page_markdown == Some(true) || formats.layout == Some(true) {
        return Err(ConvertError::Unsupported {
            content_type: Some(essence.to_owned()),
            reason: ConvertUnsupportedReason::IncompatibleFormats,
            fix: "`per_page_markdown` and `layout` apply only to paginated documents (such as PDF); use `markdown` or `text` for HTML.".to_owned(),
        });
    }

    validate_fields(input.fields)?;

    let resolved = resolve_encoding(
        input.bytes,
        Kind::of(essence),
        header_charset,
        forced_encoding,
    )
    .ok_or_else(|| ConvertError::EncodingUnresolved {
        content_type: essence.to_owned(),
    })?;
    let decoded = decode_with(input.bytes, resolved);

    let formats_request = to_formats_request(formats);
    let parsed = parse_html_document(work, &decoded);
    let resolved_base = resolve_html_base_url(&parsed, base_url, work);
    let base_str = resolved_base.as_deref().unwrap_or("");
    let url_str = base_url.map_or("", Url::as_str);

    let document = Document {
        html: &decoded,
        url: url_str,
        base_url: base_str,
        serialization: Serialization::Served,
    };
    let context = Context {
        work: work.clone(),
        ..Context::default()
    };

    let page_formats = if formats_request_empty(&formats_request) {
        None
    } else {
        Some(measured_formats_of(&document, &parsed, &formats_request, &context).formats)
    };

    let fields = evaluate_html_fields(&parsed, input.fields, work)?;

    let encoding_source = match resolved.origin {
        EncodingOrigin::Bom => ConvertEncodingSource::Bom,
        EncodingOrigin::Forced => ConvertEncodingSource::Forced,
        EncodingOrigin::Header => ConvertEncodingSource::Header,
        EncodingOrigin::Meta => ConvertEncodingSource::Meta,
        EncodingOrigin::Utf8 => ConvertEncodingSource::Utf8,
    };

    Ok(ConvertResult {
        content_type: essence.to_owned(),
        encoding: Some(resolved.encoding.name().to_owned()),
        encoding_source: Some(encoding_source),
        base_url: resolved_base,
        main_content: page_formats.as_ref().and_then(|f| f.main_content),
        markdown: page_formats.as_ref().and_then(|f| f.markdown.clone()),
        text: page_formats.as_ref().and_then(|f| f.text.clone()),
        html: page_formats.as_ref().and_then(|f| f.html.clone()),
        links: page_formats.as_ref().and_then(|f| f.links.clone()),
        images: page_formats.as_ref().and_then(|f| f.images.clone()),
        tables: page_formats.as_ref().and_then(|f| f.tables.clone()),
        metadata: page_formats.as_ref().and_then(|f| f.metadata.clone()),
        contacts: page_formats.as_ref().and_then(|f| f.contacts.clone()),
        fields,
        text_status: None,
        pages: None,
        omissions: Vec::new(),
        raw_bytes_length,
    })
}

fn to_formats_request(formats: ConvertFormats) -> FormatsRequest {
    FormatsRequest {
        markdown: (formats.markdown == Some(true)).then_some(MarkdownFormat::Asked(Asked)),
        html: formats
            .html
            .map(|kind| HtmlFormat::Options(HtmlOptions { kind })),
        text: (formats.text == Some(true)).then_some(Asked),
        links: (formats.links == Some(true)).then_some(Asked),
        images: (formats.images == Some(true)).then_some(Asked),
        media: None,
        tables: (formats.tables == Some(true)).then_some(Asked),
        metadata: (formats.metadata == Some(true)).then_some(Asked),
        contacts: (formats.contacts == Some(true)).then_some(Asked),
        passages: None,
        per_page_markdown: None,
        layout: None,
        ocr: None,
    }
}

fn formats_request_empty(request: &FormatsRequest) -> bool {
    request.markdown.is_none()
        && request.html.is_none()
        && request.text.is_none()
        && request.links.is_none()
        && request.images.is_none()
        && request.media.is_none()
        && request.tables.is_none()
        && request.metadata.is_none()
        && request.contacts.is_none()
        && request.passages.is_none()
}

fn resolve_html_base_url(
    parsed: &ParsedHtml,
    supplied: Option<&Url>,
    work: &CountedWork,
) -> Option<String> {
    let matcher = work.literal_selector(Row::PageSelectorCompilations, "base[href]");
    let base_href = parsed
        .select_matcher(&matcher)
        .iter()
        .next()
        .and_then(|node| node.attr("href"))
        .map(|href| href.trim().to_owned())
        .filter(|href| !href.is_empty());

    match (supplied, base_href) {
        (Some(base), Some(href)) => Some(
            base.join(&href)
                .map_or_else(|_| base.as_str().to_owned(), String::from),
        ),
        (Some(base), None) => Some(base.as_str().to_owned()),
        (None, Some(href)) => Url::parse(&href).ok().map(String::from),
        (None, None) => None,
    }
}

fn validate_fields(fields: &BTreeMap<String, String>) -> Result<(), ConvertError> {
    for (name, selector) in fields {
        if name.starts_with('#') {
            return Err(ConvertError::Invalid {
                reason: ConvertInvalidReason::InvalidField,
                detail: format!("field `{name}` starts with reserved `#` prefix"),
                fix: "Rename the field so it does not start with `#`.".to_owned(),
            });
        }
        let trimmed = selector.trim();
        if trimmed.is_empty() {
            return Err(ConvertError::Invalid {
                reason: ConvertInvalidReason::InvalidField,
                detail: format!("field `{name}` has an empty selector"),
                fix: "Supply a valid CSS selector for this field.".to_owned(),
            });
        }
    }
    Ok(())
}

fn evaluate_html_fields(
    parsed: &ParsedHtml,
    fields: &BTreeMap<String, String>,
    work: &CountedWork,
) -> Result<Map<String, Value>, ConvertError> {
    let mut out = Map::new();
    for (name, selector) in fields {
        let trimmed = selector.trim();
        let matcher = work
            .selector(Row::PageSelectorCompilations, trimmed)
            .ok_or_else(|| ConvertError::Invalid {
                reason: ConvertInvalidReason::InvalidField,
                detail: format!("field `{name}` selector `{trimmed}` is not a valid CSS selector"),
                fix: "Supply a valid CSS selector for this field.".to_owned(),
            })?;
        let selection = parsed.select_matcher(&matcher);
        let value = selection.iter().next().map_or(Value::Null, |node| {
            let text = crate::whitespace::collapsed(&node.text());
            Value::String(text)
        });
        out.insert(name.clone(), value);
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
