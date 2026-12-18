//! Low-level raw PDF byte-stream lexer and tail-marker helpers (spec #4755 / #4853).
//!
//! Shared byte classifiers, comment/whitespace skipping, `#XX` name decoding,
//! string scanning, and tail `startxref` / `%%EOF` location used by preflight,
//! `ObjStm` validation, `XRef` decoding, and content-stream tokenization.

use std::borrow::Cow;

use super::tokens::hex_nibble;

#[derive(Clone, Copy, Debug)]
pub(super) struct ByteInterval {
    pub(super) start: usize,
    pub(super) end: usize,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct TailXrefMarkers {
    pub(super) eof_pos: Option<usize>,
    pub(super) startxref_pos: Option<usize>,
    pub(super) startxref_target: Option<usize>,
}

pub(super) fn offset_inside_any_interval(offset: usize, intervals: &[ByteInterval]) -> bool {
    let idx = intervals.partition_point(|interval| interval.start <= offset);
    if idx == 0 {
        return false;
    }
    let candidate = intervals[idx - 1];
    offset >= candidate.start && offset < candidate.end
}

pub(super) fn skip_stream_eol(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
    while pos < len && matches!(bytes[pos], b' ' | b'\t') {
        pos += 1;
    }
    if pos < len && bytes[pos] == b'\r' {
        pos += 1;
        if pos < len && bytes[pos] == b'\n' {
            pos += 1;
        }
    } else if pos < len && bytes[pos] == b'\n' {
        pos += 1;
    }
    pos
}

pub(super) fn match_endstream_at(bytes: &[u8], mut pos: usize) -> Option<usize> {
    let len = bytes.len();
    while pos < len && matches!(bytes[pos], b' ' | b'\t' | b'\r' | b'\n') {
        pos += 1;
    }
    if bytes[pos..].starts_with(b"endstream") {
        let after = pos + b"endstream".len();
        if after == len || is_pdf_ws(bytes[after]) || is_pdf_delim(bytes[after]) {
            return Some(after);
        }
    }
    None
}

pub(super) fn find_next_endstream(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let needle = b"endstream";
    if start >= bytes.len() || bytes.len() - start < needle.len() {
        return None;
    }
    let mut i = start;
    let limit = bytes.len() - needle.len();
    while i <= limit {
        if &bytes[i..i + needle.len()] == needle {
            let before_ok = i == start || is_pdf_ws(bytes[i - 1]);
            let after = i + needle.len();
            let after_ok =
                after == bytes.len() || is_pdf_ws(bytes[after]) || is_pdf_delim(bytes[after]);
            if before_ok && after_ok {
                return Some((i, after));
            }
        }
        i += 1;
    }
    None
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
        let raw_tok = &slice[pos..tok_end];
        let digits = raw_tok.strip_prefix(b"+").unwrap_or(raw_tok);
        parse_nonneg_u64(digits).and_then(|val| usize::try_from(val).ok())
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

pub(super) fn starts_indirect_object_header(input: &[u8]) -> bool {
    parse_indirect_object_header(input).is_some()
}

pub(super) fn parse_indirect_object_header(input: &[u8]) -> Option<((u32, u16), usize)> {
    let n1 = input.iter().take_while(|b| b.is_ascii_digit()).count();
    if n1 == 0 || n1 > 10 {
        return None;
    }
    let obj_num = u32::try_from(parse_nonneg_u64(&input[..n1])?).ok()?;
    let rest = &input[n1..];
    let ws1 = rest
        .iter()
        .take_while(|&&b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .count();
    if ws1 == 0 {
        return None;
    }
    let rest = &rest[ws1..];
    let n2 = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    if n2 == 0 || n2 > 5 {
        return None;
    }
    let gen_num = u16::try_from(parse_nonneg_u64(&rest[..n2])?).ok()?;
    let rest = &rest[n2..];
    let ws2 = rest
        .iter()
        .take_while(|&&b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .count();
    if ws2 == 0 {
        return None;
    }
    let tail = rest[ws2..].strip_prefix(b"obj")?;
    if matches!(tail.first(), Some(b) if b.is_ascii_alphanumeric()) {
        return None;
    }
    let consumed = n1 + ws1 + n2 + ws2 + b"obj".len();
    Some(((obj_num, gen_num), consumed))
}
