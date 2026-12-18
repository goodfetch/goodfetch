//! Bounded offline e-book parsing (`.epub`, `.fb2`; spec #4755, #4859;
//! ADR 0119).
//!
//! Pure over caller-supplied bytes: zero network I/O, zero filesystem I/O, zero
//! external references, zero active content, and zero HTML DOM parses
//! (`Row::PageDocumentParses` counted once per document, zero `Row::PageParses`).

#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "wired into convert.rs and lib.rs by #4755-p2 integration worker"
    )
)]

mod epub;
mod fb2;
mod opf;
mod path;
mod xhtml;
mod xhtml_text;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{
    ConvertFormats, ConvertResult, ConvertUnsupportedReason, DocumentOmission,
    DocumentOmissionReason, DocumentPage, DocumentPageStatus, DocumentTextStatus,
};
use goodfetch_protocol::page::{FormatsRequest, Metadata, PageFormats};
use serde_json::Map;

use crate::bounded_io::ExpansionLimits;
use crate::convert_error::ConvertError;

/// Canonical MIME type essence for EPUB 2 & EPUB 3 e-books.
pub(crate) const EPUB_CONTENT_TYPE: &str = "application/epub+zip";

/// Canonical MIME type essence for `FictionBook` 2 XML e-books.
pub(crate) const FB2_CONTENT_TYPE: &str = "application/x-fictionbook+xml";

/// Supported e-book MIME type essences declared by `#4859`.
pub(crate) const SUPPORTED_EBOOK_CONTENT_TYPES: &[&str] = &[EPUB_CONTENT_TYPE, FB2_CONTENT_TYPE];

/// Supported e-book filename extensions declared by `#4859`.
pub(crate) const SUPPORTED_EBOOK_EXTENSIONS: &[&str] = &[".epub", ".fb2"];

/// Recognized but explicitly unsupported e-book MIME types (`.mobi`, `.azw`,
/// `.azw3`, `.lit`, `.lrf`, comic archives) refused with a clear actionable error.
pub(crate) const UNSUPPORTED_EBOOK_CONTENT_TYPES: &[&str] = &[
    "application/x-mobipocket-ebook",
    "application/vnd.amazon.ebook",
    "application/vnd.amazon.mobi8-ebook",
    "application/x-ms-reader",
    "application/x-sony-bbeb",
    "application/vnd.comicbook+zip",
    "application/vnd.comicbook-rar",
];

/// Recognized but explicitly unsupported e-book extensions.
pub(crate) const UNSUPPORTED_EBOOK_EXTENSIONS: &[&str] = &[
    ".mobi", ".azw", ".azw3", ".prc", ".kfx", ".lit", ".lrf", ".pdb", ".cbz", ".cbr",
];

/// Aggregate extracted text/Markdown ceiling across one e-book (16 MiB).
pub(crate) const MAX_EBOOK_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// Concrete e-book container format parsed by [`parse_ebook_document`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EbookFormat {
    /// EPUB 2 (`application/epub+zip`, OPF 2.x).
    Epub2,
    /// EPUB 3 (`application/epub+zip`, OPF 3.x).
    Epub3,
    /// `FictionBook` 2 (`application/x-fictionbook+xml`).
    Fb2,
}

/// One heading extracted from an e-book chapter in document order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EbookHeading {
    /// Heading depth (`1..=6`).
    pub level: u8,
    /// Collapsed heading text.
    pub text: String,
}

/// One spine chapter or section of a parsed e-book in original `1..=N` order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParsedEbookChapter {
    /// 1-based chapter/section number in original spine order.
    pub index: u32,
    /// OPF spine `idref` when parsed from EPUB.
    pub idref: Option<String>,
    /// Normalized in-archive member path when resolved from OPF manifest.
    pub href: Option<String>,
    /// Chapter title from first heading or `<head><title>`.
    pub title: Option<String>,
    /// Whether the OPF spine item is linear (`linear != "no"`).
    pub linear: bool,
    /// Outcome status for this chapter (`text`, `blank`, or `unreadable`).
    pub status: DocumentPageStatus,
    /// Headings extracted from this chapter in document order.
    pub headings: Vec<EbookHeading>,
    /// Extracted plain text for this chapter when present.
    pub text: Option<String>,
    /// Extracted Markdown for this chapter when present.
    pub markdown: Option<String>,
    /// Explicit omission reason when this chapter could not yield text.
    pub omission_reason: Option<DocumentOmissionReason>,
    /// Optional human-readable omission diagnostic detail.
    pub omission_detail: Option<String>,
}

