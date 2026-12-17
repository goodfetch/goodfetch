//! Bounded incremental PDF glyph and metadata string decoding (spec #4755 / #4853).

use std::rc::Rc;

use goodfetch_protocol::convert::ConvertInvalidReason;
use lopdf::Encoding;

use super::MAX_PDF_OUTPUT_BYTES;
use super::cmap::PdfToUnicodeCMap;
use super::tokens::ContentOperand;
use crate::convert_error::ConvertError;

/// Chunk size for incremental single-byte text decoding so oversized strings
/// abort promptly against `ParseBudget`.
const DECODE_CHUNK_BYTES: usize = 4_096;

/// Resolved font decoder: either our bounded forward-only `/ToUnicode` `CMap` or
/// a `lopdf` built-in/Differences encoding (used only when `/ToUnicode` is absent).
pub(super) enum PdfFontEncoding<'a> {
    ToUnicode(Rc<PdfToUnicodeCMap>),
    Builtin(Rc<Encoding<'a>>),
}

pub(super) fn decode_tj_array_bounded(
    items: &[ContentOperand],
    font_enc: Option<&PdfFontEncoding<'_>>,
    limit: usize,
) -> Result<String, ConvertError> {
    let mut text = String::new();
    for item in items {
        match item {
            ContentOperand::String(bytes) => {
                decode_pdf_text_bounded(bytes, font_enc, &mut text, limit)?;
            }
            ContentOperand::Number(adj)
                if *adj <= -120.0 && !text.ends_with(' ') && !text.is_empty() =>
            {
                if text.len().saturating_add(1) > limit {
                    return Err(text_limit_error());
                }
                text.push(' ');
            }
            _ => {}
        }
    }
    Ok(text)
}

pub(super) fn decode_pdf_text_bounded(
    bytes: &[u8],
    font_enc: Option<&PdfFontEncoding<'_>>,
    out: &mut String,
    max_bytes: usize,
) -> Result<(), ConvertError> {
    if let Some(enc) = font_enc {
        match enc {
            PdfFontEncoding::ToUnicode(cmap) => {
                return cmap.decode_bounded(bytes, out, max_bytes);
            }
            PdfFontEncoding::Builtin(encoding) => {
                if decode_lopdf_builtin_bounded(encoding, bytes, out, max_bytes)? {
                    return Ok(());
                }
            }
        }
    }
    decode_pdf_string_fallback_bounded(bytes, out, max_bytes)
}

/// Decodes a `lopdf` built-in/Differences encoding incrementally into `out`
/// without exceeding `max_bytes`. Returns `Ok(true)` if handled or `Ok(false)`
/// to fall back to [`decode_pdf_string_fallback_bounded`].
fn decode_lopdf_builtin_bounded(
    encoding: &Encoding<'_>,
    bytes: &[u8],
    out: &mut String,
    max_bytes: usize,
) -> Result<bool, ConvertError> {
    match encoding {
        Encoding::OneByteEncoding(_)
        | Encoding::Differences(_)
        | Encoding::SimpleEncoding(b"WinAnsiEncoding") => {
            let start_len = out.len();
            for chunk in bytes.chunks(DECODE_CHUNK_BYTES) {
                if encoding.write_to_string(chunk, out).is_err() {
                    out.truncate(start_len);
                    return Ok(false);
                }
                if out.len() > max_bytes {
                    return Err(text_limit_error());
                }
            }
            Ok(true)
        }
        Encoding::SimpleEncoding(name) if is_unicode_predefined_cmap(name) => {
            decode_utf16be_bounded(bytes, out, max_bytes)?;
            Ok(true)
        }
        Encoding::SimpleEncoding(_) | Encoding::UnicodeMapEncoding(_) => Ok(false),
    }
}

