//! Single-pass RFC 8259 JSON scanner for JSON-RPC envelope extraction and
//! nesting-depth validation without allocating a DOM (ADR 0140's E1).

use std::borrow::Cow;

use super::MAX_DEPTH;

/// What a JSON line's top-level value is.
pub(super) enum TopLevel {
    /// A JSON object, whose members were passed to the field callback.
    Object,
    /// A JSON array (a batch, which the protocol does not take).
    Batch,
    /// Any scalar value (string, number, boolean, or `null`).
    Scalar,
}

/// Why single-pass scanning rejected a line.
pub(super) enum ScanError {
    TooDeep,
    Syntax(&'static str),
}

#[inline]
fn skip_ws(bytes: &[u8], pos: &mut usize) {
    let mut i = *pos;
    if bytes.get(i).is_none_or(|&b| b > b' ') {
        return;
    }
    while let Some(&b) = bytes.get(i) {
        if b > b' ' || !matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
            break;
        }
        i += 1;
    }
    *pos = i;
}

/// Returns a bitmask with bit 7 set in each little-endian byte lane of `word`
/// holding an unescaped control byte (`< 0x20`), `"` (`0x22`), or `\` (`0x5C`).
/// Plain bytes (including high-bit UTF-8 bytes `0x80..=0xFF`) produce neither a
/// borrow nor a high bit, so `(mask.trailing_zeros() >> 3) as usize` is the
/// exact lane offset `0..8` of the first stop byte whenever `mask != 0`.
#[inline]
const fn string_stop_mask(word: u64) -> u64 {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGHS: u64 = 0x8080_8080_8080_8080;
    const CTRL: u64 = 0x2020_2020_2020_2020;
    const QUOTE: u64 = 0x2222_2222_2222_2222;
    const SLASH: u64 = 0x5C5C_5C5C_5C5C_5C5C;

    let ctrl = word.wrapping_sub(CTRL) & !word & HIGHS;
    let quote_xor = word ^ QUOTE;
    let quote = quote_xor.wrapping_sub(ONES) & !quote_xor & HIGHS;
    let slash_xor = word ^ SLASH;
    let slash = slash_xor.wrapping_sub(ONES) & !slash_xor & HIGHS;
    ctrl | quote | slash
}

/// Lookup table marking bytes that terminate a plain JSON string run:
/// unescaped control bytes (`< 0x20`), `"` (`0x22`), and `\` (`0x5C`).
const STRING_STOP: [bool; 256] = {
    let mut table = [false; 256];
    let mut i = 0;
    while i < 256 {
        table[i] = i < 0x20 || i == b'"' as usize || i == b'\\' as usize;
        i += 1;
    }
    table
};

/// Scans a JSON string starting at `bytes[*pos] == b'"'`, rejecting unescaped
/// control characters and malformed escapes. Returns whether any backslash
/// escape appeared inside the string.
fn scan_string(bytes: &[u8], pos: &mut usize) -> Result<bool, ScanError> {
    let mut i = *pos;
    if bytes.get(i) != Some(&b'"') {
        return Err(ScanError::Syntax("expected a JSON string"));
    }
    i += 1;
    let mut escaped = false;
    loop {
        let stop = loop {
            if let Some(&chunk) = bytes.get(i..).and_then(<[u8]>::first_chunk::<8>) {
                let mask = string_stop_mask(u64::from_le_bytes(chunk));
                if mask != 0 {
                    let offset = (mask.trailing_zeros() >> 3) as usize;
                    i += offset;
                    break chunk[offset];
                }
                i += 8;
            } else {
                while let Some(&b) = bytes.get(i) {
                    if STRING_STOP[usize::from(b)] {
                        break;
                    }
                    i += 1;
                }
                break *bytes
                    .get(i)
                    .ok_or(ScanError::Syntax("EOF while parsing a string"))?;
            }
        };
        if stop == b'"' {
            *pos = i + 1;
            return Ok(escaped);
        }
        if stop == b'\\' {
            escaped = true;
            i += 1;
            let &esc = bytes
                .get(i)
                .ok_or(ScanError::Syntax("EOF while parsing a string escape"))?;
            match esc {
                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => i += 1,
                b'u' => {
                    i += 1;
                    let hex = bytes
                        .get(i..)
                        .and_then(<[u8]>::first_chunk::<4>)
                        .ok_or(ScanError::Syntax("EOF while parsing unicode escape"))?;
                    if !hex.iter().all(u8::is_ascii_hexdigit) {
                        return Err(ScanError::Syntax("invalid unicode escape"));
                    }
                    i += 4;
                }
                _ => return Err(ScanError::Syntax("invalid escape character")),
            }
        } else {
            return Err(ScanError::Syntax("control character found in string"));
        }
    }
}

