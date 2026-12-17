//! Bounded PDF `ObjStm` header and body structural validator (spec #4755 / #4853).
//!
//! Validates decompressed object stream containers before `lopdf` invokes
//! `ObjectStream::new_with_limit`, rejecting non-UTF-8 or malformed headers,
//! trailing index pairs past `/N`, duplicate or non-increasing offsets, and
//! dense token amplification bombs.

use lopdf::{Dictionary, Object};

use super::preflight::{MAX_PDF_OBJSTM_OBJECTS_PER_STREAM, preflight_limit};
use super::raw_lex::{
    parse_nonneg_u64, scan_regular_token_end, skip_hex_string, skip_literal_string,
    skip_ws_and_comments,
};
use crate::convert_error::ConvertError;

/// Maximum tokens allowed across one `ObjStm` body so `[0 0 ...]` cannot
/// amplify 104x into `lopdf::Object` heap allocations.
const MAX_PDF_OBJSTM_BODY_TOKENS: usize = 250_000;

/// Validates a decompressed `ObjStm` header and body BEFORE `lopdf` invokes
/// `ObjectStream::new_with_limit`, returning the object count `N`.
///
/// Rejects:
/// - Missing/invalid `/N` or `/First`
/// - `N > MAX_PDF_OBJSTM_OBJECTS_PER_STREAM` or exceeding `remaining_total_objects`
/// - Non-UTF-8 header bytes, invalid header characters, or trailing pairs beyond `/N`
/// - Duplicate, decreasing, or out-of-bounds object offsets
/// - Body token count exceeding `MAX_PDF_OBJSTM_BODY_TOKENS`
pub(super) fn validate_objstm_bytes(
    dict: &Dictionary,
    data: &[u8],
    remaining_total_objects: usize,
) -> Result<usize, ConvertError> {
    let n_i64 = dict
        .get(b"N")
        .and_then(Object::as_i64)
        .map_err(|_| preflight_limit("PDF ObjStm is missing integer /N".to_owned()))?;
    let first_i64 = dict
        .get(b"First")
        .and_then(Object::as_i64)
        .map_err(|_| preflight_limit("PDF ObjStm is missing integer /First".to_owned()))?;

    let Ok(n) = usize::try_from(n_i64) else {
        return Err(preflight_limit("PDF ObjStm has negative /N".to_owned()));
    };
    let Ok(first) = usize::try_from(first_i64) else {
        return Err(preflight_limit("PDF ObjStm has negative /First".to_owned()));
    };

    if n > MAX_PDF_OBJSTM_OBJECTS_PER_STREAM || n > remaining_total_objects {
        return Err(preflight_limit(format!(
            "PDF ObjStm object count ({n}) exceeds safety limit"
        )));
    }
    if first > data.len() {
        return Err(preflight_limit(
            "PDF ObjStm /First offset exceeds decompressed stream length".to_owned(),
        ));
    }

    let header = &data[..first];
    let body = &data[first..];
    validate_objstm_header_syntax(header)?;

    let mut cursor = 0usize;
    let mut prev_offset: Option<usize> = None;
    let mut rel_offsets = Vec::with_capacity(n);

    for _ in 0..n {
        let Some((obj_id_u64, next)) = read_header_u64(header, cursor) else {
            return Err(preflight_limit(
                "PDF ObjStm header has malformed object number".to_owned(),
            ));
        };
        if u32::try_from(obj_id_u64).is_err() {
            return Err(preflight_limit(
                "PDF ObjStm header object number overflows u32".to_owned(),
            ));
        }
        let Some((rel_offset_u64, next)) = read_header_u64(header, next) else {
            return Err(preflight_limit(
                "PDF ObjStm header has malformed object offset".to_owned(),
            ));
        };
        cursor = next;

        if u32::try_from(rel_offset_u64).is_err() {
            return Err(preflight_limit(
                "PDF ObjStm offset overflows u32".to_owned(),
            ));
        }
        let Ok(rel_offset) = usize::try_from(rel_offset_u64) else {
            return Err(preflight_limit(
                "PDF ObjStm offset overflows usize".to_owned(),
            ));
        };
        if rel_offset >= body.len() {
            return Err(preflight_limit(
                "PDF ObjStm object offset is out of bounds".to_owned(),
            ));
        }
        if let Some(prev) = prev_offset
            && rel_offset <= prev
        {
            return Err(preflight_limit(
                "PDF ObjStm contains duplicate or non-increasing object offsets".to_owned(),
            ));
        }
        prev_offset = Some(rel_offset);
        rel_offsets.push(rel_offset);
    }

    // `lopdf::ObjectStream::new_with_limit` parses EVERY whitespace-separated pair
    // in `header`, even beyond `/N`. Reject any trailing tokens past `n` pairs.
    if skip_ws_and_comments(header, cursor) != header.len() {
        return Err(preflight_limit(
            "PDF ObjStm header contains trailing tokens beyond /N pairs".to_owned(),
        ));
    }

    // Enforce a linear token cap across each object slice in the ObjStm body so
    // an unclosed string in an earlier object cannot hide a dense `[0 0 ...]`
    // amplification bomb in a later object.
    let mut total_tokens = 0usize;
    for (idx, &start) in rel_offsets.iter().enumerate() {
        let end = rel_offsets.get(idx + 1).copied().unwrap_or(body.len());
        let remaining_tokens = MAX_PDF_OBJSTM_BODY_TOKENS.saturating_sub(total_tokens);
        let Some(slice_tokens) = count_objstm_body_tokens(&body[start..end], remaining_tokens)
        else {
            return Err(preflight_limit(format!(
                "PDF ObjStm body exceeded {MAX_PDF_OBJSTM_BODY_TOKENS}-token safety limit"
            )));
        };
        total_tokens += slice_tokens;
    }

    Ok(n)
}

