//! Unified bounded MIME classification (`<= 1,024` leading bytes) and
//! built-in document type registry shared by offline conversion, archive/mail
//! nested dispatch, `goodfetch-page`, and `goodfetch-fetch-tier` (ADR 0119).

use goodfetch_encoding::{MAX_BYTES_TO_SNIFF, content_type, declared_content_type, sniff};

use crate::archive::{
    ArchiveFormat, TAR_CONTENT_TYPE, TAR_GZ_CONTENT_TYPE, TAR_ZST_CONTENT_TYPE, ZIP_CONTENT_TYPE,
};
use crate::ebook::{
    is_supported_ebook_content_type, is_unsupported_ebook_content_type, sniff_ebook_content_type,
};
use crate::feeds::{
    ATOM_CONTENT_TYPE, CSV_CONTENT_TYPE, FeedKind, RSS_CONTENT_TYPE, TSV_CONTENT_TYPE,
    XML_CONTENT_TYPE,
};
use crate::mail::{EML_CONTENT_TYPE, MBOX_CONTENT_TYPE, MSG_CONTENT_TYPE, MailFormat};
use crate::pdf::PDF_CONTENT_TYPE;
use crate::source::{is_supported_source_content_type, sniff_source_content_type};
use crate::spreadsheet::{ODP_CONTENT_TYPE, ODS_CONTENT_TYPE, SpreadsheetFormat};
use crate::word::{ODT_CONTENT_TYPE, RTF_CONTENT_TYPE, WordFormat};

const CFB_MAGIC: &[u8; 8] = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1";

/// Returns `true` when `essence` (ASCII case-insensitive MIME type without
/// parameters) is handled by one of Goodfetch's built-in non-HTML offline
/// document parsers (`application/pdf`, Word, workbooks/presentations,
/// CSV/TSV/XML feeds, archives, emails, e-books, and source/Markdown/plain
/// text).
///
/// Returns `false` for HTML/XHTML (`text/html`, `application/xhtml+xml`),
/// images, generic binary (`application/octet-stream`), and explicitly
/// unsupported formats (such as `.mobi` e-books).
#[must_use]
pub fn is_builtin_document_content_type(essence: &str) -> bool {
    let normalized = essence.trim().to_ascii_lowercase();
    let s = normalized.as_str();
    if matches!(s, "text/html" | "application/xhtml+xml") {
        return false;
    }
    if s == PDF_CONTENT_TYPE {
        return true;
    }
    if is_unsupported_ebook_content_type(s) {
        return false;
    }
    WordFormat::from_content_type(s).is_some()
        || SpreadsheetFormat::from_content_type(s).is_some()
        || is_supported_ebook_content_type(s)
        || FeedKind::from_content_type(s).is_some()
        || ArchiveFormat::from_content_type(s).is_some()
        || MailFormat::from_content_type(s).is_some()
        || is_supported_source_content_type(s)
}

/// Classifies caller-supplied bytes using an optional declared `Content-Type`
/// header, bounded magic sniffing (`<= 1,024` leading bytes; ADR 0119), and
/// optional filename extension disambiguation.
///
/// Returns `(essence, header_charset)` where `essence` is a normalized
/// lowercase MIME essence and `header_charset` is the `charset` parameter from
/// `declared_header` when present.
#[must_use]
pub fn classify_convert_content_type(
    declared_header: Option<&str>,
    bytes: &[u8],
    filename: Option<&str>,
) -> (String, Option<String>) {
    if let Some(header) = declared_content_type(declared_header) {
        let (essence, charset) = content_type(header);
        return (essence, charset.map(str::to_owned));
    }

    // Empty untyped input (such as empty stdin) has no bytes to sniff; default
    // to HTML when no filename hint disambiguates another format.
    if bytes.is_empty() {
        let essence = filename
            .and_then(extension_only_content_type)
            .unwrap_or("text/html");
        return (essence.to_owned(), None);
    }

    let head = &bytes[..bytes.len().min(MAX_BYTES_TO_SNIFF)];

    if let Some(ebook_ct) = sniff_ebook_content_type(head, filename) {
        return (ebook_ct.to_owned(), None);
    }

    if let Some(opendocument_ct) = sniff_opendocument_zip(head, filename) {
        return (opendocument_ct.to_owned(), None);
    }

    if is_rtf_head(head) {
        return (RTF_CONTENT_TYPE.to_owned(), None);
    }

    if head.starts_with(CFB_MAGIC) && has_ext(filename, ".msg") {
        return (MSG_CONTENT_TYPE.to_owned(), None);
    }

    let sniffed = sniff(head, filename.unwrap_or(""));
    let refined = refine_sniffed(sniffed, head, filename);
    (refined.to_owned(), None)
}

fn refine_sniffed(sniffed: &'static str, head: &[u8], filename: Option<&str>) -> &'static str {
    match sniffed {
        "text/xml" => refine_xml(head, filename),
        "application/octet-stream" => refine_binary_archive(head).unwrap_or(sniffed),
        "text/plain" => refine_plain_text(head, filename),
        other => other,
    }
}

fn refine_xml(head: &[u8], filename: Option<&str>) -> &'static str {
    if has_ext(filename, ".xhtml") {
        return "application/xhtml+xml";
    }
    if has_ext(filename, ".rss") || contains_ascii_ci(head, b"<rss") {
        return RSS_CONTENT_TYPE;
    }
    if has_ext(filename, ".atom") || contains_ascii_ci(head, b"<feed") {
        return ATOM_CONTENT_TYPE;
    }
    "text/xml"
}

