//! Low-level raw PDF byte-stream lexer and tail-marker helpers (spec #4755 / #4853).
//!
//! Shared byte classifiers, comment/whitespace skipping, `#XX` name decoding,
//! string scanning, and tail `startxref` / `%%EOF` location used by preflight,
//! `ObjStm` validation, `XRef` decoding, and content-stream tokenization.

use std::borrow::Cow;

use super::tokens::hex_nibble;

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct TailXrefMarkers {
    pub(super) eof_pos: Option<usize>,
    pub(super) startxref_pos: Option<usize>,
    pub(super) startxref_target: Option<usize>,
}

pub(super) fn is_pdf_ws(b: u8) -> bool {
    matches!(b, 0x00 | b'\t' | b'\n' | 0x0C | b'\r' | b' ')
}

pub(super) fn is_pdf_delim(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

pub(super) fn skip_ws_and_comments(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
    while pos < len {
        let b = bytes[pos];
        if is_pdf_ws(b) {
            pos += 1;
        } else if b == b'%' {
            pos += 1;
            while pos < len && bytes[pos] != b'\n' && bytes[pos] != b'\r' {
                pos += 1;
            }
        } else {
            break;
        }
    }
    pos
}

pub(super) fn scan_regular_token_end(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
    while pos < len && !is_pdf_ws(bytes[pos]) && !is_pdf_delim(bytes[pos]) {
        pos += 1;
    }
    pos
}

pub(super) fn skip_literal_string(bytes: &[u8], mut pos: usize) -> Option<usize> {
    let len = bytes.len();
    pos += 1;
    let mut depth = 1usize;
    while pos < len && depth > 0 {
        match bytes[pos] {
            b'\\' => {
                if pos + 1 >= len {
                    return None;
                }
                pos += 2;
            }
            b'(' => {
                depth += 1;
                pos += 1;
            }
            b')' => {
                depth -= 1;
                pos += 1;
            }
            _ => pos += 1,
        }
    }
    (depth == 0).then_some(pos)
}

pub(super) fn skip_hex_string(bytes: &[u8], mut pos: usize) -> Option<usize> {
    let len = bytes.len();
    pos += 1;
    while pos < len {
        if bytes[pos] == b'>' {
            return Some(pos + 1);
        }
        pos += 1;
    }
    None
}

pub(super) fn decode_pdf_name(raw: &[u8]) -> Cow<'_, [u8]> {
    if !raw.contains(&b'#') {
        return Cow::Borrowed(raw);
    }
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] == b'#'
            && i + 2 < raw.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(raw[i + 1]), hex_nibble(raw[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(raw[i]);
        i += 1;
    }
    Cow::Owned(out)
}

pub(super) fn parse_nonneg_u64(token: &[u8]) -> Option<u64> {
    if token.is_empty() || token.len() > 20 {
        return None;
    }
    let mut acc = 0u64;
    for &b in token {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
    }
    Some(acc)
}

pub(super) fn find_tail_xref_markers(slice: &[u8]) -> TailXrefMarkers {
    let end = slice
        .iter()
        .rposition(|c| !is_pdf_ws(*c))
        .map_or(0, |pos| pos + 1);
    let seek_pos = end.saturating_sub(1024);
    let eof_pos = rfind_subslice(&slice[..end], b"%%EOF", seek_pos);
    let startxref_pos = match eof_pos {
        Some(eof) => rfind_subslice(&slice[..eof], b"startxref", eof.saturating_sub(25))
            .or_else(|| rfind_subslice(&slice[..eof], b"startxref", seek_pos)),
        None => rfind_subslice(&slice[..end], b"startxref", seek_pos),
    };
    let startxref_target = startxref_pos.and_then(|sx| {
        let pos = skip_ws_and_comments(slice, sx + b"startxref".len());
        let tok_end = scan_regular_token_end(slice, pos);
        parse_nonneg_u64(&slice[pos..tok_end]).and_then(|val| usize::try_from(val).ok())
    });
    TailXrefMarkers {
        eof_pos,
        startxref_pos,
        startxref_target,
    }
}

fn rfind_subslice(haystack: &[u8], needle: &[u8], start_pos: usize) -> Option<usize> {
    haystack
        .get(start_pos..)?
        .windows(needle.len())
        .rposition(|window| window == needle)
        .map(|pos| start_pos + pos)
}

/// Detects line-anchored `N G obj` headers hidden inside a string literal that
/// `lopdf::Reader::scan_object_markers` would otherwise pick up during
/// cross-reference reconstruction.
pub(super) fn contains_line_start_obj_header(inner: &[u8]) -> bool {
    let mut at_line_start = false;
    for (idx, &b) in inner.iter().enumerate() {
        if at_line_start && b.is_ascii_digit() && starts_indirect_object_header(&inner[idx..]) {
            return true;
        }
        match b {
            b'\r' | b'\n' => at_line_start = true,
            b' ' | b'\t' => {}
            _ => at_line_start = false,
        }
    }
    false
}

fn starts_indirect_object_header(input: &[u8]) -> bool {
    let n1 = input.iter().take_while(|b| b.is_ascii_digit()).count();
    if n1 == 0 || n1 > 10 {
        return false;
    }
    let rest = &input[n1..];
    let ws1 = rest
        .iter()
        .take_while(|&&b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .count();
    if ws1 == 0 {
        return false;
    }
    let rest = &rest[ws1..];
    let n2 = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    if n2 == 0 || n2 > 5 {
        return false;
    }
    let rest = &rest[n2..];
    let ws2 = rest
        .iter()
        .take_while(|&&b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .count();
    if ws2 == 0 {
        return false;
    }
    let Some(tail) = rest[ws2..].strip_prefix(b"obj") else {
        return false;
    };
    !matches!(tail.first(), Some(b) if b.is_ascii_alphanumeric())
}