/// Ensures `header` is valid UTF-8 and contains only ASCII PDF whitespace
/// (` `, `\t`, `\r`, `\n`, `\x0C`), `%` line comments, and ASCII decimal digits
/// so `lopdf`'s `str::split_whitespace` sees the exact same tokens as
/// `read_header_u64`.
fn validate_objstm_header_syntax(header: &[u8]) -> Result<(), ConvertError> {
    if std::str::from_utf8(header).is_err() {
        return Err(preflight_limit(
            "PDF ObjStm header is not valid UTF-8".to_owned(),
        ));
    }
    let mut pos = 0usize;
    let len = header.len();
    while pos < len {
        let b = header[pos];
        if b == b'%' {
            pos += 1;
            while pos < len && header[pos] != b'\n' && header[pos] != b'\r' {
                pos += 1;
            }
        } else if b.is_ascii_digit() || matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0C) {
            pos += 1;
        } else {
            return Err(preflight_limit(
                "PDF ObjStm header contains invalid non-numeric character".to_owned(),
            ));
        }
    }
    Ok(())
}

fn read_header_u64(header: &[u8], start: usize) -> Option<(u64, usize)> {
    let pos = skip_ws_and_comments(header, start);
    if pos >= header.len() {
        return None;
    }
    let end = scan_regular_token_end(header, pos);
    let val = parse_nonneg_u64(&header[pos..end])?;
    Some((val, end))
}

fn count_objstm_body_tokens(body: &[u8], max_tokens: usize) -> Option<usize> {
    let mut pos = 0usize;
    let mut count = 0usize;
    let len = body.len();

    while pos < len {
        pos = skip_ws_and_comments(body, pos);
        if pos >= len {
            break;
        }
        count += 1;
        if count > max_tokens {
            return None;
        }
        match body[pos] {
            b'(' => pos = skip_literal_string(body, pos).unwrap_or(len),
            b'<' if pos + 1 < len && body[pos + 1] == b'<' => pos += 2,
            b'<' => pos = skip_hex_string(body, pos).unwrap_or(len),
            b'>' if pos + 1 < len && body[pos + 1] == b'>' => pos += 2,
            b'[' | b']' | b'>' | b')' | b'{' | b'}' => pos += 1,
            b'/' => pos = scan_regular_token_end(body, pos + 1),
            _ => pos = scan_regular_token_end(body, pos),
        }
    }
    Some(count)
}