fn refine_binary_archive(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        return Some(TAR_ZST_CONTENT_TYPE);
    }
    if head.starts_with(&[0x1F, 0x8B]) {
        return Some(TAR_GZ_CONTENT_TYPE);
    }
    if head.starts_with(b"PK\x05\x06") || head.starts_with(b"PK\x07\x08") {
        return Some(ZIP_CONTENT_TYPE);
    }
    if head.len() >= 263 && &head[257..262] == b"ustar" {
        return Some(TAR_CONTENT_TYPE);
    }
    None
}

fn refine_plain_text(head: &[u8], filename: Option<&str>) -> &'static str {
    if let Some(ext_ct) = filename.and_then(text_extension_content_type) {
        return ext_ct;
    }
    if let Some(src_ct) = sniff_source_content_type(head, filename) {
        return src_ct;
    }
    if head.starts_with(b"From ") {
        return MBOX_CONTENT_TYPE;
    }
    let trimmed = trim_leading_ws(head);
    if starts_with_ascii_ci(trimmed, b"<rss") {
        return RSS_CONTENT_TYPE;
    }
    if starts_with_ascii_ci(trimmed, b"<feed") {
        return ATOM_CONTENT_TYPE;
    }
    if starts_with_ascii_ci(trimmed, b"<urlset") || starts_with_ascii_ci(trimmed, b"<sitemapindex")
    {
        return XML_CONTENT_TYPE;
    }
    "text/plain"
}

fn text_extension_content_type(filename: &str) -> Option<&'static str> {
    let f = Some(filename);
    if has_ext(f, ".csv") {
        return Some(CSV_CONTENT_TYPE);
    }
    if has_ext(f, ".tsv") {
        return Some(TSV_CONTENT_TYPE);
    }
    if has_ext(f, ".rss") {
        return Some(RSS_CONTENT_TYPE);
    }
    if has_ext(f, ".atom") {
        return Some(ATOM_CONTENT_TYPE);
    }
    if has_ext(f, ".xml") {
        return Some(XML_CONTENT_TYPE);
    }
    if has_ext(f, ".eml") {
        return Some(EML_CONTENT_TYPE);
    }
    if has_ext(f, ".mbox") {
        return Some(MBOX_CONTENT_TYPE);
    }
    if has_ext(f, ".rtf") {
        return Some(RTF_CONTENT_TYPE);
    }
    if has_ext(f, ".html") || has_ext(f, ".htm") {
        return Some("text/html");
    }
    if has_ext(f, ".xhtml") {
        return Some("application/xhtml+xml");
    }
    None
}

fn extension_only_content_type(filename: &str) -> Option<&'static str> {
    if let Some(ct) = text_extension_content_type(filename) {
        return Some(ct);
    }
    if let Some(src) = crate::source::source_type_for_extension(filename) {
        return Some(src.content_type);
    }
    let f = Some(filename);
    if has_ext(f, ".pdf") {
        return Some(PDF_CONTENT_TYPE);
    }
    if has_ext(f, ".tar.gz") || has_ext(f, ".tgz") {
        return Some(TAR_GZ_CONTENT_TYPE);
    }
    if has_ext(f, ".tar.zst") || has_ext(f, ".tzst") {
        return Some(TAR_ZST_CONTENT_TYPE);
    }
    if has_ext(f, ".tar") {
        return Some(TAR_CONTENT_TYPE);
    }
    if has_ext(f, ".zip") {
        return Some(ZIP_CONTENT_TYPE);
    }
    None
}

fn sniff_opendocument_zip(head: &[u8], filename: Option<&str>) -> Option<&'static str> {
    if !head.starts_with(b"PK\x03\x04") {
        return None;
    }
    for (ct, ext) in [
        (ODT_CONTENT_TYPE, ".odt"),
        (ODS_CONTENT_TYPE, ".ods"),
        (ODP_CONTENT_TYPE, ".odp"),
    ] {
        if contains_bytes(head, ct.as_bytes()) || has_ext(filename, ext) {
            return Some(ct);
        }
    }
    None
}

fn is_rtf_head(head: &[u8]) -> bool {
    let trimmed = trim_leading_ws(head);
    trimmed.starts_with(b"{\\rtf")
}

fn trim_leading_ws(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    &bytes[start..]
}

fn has_ext(filename: Option<&str>, ext: &str) -> bool {
    let Some(name) = filename else {
        return false;
    };
    let nb = name.as_bytes();
    let eb = ext.as_bytes();
    nb.len() >= eb.len() && nb[nb.len() - eb.len()..].eq_ignore_ascii_case(eb)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

fn starts_with_ascii_ci(bytes: &[u8], prefix: &[u8]) -> bool {
    bytes.len() >= prefix.len() && bytes[..prefix.len()].eq_ignore_ascii_case(prefix)
}