fn is_unicode_predefined_cmap(name: &[u8]) -> bool {
    matches!(
        name,
        b"Identity-H"
            | b"Identity-V"
            | b"UniGB-UCS2-H"
            | b"UniGB-UCS2-V"
            | b"UniGB-UTF16-H"
            | b"UniGB-UTF16-V"
            | b"UniCNS-UCS2-H"
            | b"UniCNS-UCS2-V"
            | b"UniCNS-UTF16-H"
            | b"UniCNS-UTF16-V"
            | b"UniJIS-UCS2-H"
            | b"UniJIS-UCS2-V"
            | b"UniJIS-UCS2-HW-H"
            | b"UniJIS-UCS2-HW-V"
            | b"UniJIS-UTF16-H"
            | b"UniJIS-UTF16-V"
            | b"UniKS-UCS2-H"
            | b"UniKS-UCS2-V"
            | b"UniKS-UTF16-H"
            | b"UniKS-UTF16-V"
    )
}

fn decode_utf16be_bounded(
    bytes: &[u8],
    out: &mut String,
    max_bytes: usize,
) -> Result<(), ConvertError> {
    let units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_be_bytes(pair));
    for decoded in char::decode_utf16(units) {
        let ch = decoded.unwrap_or('\u{FFFD}');
        if out.len().saturating_add(ch.len_utf8()) > max_bytes {
            return Err(text_limit_error());
        }
        out.push(ch);
    }
    Ok(())
}

fn decode_pdf_string_fallback_bounded(
    bytes: &[u8],
    out: &mut String,
    max_bytes: usize,
) -> Result<(), ConvertError> {
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return decode_utf16be_bounded(&bytes[2..], out, max_bytes);
    }
    if let Ok(utf8) = std::str::from_utf8(bytes) {
        if out.len().saturating_add(utf8.len()) > max_bytes {
            return Err(text_limit_error());
        }
        out.push_str(utf8);
        return Ok(());
    }
    for chunk in bytes.chunks(DECODE_CHUNK_BYTES) {
        let (decoded, _) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(chunk);
        if out.len().saturating_add(decoded.len()) > max_bytes {
            return Err(text_limit_error());
        }
        out.push_str(&decoded);
    }
    Ok(())
}

/// Decodes a PDF metadata string up to `max_bytes` UTF-8 bytes, truncating
/// cleanly at a UTF-8 character boundary without allocating past `max_bytes`.
pub(super) fn decode_pdf_string_fallback_truncated(bytes: &[u8], max_bytes: usize) -> String {
    let mut out = String::new();
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let units = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_be_bytes(pair));
        for decoded in char::decode_utf16(units) {
            let ch = decoded.unwrap_or('\u{FFFD}');
            if out.len().saturating_add(ch.len_utf8()) > max_bytes {
                break;
            }
            out.push(ch);
        }
        return out;
    }
    if let Ok(utf8) = std::str::from_utf8(bytes) {
        if utf8.len() <= max_bytes {
            return utf8.to_owned();
        }
        let mut end = max_bytes;
        while end > 0 && !utf8.is_char_boundary(end) {
            end -= 1;
        }
        return utf8[..end].to_owned();
    }
    for chunk in bytes.chunks(DECODE_CHUNK_BYTES) {
        let (decoded, _) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(chunk);
        if out.len().saturating_add(decoded.len()) <= max_bytes {
            out.push_str(&decoded);
        } else {
            let remaining = max_bytes.saturating_sub(out.len());
            let mut end = remaining.min(decoded.len());
            while end > 0 && !decoded.is_char_boundary(end) {
                end -= 1;
            }
            out.push_str(&decoded[..end]);
            break;
        }
    }
    out
}

fn text_limit_error() -> ConvertError {
    ConvertError::Invalid {
        reason: ConvertInvalidReason::LimitExceeded,
        detail: format!("PDF extracted text exceeded {MAX_PDF_OUTPUT_BYTES} bytes"),
        fix: "Supply a smaller PDF within the extracted text budget.".to_owned(),
    }
}