/// An e-book parsed once into ordered chapters, combined text/Markdown,
/// explicit omissions, and package metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParsedEbook {
    /// Canonical MIME type essence (`application/epub+zip` or `application/x-fictionbook+xml`).
    pub content_type: String,
    /// Detected format variant (`Epub2`, `Epub3`, or `Fb2`).
    pub format: EbookFormat,
    /// Overall selectable-text status across chapters.
    pub text_status: DocumentTextStatus,
    /// Ordered spine chapters (`1..=N`), preserving omitted slots.
    pub chapters: Vec<ParsedEbookChapter>,
    /// Explicit omissions for missing/unreadable/blank chapters.
    pub omissions: Vec<DocumentOmission>,
    /// Combined plain text in strict spine order.
    pub combined_text: String,
    /// Combined Markdown in strict spine order.
    pub combined_markdown: String,
    /// Extracted package metadata (`dc:title`, `dc:creator`, `dc:language`, etc.).
    pub metadata: Metadata,
}

impl ParsedEbook {
    /// Projects ordered chapters into protocol [`DocumentPage`] records so
    /// chapter numbers never shift across omitted sections.
    pub(crate) fn project_pages(&self, include_per_page_markdown: bool) -> Vec<DocumentPage> {
        self.chapters
            .iter()
            .map(|chapter| DocumentPage {
                page: chapter.index,
                status: chapter.status,
                text: chapter.text.clone(),
                markdown: include_per_page_markdown
                    .then(|| chapter.markdown.clone())
                    .flatten(),
                layout: None,
                omission_reason: chapter.omission_reason,
            })
            .collect()
    }
}

/// Returns `true` when `essence` is a supported e-book MIME type.
pub(crate) fn is_supported_ebook_content_type(essence: &str) -> bool {
    SUPPORTED_EBOOK_CONTENT_TYPES
        .iter()
        .any(|supported| supported.eq_ignore_ascii_case(essence))
}

/// Returns `true` when `essence` is a known but unsupported e-book MIME type.
pub(crate) fn is_unsupported_ebook_content_type(essence: &str) -> bool {
    UNSUPPORTED_EBOOK_CONTENT_TYPES
        .iter()
        .any(|unsupported| unsupported.eq_ignore_ascii_case(essence))
}

/// Classifies e-book bytes and optional filename hint within at most the first
/// 1,024 leading bytes (ADR 0119), returning either a supported or explicitly
/// recognized unsupported e-book MIME type.
pub(crate) fn sniff_ebook_content_type(
    bytes: &[u8],
    filename: Option<&str>,
) -> Option<&'static str> {
    let head = &bytes[..bytes.len().min(1024)];

    // Mobipocket / PalmDOC / Kindle magic bytes (`BOOKMOBI` or `TEXtREAd` at offset 60, or `DRMION`).
    if is_mobipocket_magic(head) {
        return Some("application/x-mobipocket-ebook");
    }

    // EPUB ZIP magic: `PK\x03\x04` with `.epub` extension or uncompressed `mimetypeapplication/epub+zip`.
    if head.starts_with(b"PK\x03\x04") {
        let has_epub_mimetype = head
            .windows(EPUB_CONTENT_TYPE.len())
            .any(|w| w == EPUB_CONTENT_TYPE.as_bytes());
        if has_epub_mimetype || filename_has_ext(filename, ".epub") {
            return Some(EPUB_CONTENT_TYPE);
        }
    }

    // FictionBook 2 XML magic.
    if head
        .windows(b"<FictionBook".len())
        .any(|w| w.eq_ignore_ascii_case(b"<FictionBook"))
        || filename_has_ext(filename, ".fb2")
    {
        return Some(FB2_CONTENT_TYPE);
    }

    // Explicitly recognize unsupported e-book filename extensions so callers
    // receive an explicit e-book format refusal instead of generic bytes fallback.
    if let Some(name) = filename {
        for ext in UNSUPPORTED_EBOOK_EXTENSIONS {
            if filename_has_ext(Some(name), ext) {
                return Some(match *ext {
                    ".azw" => "application/vnd.amazon.ebook",
                    ".azw3" | ".kfx" => "application/vnd.amazon.mobi8-ebook",
                    ".lit" => "application/x-ms-reader",
                    ".lrf" => "application/x-sony-bbeb",
                    ".cbz" => "application/vnd.comicbook+zip",
                    ".cbr" => "application/vnd.comicbook-rar",
                    _ => "application/x-mobipocket-ebook",
                });
            }
        }
    }

    None
}

