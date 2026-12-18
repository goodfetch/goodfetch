//! Offline character-encoding resolution in ADR 0119's exact order:
//! 1. BOM;
//! 2. caller-forced WHATWG encoding label;
//! 3. recognized `Content-Type` charset parameter;
//! 4. HTML `<meta>` prescan (extending past the 1,024-byte type sample while
//!    head-allowed tags continue) or XML declaration;
//! 5. valid UTF-8 (ASCII included);
//! 6. `None` (unresolved — offline conversion never guesses or launches a
//!    browser).

use encoding_rs::{Encoding, UTF_8};

use crate::declaration::declared;
use crate::media_type::Kind;

/// Where a decoded text/HTML document's encoding came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EncodingOrigin {
    /// Byte order mark at the beginning of the input.
    Bom,
    /// Caller-forced encoding label.
    Forced,
    /// Recognized `Content-Type` charset parameter.
    Header,
    /// HTML `<meta>` prescan or leading XML declaration in the bytes.
    Meta,
    /// Undeclared bytes that are valid UTF-8.
    Utf8,
}

/// Resolved encoding and its origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedEncoding {
    /// Canonical WHATWG encoding.
    pub encoding: &'static Encoding,
    /// Step in ADR 0119's order that selected `encoding`.
    pub origin: EncodingOrigin,
}

/// Resolves the character encoding of `body` of `kind` in ADR 0119's order.
/// Returns `None` when no rule matches and `body` is not valid UTF-8.
#[must_use]
pub fn resolve_encoding(
    body: &[u8],
    kind: Kind,
    header_charset: Option<&str>,
    forced: Option<&'static Encoding>,
) -> Option<ResolvedEncoding> {
    if let Some((encoding, _)) = Encoding::for_bom(body) {
        return Some(ResolvedEncoding {
            encoding,
            origin: EncodingOrigin::Bom,
        });
    }
    if let Some(encoding) = forced {
        return Some(ResolvedEncoding {
            encoding,
            origin: EncodingOrigin::Forced,
        });
    }
    if let Some(encoding) = header_charset.and_then(|label| Encoding::for_label(label.as_bytes())) {
        return Some(ResolvedEncoding {
            encoding,
            origin: EncodingOrigin::Header,
        });
    }
    if let Some(encoding) = declared(body, kind) {
        return Some(ResolvedEncoding {
            encoding,
            origin: EncodingOrigin::Meta,
        });
    }
    std::str::from_utf8(body)
        .is_ok()
        .then_some(ResolvedEncoding {
            encoding: UTF_8,
            origin: EncodingOrigin::Utf8,
        })
}

/// Decodes `body` using `resolved`, stripping a BOM only when selected by BOM
/// and replacing invalid byte sequences with U+FFFD.
#[must_use]
pub fn decode_with(body: &[u8], resolved: ResolvedEncoding) -> String {
    let (text, _) = if resolved.origin == EncodingOrigin::Bom {
        resolved.encoding.decode_with_bom_removal(body)
    } else {
        resolved.encoding.decode_without_bom_handling(body)
    };
    text.into_owned()
}