/// Scans an RFC 8259 JSON number starting at `*pos`, verifying overflow on
/// long or exponentiated numbers against `serde_json`.
fn scan_number(bytes: &[u8], pos: &mut usize) -> Result<(), ScanError> {
    let start = *pos;
    let mut i = start;
    if bytes.get(i) == Some(&b'-') {
        i += 1;
    }
    match bytes.get(i) {
        Some(b'0') => i += 1,
        Some(b'1'..=b'9') => {
            i += 1;
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
        }
        _ => return Err(ScanError::Syntax("invalid JSON number")),
    }
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        if !bytes.get(i).is_some_and(u8::is_ascii_digit) {
            return Err(ScanError::Syntax("invalid JSON number fraction"));
        }
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    let mut has_exp = false;
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        has_exp = true;
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        if !bytes.get(i).is_some_and(u8::is_ascii_digit) {
            return Err(ScanError::Syntax("invalid JSON number exponent"));
        }
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    *pos = i;
    if has_exp || (i - start) > 20 {
        serde_json::from_slice::<serde::de::IgnoredAny>(&bytes[start..i])
            .map_err(|_| ScanError::Syntax("number out of range"))?;
    }
    Ok(())
}

#[inline]
fn scan_object_key(bytes: &[u8], pos: &mut usize) -> Result<(), ScanError> {
    scan_string(bytes, pos)?;
    skip_ws(bytes, pos);
    if bytes.get(*pos) != Some(&b':') {
        return Err(ScanError::Syntax("expected `:` after object key"));
    }
    *pos += 1;
    Ok(())
}

/// Validates one JSON value starting at `*pos` and nesting depth `start_depth`,
/// fast-pathing scalar values without setting up container nesting state.
fn scan_value(
    bytes: &[u8],
    pos: &mut usize,
    start_depth: usize,
    max_depth: usize,
) -> Result<(), ScanError> {
    skip_ws(bytes, pos);
    match bytes.get(*pos) {
        Some(b'"') => {
            scan_string(bytes, pos)?;
            Ok(())
        }
        Some(b'-' | b'0'..=b'9') => scan_number(bytes, pos),
        Some(b't')
            if bytes
                .get(*pos..)
                .is_some_and(|rest| rest.starts_with(b"true")) =>
        {
            *pos += 4;
            Ok(())
        }
        Some(b'f')
            if bytes
                .get(*pos..)
                .is_some_and(|rest| rest.starts_with(b"false")) =>
        {
            *pos += 5;
            Ok(())
        }
        Some(b'n')
            if bytes
                .get(*pos..)
                .is_some_and(|rest| rest.starts_with(b"null")) =>
        {
            *pos += 4;
            Ok(())
        }
        Some(b'{' | b'[') => scan_container(bytes, pos, start_depth, max_depth),
        _ => Err(ScanError::Syntax("expected a JSON value")),
    }
}