/// Parses an e-book document once, counting one [`Row::PageDocumentParses`] and
/// zero [`Row::PageParses`].
///
/// Explicitly refuses unsupported e-book formats (such as `.mobi`, `.azw3`,
/// Kindle, or unknown MIME types) with [`ConvertError::Unsupported`].
pub(crate) fn parse_ebook_document(
    bytes: &[u8],
    content_type: &str,
    limits: ExpansionLimits,
    work: &CountedWork,
) -> Result<ParsedEbook, ConvertError> {
    let normalized = content_type.trim().to_ascii_lowercase();
    match normalized.as_str() {
        EPUB_CONTENT_TYPE => {
            if is_mobipocket_magic(bytes) {
                return Err(unsupported_ebook_error("application/x-mobipocket-ebook"));
            }
            work.count(Row::PageDocumentParses);
            epub::parse_epub(bytes, limits)
        }
        FB2_CONTENT_TYPE => {
            work.count(Row::PageDocumentParses);
            fb2::parse_fb2(bytes, limits)
        }
        other => Err(unsupported_ebook_error(other)),
    }
}

/// Convenience wrapper for parsing EPUB 2 / EPUB 3 bytes with `limits`.
pub(crate) fn parse_epub_document(
    bytes: &[u8],
    limits: ExpansionLimits,
    work: &CountedWork,
) -> Result<ParsedEbook, ConvertError> {
    parse_ebook_document(bytes, EPUB_CONTENT_TYPE, limits, work)
}

/// Convenience wrapper for parsing `FictionBook` 2 bytes with `limits`.
pub(crate) fn parse_fb2_document(
    bytes: &[u8],
    limits: ExpansionLimits,
    work: &CountedWork,
) -> Result<ParsedEbook, ConvertError> {
    parse_ebook_document(bytes, FB2_CONTENT_TYPE, limits, work)
}

/// Validates requested `document.convert` formats for an e-book BEFORE parsing.
pub(crate) fn validate_ebook_convert_formats(
    content_type: &str,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
) -> Result<(), ConvertError> {
    if formats.ocr == Some(true) {
        return Err(ConvertError::Unsupported {
            content_type: Some(content_type.to_owned()),
            reason: ConvertUnsupportedReason::OcrAssetsUnavailable,
            fix: "Local OCR is not available in this build; omit `ocr` for e-book conversion."
                .to_owned(),
        });
    }
    if formats.html.is_some() {
        return Err(incompatible_ebook_format(
            content_type,
            "E-book conversion does not expose a DOM/HTML slice; request `markdown`, `text`, `per_page_markdown`, or `metadata` without `html`.",
        ));
    }
    if formats.layout == Some(true) {
        return Err(incompatible_ebook_format(
            content_type,
            "`layout` applies only to fixed-coordinate paginated documents (PDF); omit `layout` for reflowable e-books.",
        ));
    }
    if !fields.is_empty() {
        return Err(incompatible_ebook_format(
            content_type,
            "CSS `fields` apply only to HTML documents; omit `fields` for e-book inputs.",
        ));
    }
    if formats.links == Some(true)
        || formats.images == Some(true)
        || formats.tables == Some(true)
        || formats.contacts == Some(true)
    {
        return Err(incompatible_ebook_format(
            content_type,
            "E-book conversion supports `markdown`, `text`, `per_page_markdown`, and `metadata`; omit HTML-only formats (`links`, `images`, `tables`, `contacts`).",
        ));
    }
    Ok(())
}

/// Projects a [`ParsedEbook`] into a protocol [`ConvertResult`].
pub(crate) fn ebook_convert_result(
    parsed: &ParsedEbook,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
    base_url: Option<String>,
    raw_bytes_length: u64,
) -> Result<ConvertResult, ConvertError> {
    validate_ebook_convert_formats(&parsed.content_type, formats, fields)?;
    let markdown = (formats.markdown == Some(true)).then(|| parsed.combined_markdown.clone());
    let text = (formats.text == Some(true)).then(|| parsed.combined_text.clone());
    let metadata = (formats.metadata == Some(true)).then(|| parsed.metadata.clone());
    let pages = Some(parsed.project_pages(formats.per_page_markdown == Some(true)));
    let omissions = parsed.omissions.clone();

    Ok(ConvertResult {
        content_type: parsed.content_type.clone(),
        base_url,
        markdown,
        text,
        metadata,
        text_status: Some(parsed.text_status),
        pages,
        omissions,
        raw_bytes_length,
        encoding: None,
        encoding_source: None,
        main_content: None,
        html: None,
        links: None,
        images: None,
        tables: None,
        contacts: None,
        fields: Map::new(),
    })
}

