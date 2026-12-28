//! Canonical WHATWG Encoding resolution for `Response.text()` and
//! `BodyHandle.encoding` (ADR 0119):
//! 1. recognized navigation document encoding (`document.characterSet` or
//!    Fetch-tier encoding);
//! 2. BOM;
//! 3. recognized `Content-Type` charset parameter;
//! 4. HTML `<meta>` prescan then leading XML declaration for `text/html`, or
//!    leading XML declaration for XML media types;
//! 5. `"UTF-8"`.

use encoding_rs::{Encoding, UTF_8};

use crate::declaration::declared;
use crate::media_type::{Kind, content_type};

/// Resolves `label` to its canonical WHATWG Encoding name (one of
/// `encoding_rs`'s 39 canonical names), if recognized (ADR 0119).
#[must_use]
pub fn canonical_label(label: &str) -> Option<&'static str> {
    Encoding::for_label(label.as_bytes()).map(Encoding::name)
}

/// Resolves the canonical WHATWG [`Encoding`] of a response `body` in ADR
/// 0119's `Response.text()` precedence order, falling back to [`UTF_8`].
#[must_use]
pub fn response_encoding(
    body: &[u8],
    document_encoding: Option<&str>,
    header_content_type: Option<&str>,
) -> &'static Encoding {
    if let Some(encoding) =
        document_encoding.and_then(|label| Encoding::for_label(label.as_bytes()))
    {
        return encoding;
    }
    if let Some((encoding, _)) = Encoding::for_bom(body) {
        return encoding;
    }
    let (essence, charset) = header_content_type.map(content_type).unwrap_or_default();
    if let Some(encoding) = charset.and_then(|label| Encoding::for_label(label.as_bytes())) {
        return encoding;
    }
    declared(body, Kind::of(&essence)).unwrap_or(UTF_8)
}

#[cfg(test)]
mod tests;