/// Iteratively validates a JSON object or array starting at `*pos` and nesting
/// depth `start_depth`, tracking container kinds in one 64-bit register
/// (`MAX_DEPTH == 64`: bit `d` set means object at depth `d`, clear means array).
fn scan_container(
    bytes: &[u8],
    pos: &mut usize,
    start_depth: usize,
    max_depth: usize,
) -> Result<(), ScanError> {
    let limit = max_depth.min(MAX_DEPTH);
    let mut is_object = 0_u64;
    let mut depth = start_depth;
    'value: loop {
        skip_ws(bytes, pos);
        match bytes.get(*pos) {
            Some(b'{') => {
                if depth >= limit {
                    return Err(ScanError::TooDeep);
                }
                *pos += 1;
                skip_ws(bytes, pos);
                if bytes.get(*pos) == Some(&b'}') {
                    *pos += 1;
                } else {
                    is_object |= 1_u64 << depth;
                    depth += 1;
                    scan_object_key(bytes, pos)?;
                    continue 'value;
                }
            }
            Some(b'[') => {
                if depth >= limit {
                    return Err(ScanError::TooDeep);
                }
                *pos += 1;
                skip_ws(bytes, pos);
                if bytes.get(*pos) == Some(&b']') {
                    *pos += 1;
                } else {
                    is_object &= !(1_u64 << depth);
                    depth += 1;
                    continue 'value;
                }
            }
            Some(b'"') => {
                scan_string(bytes, pos)?;
            }
            Some(b't')
                if bytes
                    .get(*pos..)
                    .is_some_and(|rest| rest.starts_with(b"true")) =>
            {
                *pos += 4;
            }
            Some(b'f')
                if bytes
                    .get(*pos..)
                    .is_some_and(|rest| rest.starts_with(b"false")) =>
            {
                *pos += 5;
            }
            Some(b'n')
                if bytes
                    .get(*pos..)
                    .is_some_and(|rest| rest.starts_with(b"null")) =>
            {
                *pos += 4;
            }
            Some(b'-' | b'0'..=b'9') => {
                scan_number(bytes, pos)?;
            }
            _ => return Err(ScanError::Syntax("expected a JSON value")),
        }

        while depth > start_depth {
            skip_ws(bytes, pos);
            if (is_object & (1_u64 << (depth - 1))) != 0 {
                match bytes.get(*pos) {
                    Some(b',') => {
                        *pos += 1;
                        skip_ws(bytes, pos);
                        scan_object_key(bytes, pos)?;
                        continue 'value;
                    }
                    Some(b'}') => {
                        *pos += 1;
                        depth -= 1;
                    }
                    _ => return Err(ScanError::Syntax("expected `,` or `}`")),
                }
            } else {
                match bytes.get(*pos) {
                    Some(b',') => {
                        *pos += 1;
                        continue 'value;
                    }
                    Some(b']') => {
                        *pos += 1;
                        depth -= 1;
                    }
                    _ => return Err(ScanError::Syntax("expected `,` or `]`")),
                }
            }
        }
        return Ok(());
    }
}

/// Scans a top-level JSON object and invokes `on_field` with each decoded key
/// and raw value slice in one pass.
pub(super) fn parse_object_fields<'a>(
    line: &'a str,
    max_depth: usize,
    mut on_field: impl FnMut(Cow<'a, str>, &'a str),
) -> Result<(), ScanError> {
    let bytes = line.as_bytes();
    let mut pos = 0;
    skip_ws(bytes, &mut pos);
    if bytes.get(pos) != Some(&b'{') {
        return Err(ScanError::Syntax("expected a JSON object"));
    }
    if max_depth == 0 {
        return Err(ScanError::TooDeep);
    }
    pos += 1;
    skip_ws(bytes, &mut pos);
    if bytes.get(pos) == Some(&b'}') {
        pos += 1;
    } else {
        loop {
            let key_start = pos;
            let escaped = scan_string(bytes, &mut pos)?;
            let key_end = pos;
            let key = if escaped {
                let unescaped = serde_json::from_str::<String>(&line[key_start..key_end])
                    .map_err(|_| ScanError::Syntax("invalid escaped object key"))?;
                Cow::Owned(unescaped)
            } else {
                Cow::Borrowed(&line[key_start + 1..key_end - 1])
            };
            skip_ws(bytes, &mut pos);
            if bytes.get(pos) != Some(&b':') {
                return Err(ScanError::Syntax("expected `:` after object key"));
            }
            pos += 1;
            skip_ws(bytes, &mut pos);
            let value_start = pos;
            scan_value(bytes, &mut pos, 1, max_depth)?;
            let value_end = pos;
            on_field(key, &line[value_start..value_end]);
            skip_ws(bytes, &mut pos);
            match bytes.get(pos) {
                Some(b',') => {
                    pos += 1;
                    skip_ws(bytes, &mut pos);
                }
                Some(b'}') => {
                    pos += 1;
                    break;
                }
                _ => return Err(ScanError::Syntax("expected `,` or `}`")),
            }
        }
    }
    skip_ws(bytes, &mut pos);
    if pos != bytes.len() {
        return Err(ScanError::Syntax("trailing characters"));
    }
    Ok(())
}