/// Validates `page.formats` compatibility for an e-book BEFORE parsing.
pub(crate) fn validate_ebook_page_formats(
    content_type: &str,
    request: &FormatsRequest,
) -> Result<(), ConvertError> {
    if request.ocr.is_some() {
        return Err(ConvertError::Unsupported {
            content_type: Some(content_type.to_owned()),
            reason: ConvertUnsupportedReason::OcrAssetsUnavailable,
            fix: "Local OCR is not available in this build; omit `ocr` for e-book conversion."
                .to_owned(),
        });
    }
    if request.html.is_some() || request.layout.is_some() {
        return Err(incompatible_ebook_format(
            content_type,
            "E-book `page.formats` supports `markdown`, `text`, `per_page_markdown`, and `metadata`; omit `html` and `layout`.",
        ));
    }
    if request.links.is_some()
        || request.images.is_some()
        || request.media.is_some()
        || request.tables.is_some()
        || request.contacts.is_some()
        || request.passages.is_some()
    {
        return Err(incompatible_ebook_format(
            content_type,
            "E-book `page.formats` supports `markdown`, `text`, `per_page_markdown`, and `metadata`; omit HTML-only formats (`links`, `images`, `media`, `tables`, `contacts`, `passages`).",
        ));
    }
    Ok(())
}

/// Projects a [`ParsedEbook`] into a [`PageFormats`] answer.
pub(crate) fn ebook_page_formats(
    parsed: &ParsedEbook,
    request: &FormatsRequest,
    url: &str,
) -> Result<PageFormats, ConvertError> {
    validate_ebook_page_formats(&parsed.content_type, request)?;
    let markdown = request.markdown.map(|_| parsed.combined_markdown.clone());
    let text = request.text.map(|_| parsed.combined_text.clone());
    let metadata = request.metadata.map(|_| parsed.metadata.clone());
    let pages = Some(parsed.project_pages(request.per_page_markdown.is_some()));
    let omissions = (!parsed.omissions.is_empty()).then(|| parsed.omissions.clone());

    Ok(PageFormats {
        url: url.to_owned(),
        base_url: url.to_owned(),
        markdown,
        text,
        metadata,
        text_status: Some(parsed.text_status),
        pages,
        omissions,
        main_content: None,
        html: None,
        links: None,
        images: None,
        media: None,
        tables: None,
        contacts: None,
        passages: None,
        resolved: None,
    })
}

fn unsupported_ebook_error(content_type: &str) -> ConvertError {
    ConvertError::Unsupported {
        content_type: Some(content_type.to_owned()),
        reason: ConvertUnsupportedReason::UnsupportedContentType,
        fix: format!(
            "`{content_type}` is not a supported e-book format; supply an unencrypted EPUB (`application/epub+zip`) or FictionBook 2 (`application/x-fictionbook+xml`)."
        ),
    }
}

fn incompatible_ebook_format(content_type: &str, fix: &str) -> ConvertError {
    ConvertError::Unsupported {
        content_type: Some(content_type.to_owned()),
        reason: ConvertUnsupportedReason::IncompatibleFormats,
        fix: fix.to_owned(),
    }
}

fn is_mobipocket_magic(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"\xEA\x44\x52\x4D\x49\x4F\x4E\xEE") || bytes.starts_with(b"DRMION") {
        return true;
    }
    bytes
        .get(60..68)
        .is_some_and(|sig| sig == b"BOOKMOBI" || sig == b"TEXtREAd")
}

fn filename_has_ext(filename: Option<&str>, ext: &str) -> bool {
    let Some(name) = filename else {
        return false;
    };
    let name_bytes = name.as_bytes();
    let ext_bytes = ext.as_bytes();
    name_bytes.len() >= ext_bytes.len()
        && name_bytes[name_bytes.len() - ext_bytes.len()..].eq_ignore_ascii_case(ext_bytes)
}
