//! Safe archive path, OPF `href`, URI scheme, and XML DTD preflight helpers
//! for bounded offline e-book parsing (spec #4755, #4859).

use crate::bounded_io::{
    reject_xml_dtd_or_entity, sanitize_archive_path, unreadable_document_error,
};
use crate::convert_error::ConvertError;

/// Resolves and validates an untrusted `META-INF/container.xml` `full-path`
/// attribute into a clean relative POSIX archive member path.
pub(super) fn resolve_container_rootfile_path(raw: &str) -> Result<String, ConvertError> {
    let trimmed = raw.trim();
    reject_unsafe_href_syntax(trimmed, "EPUB container rootfile path")?;
    let decoded = percent_decode_strict(trimmed, "EPUB container rootfile path")?;
    reject_unsafe_href_syntax(&decoded, "EPUB container rootfile path")?;
    sanitize_archive_path(&decoded)
}

/// Resolves and validates an untrusted OPF manifest `href` relative to
/// `opf_dir` (the normalized directory of the `.opf` package document).
///
/// Rejects external URLs (`http:`, `https:`, `file:`, `data:`, `javascript:`,
/// `//host/...`), absolute paths, Windows drive prefixes, NUL bytes, and any
/// raw or percent-encoded parent-directory traversal (`..`).
pub(super) fn resolve_opf_href(opf_dir: &str, raw_href: &str) -> Result<String, ConvertError> {
    let trimmed = raw_href.trim();
    if trimmed.is_empty() {
        return Err(unreadable_document_error(
            "EPUB manifest href is empty".to_owned(),
        ));
    }
    reject_unsafe_href_syntax(trimmed, "EPUB manifest href")?;

    // Strip fragment (`#...`) and query (`?...`) components before archive lookup.
    let without_fragment = trimmed.split('#').next().unwrap_or(trimmed);
    let path_part = without_fragment
        .split('?')
        .next()
        .unwrap_or(without_fragment);
    if path_part.is_empty() {
        return Err(unreadable_document_error(format!(
            "EPUB manifest href `{raw_href}` has no archive path"
        )));
    }

    let decoded = percent_decode_strict(path_part, "EPUB manifest href")?;
    reject_unsafe_href_syntax(&decoded, "EPUB manifest href")?;

    let clean_rel = sanitize_archive_path(&decoded)?;
    if opf_dir.is_empty() {
        Ok(clean_rel)
    } else {
        sanitize_archive_path(&format!("{opf_dir}/{clean_rel}"))
    }
}

/// Returns the parent directory of a normalized POSIX archive path, or `""`
/// when the path sits at the archive root.
pub(super) fn archive_parent_dir(normalized_path: &str) -> &str {
    normalized_path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// Rejects external URL schemes, protocol-relative URLs, NUL bytes, leading
/// slashes/backslashes, Windows drive prefixes, and `..` segments.
fn reject_unsafe_href_syntax(value: &str, label: &str) -> Result<(), ConvertError> {
    if value.is_empty() || value.contains('\0') {
        return Err(unreadable_document_error(format!(
            "{label} is empty or contains a NUL byte"
        )));
    }
    if value.starts_with("//") || value.starts_with("\\\\") {
        return Err(unreadable_document_error(format!(
            "{label} `{value}` contains a disallowed external reference"
        )));
    }
    if has_uri_scheme(value) {
        return Err(unreadable_document_error(format!(
            "{label} `{value}` contains a disallowed external URI scheme"
        )));
    }
    if value.starts_with(['/', '\\']) {
        return Err(unreadable_document_error(format!(
            "{label} `{value}` must be a relative in-package path"
        )));
    }
    if value.split(['/', '\\']).any(|segment| segment == "..") {
        return Err(unreadable_document_error(format!(
            "{label} `{value}` contains parent-directory traversal (`..`)"
        )));
    }
    Ok(())
}

/// Returns `true` when `value` starts with an RFC 3986 URI scheme (`scheme:`)
/// or a whitespace/control-obfuscated dangerous scheme.
fn has_uri_scheme(value: &str) -> bool {
    let bytes = value.as_bytes();
    let Some(colon) = bytes.iter().position(|&b| b == b':') else {
        return false;
    };
    let before_colon = &bytes[..colon];
    if before_colon.is_empty() {
        return false;
    }
    // Any slash or backslash before the colon means the colon is inside a path segment.
    if before_colon.iter().any(|&b| b == b'/' || b == b'\\') {
        return false;
    }
    // Single ASCII drive letter (`C:`) is caught here too and rejected as non-relative.
    before_colon[0].is_ascii_alphabetic()
        && before_colon
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// Decodes `%XX` sequences into UTF-8 bytes in strict `O(N)` time, rejecting
/// invalid UTF-8 or NUL bytes.
fn percent_decode_strict(input: &str, label: &str) -> Result<String, ConvertError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%'
            && idx + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_value(bytes[idx + 1]), hex_value(bytes[idx + 2]))
        {
            let decoded = (hi << 4) | lo;
            if decoded == 0 {
                return Err(unreadable_document_error(format!(
                    "{label} `{input}` contains a percent-encoded NUL byte"
                )));
            }
            out.push(decoded);
            idx += 3;
            continue;
        }
        out.push(bytes[idx]);
        idx += 1;
    }
    String::from_utf8(out).map_err(|_| {
        unreadable_document_error(format!(
            "{label} `{input}` is not valid UTF-8 after decoding"
        ))
    })
}

const fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Checks whether a link or image URI destination inside chapter XHTML uses a
/// dangerous scheme (`javascript:`, `vbscript:`, `data:`, `file:`, `blob:`),
/// accounting for ASCII whitespace and control-character obfuscation.
pub(super) fn is_dangerous_uri_scheme(raw: &str) -> bool {
    let mut prefix = Vec::with_capacity(16);
    for &b in raw.as_bytes() {
        if b <= 0x20 {
            continue;
        }
        if b == b':' {
            return matches!(
                prefix.as_slice(),
                b"javascript" | b"vbscript" | b"data" | b"file" | b"blob"
            );
        }
        if matches!(b, b'/' | b'\\' | b'?' | b'#') {
            return false;
        }
        if prefix.len() >= 16 {
            return false;
        }
        prefix.push(b.to_ascii_lowercase());
    }
    false
}

/// Strict XML DTD/entity preflight for EPUB metadata/container/OPF/FB2 files.
pub(super) fn preflight_xml_strict(bytes: &[u8]) -> Result<(), ConvertError> {
    reject_xml_dtd_or_entity(bytes)
}

/// XML DTD/entity preflight for EPUB XHTML spine chapters.
///
/// Permits ONLY the bare HTML5/EPUB 3 `<!DOCTYPE html>` declaration (no
/// `SYSTEM`, no `PUBLIC`, no internal subset `[...]`, no `<!ENTITY`) while
/// rejecting every other `<!DOCTYPE` or `<!ENTITY` via
/// [`reject_xml_dtd_or_entity`].
pub(super) fn preflight_xhtml_chapter(bytes: &[u8]) -> Result<(), ConvertError> {
    if let Some(stripped) = strip_bare_html5_doctype(bytes) {
        reject_xml_dtd_or_entity(stripped)
    } else {
        reject_xml_dtd_or_entity(bytes)
    }
}

/// If `bytes` starts (after optional UTF-8 BOM, whitespace, and `<?xml ...?>`)
/// with a bare `<!DOCTYPE html>` (no `PUBLIC`, `SYSTEM`, or `[` subset),
/// returns the slice immediately after that closing `>`.
fn strip_bare_html5_doctype(bytes: &[u8]) -> Option<&[u8]> {
    let mut rest = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    rest = trim_ascii_ws(rest);
    if rest.starts_with(b"<?xml") {
        let end = rest.windows(2).position(|w| w == b"?>")?;
        rest = trim_ascii_ws(&rest[end + 2..]);
    }
    if rest.len() < 15 || !rest[..9].eq_ignore_ascii_case(b"<!DOCTYPE") {
        return None;
    }
    let after_kw = &rest[9..];
    if !after_kw.first().is_some_and(u8::is_ascii_whitespace) {
        return None;
    }
    let after_ws = trim_ascii_ws(after_kw);
    if after_ws.len() < 5 || !after_ws[..4].eq_ignore_ascii_case(b"html") {
        return None;
    }
    let after_html = trim_ascii_ws(&after_ws[4..]);
    after_html.strip_prefix(b">")
}

fn trim_ascii_ws(bytes: &[u8]) -> &[u8] {
    let offset = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    &bytes[offset..]
}