/// Validates a JSON line in a single pass while enforcing `max_depth` and
/// passing top-level object members to `on_field`.
pub(super) fn parse_top_level<'a>(
    line: &'a str,
    max_depth: usize,
    on_field: impl FnMut(Cow<'a, str>, &'a str),
) -> Result<TopLevel, ScanError> {
    let bytes = line.as_bytes();
    let mut pos = 0;
    skip_ws(bytes, &mut pos);
    match bytes.get(pos) {
        Some(b'{') => {
            parse_object_fields(line, max_depth, on_field)?;
            Ok(TopLevel::Object)
        }
        Some(b'[') => {
            scan_value(bytes, &mut pos, 0, max_depth)?;
            skip_ws(bytes, &mut pos);
            if pos != bytes.len() {
                return Err(ScanError::Syntax("trailing characters"));
            }
            Ok(TopLevel::Batch)
        }
        Some(b'"') => {
            let start = pos;
            let escaped = scan_string(bytes, &mut pos)?;
            if escaped {
                serde_json::from_str::<String>(&line[start..pos])
                    .map_err(|_| ScanError::Syntax("invalid escaped scalar string"))?;
            }
            skip_ws(bytes, &mut pos);
            if pos != bytes.len() {
                return Err(ScanError::Syntax("trailing characters"));
            }
            Ok(TopLevel::Scalar)
        }
        Some(_) => {
            scan_value(bytes, &mut pos, 0, max_depth)?;
            skip_ws(bytes, &mut pos);
            if pos != bytes.len() {
                return Err(ScanError::Syntax("trailing characters"));
            }
            Ok(TopLevel::Scalar)
        }
        None => Err(ScanError::Syntax("EOF while parsing a value")),
    }
}

/// Whether `line` nests arrays and objects deeper than `limit`, outside its
/// strings. Used only on cold parse/UTF-8 error paths to preserve
/// `MessageTooDeep` error precedence on malformed input.
pub(super) fn nesting_exceeds(line: &[u8], limit: usize) -> bool {
    let mut depth = 0_usize;
    let mut at = 0;
    while let Some(&byte) = line.get(at) {
        at += 1;
        match byte {
            b'"' => match string_end(line, at) {
                Some(end) => at = end,
                None => return false,
            },
            b'[' | b'{' => {
                depth += 1;
                if depth > limit {
                    return true;
                }
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    false
}

/// Where the string whose text starts at `at` of `line` ends, just past
/// its closing quote, found a word at a time; none when it never ends.
fn string_end(line: &[u8], mut at: usize) -> Option<usize> {
    loop {
        let found = memchr::memchr2(b'"', b'\\', line.get(at..)?)?;
        let byte = line.get(at + found).copied();
        at += found + 1;
        if byte == Some(b'"') {
            return Some(at);
        }
        // An escape: the byte after it is the string's own.
        at += 1;
    }
}
