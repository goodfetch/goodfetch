//! Single-pass RFC 8259 JSON scanner for JSON-RPC envelope extraction and
//! nesting-depth validation without allocating a DOM (ADR 0140's E1).

use std::borrow::Cow;
use std::ops::Range;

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

/// One top-level object key: either an unescaped byte range in `line` or an
/// already-unescaped string.
pub(super) enum RawKey {
    Plain(Range<usize>),
    Unescaped(String),
}

impl RawKey {
    /// The key's bytes when unescaped, else the unescaped string's bytes.
    #[inline]
    pub(super) fn as_bytes<'a>(&'a self, bytes: &'a [u8]) -> &'a [u8] {
        match self {
            Self::Plain(range) => &bytes[range.clone()],
            Self::Unescaped(text) => text.as_bytes(),
        }
    }

    /// Converts the key to a [`Cow`] referencing `line` when plain.
    pub(super) fn into_cow(self, line: &str) -> Cow<'_, str> {
        match self {
            Self::Plain(range) => Cow::Borrowed(&line[range]),
            Self::Unescaped(text) => Cow::Owned(text),
        }
    }
}

#[inline(always)]
fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    if bytes.get(i).is_none_or(|&b| b > b' ') {
        return i;
    }
    while let Some(&b) = bytes.get(i) {
        if b > b' ' || !matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
            break;
        }
        i += 1;
    }
    i
}

/// Fast 8-byte SWAR stop mask setting bit 7 of any byte lane holding `< 0x23`
/// (control bytes `0x00..=0x1F`, `' '`, `'!'`, and `'"'`) or `'\\'` (`0x5C`).
/// Plain bytes `>= 0x23` (including UTF-8 high bytes `0x80..=0xFF`) produce
/// neither a borrow nor a high bit, so `((mask.trailing_zeros() >> 3) as usize) & 7`
/// is the exact first stop lane whenever `mask != 0`.
#[inline(always)]
const fn string_stop_mask_fast(word: u64) -> u64 {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGHS: u64 = 0x8080_8080_8080_8080;
    const BELOW_HASH: u64 = 0x2323_2323_2323_2323;
    const SLASH: u64 = 0x5C5C_5C5C_5C5C_5C5C;

    let low = word.wrapping_sub(BELOW_HASH) & !word;
    let slash_xor = word ^ SLASH;
    let slash = slash_xor.wrapping_sub(ONES) & !slash_xor;
    (low | slash) & HIGHS
}

/// Exact 8-byte SWAR stop mask setting bit 7 only on control bytes (`< 0x20`),
/// `"` (`0x22`), or `\` (`0x5C`), used in [`scan_string_slow`] so strings with
/// spaces or `!` still advance 8 bytes at a time.
#[inline]
const fn string_stop_mask_exact(word: u64) -> u64 {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGHS: u64 = 0x8080_8080_8080_8080;
    const CTRL: u64 = 0x2020_2020_2020_2020;
    const QUOTE: u64 = 0x2222_2222_2222_2222;
    const SLASH: u64 = 0x5C5C_5C5C_5C5C_5C5C;

    let ctrl = word.wrapping_sub(CTRL) & !word;
    let quote_xor = word ^ QUOTE;
    let quote = quote_xor.wrapping_sub(ONES) & !quote_xor;
    let slash_xor = word ^ SLASH;
    let slash = slash_xor.wrapping_sub(ONES) & !slash_xor;
    (ctrl | quote | slash) & HIGHS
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

/// Scans a JSON string starting at `bytes[pos] == b'"'`, rejecting unescaped
/// control characters and malformed escapes. Returns `(next_pos, escaped)`.
#[inline(always)]
fn scan_string(bytes: &[u8], pos: usize) -> Result<(usize, bool), ScanError> {
    let Some((&b'"', mut rest)) = bytes.get(pos..).and_then(<[u8]>::split_first) else {
        return Err(ScanError::Syntax("expected a JSON string"));
    };
    let total = bytes.len();
    while let Some((&chunk, next)) = rest.split_first_chunk::<8>() {
        let mask = string_stop_mask_fast(u64::from_le_bytes(chunk));
        if mask != 0 {
            let offset = ((mask.trailing_zeros() >> 3) as usize) & 7;
            let stop = chunk[offset];
            let stop_pos = total - rest.len() + offset;
            if stop == b'"' {
                return Ok((stop_pos + 1, false));
            }
            return scan_string_slow(bytes, stop_pos);
        }
        rest = next;
    }
    scan_string_tail(bytes, total - rest.len())
}

/// Tail byte loop for the final `< 8` bytes of `bytes` inside a plain string.
#[inline]
fn scan_string_tail(bytes: &[u8], mut i: usize) -> Result<(usize, bool), ScanError> {
    while let Some(&b) = bytes.get(i) {
        if STRING_STOP[usize::from(b)] {
            if b == b'"' {
                return Ok((i + 1, false));
            }
            return scan_string_slow(bytes, i);
        }
        i += 1;
    }
    Err(ScanError::Syntax("EOF while parsing a string"))
}

/// Cold continuation of [`scan_string`] once a space, `!`, backslash escape,
/// or control byte is encountered. Uses [`string_stop_mask_exact`] so strings
/// containing spaces or escapes still scan linearly at 8 bytes per iteration.
#[cold]
#[inline(never)]
fn scan_string_slow(bytes: &[u8], mut i: usize) -> Result<(usize, bool), ScanError> {
    let mut escaped = false;
    let total = bytes.len();
    loop {
        let stop = match bytes.get(i) {
            Some(&b) if STRING_STOP[usize::from(b)] => b,
            Some(_) => {
                i += 1;
                let mut rest = bytes.get(i..).unwrap_or(&[]);
                let found = loop {
                    if let Some((&chunk, next)) = rest.split_first_chunk::<8>() {
                        let mask = string_stop_mask_exact(u64::from_le_bytes(chunk));
                        if mask != 0 {
                            let offset = ((mask.trailing_zeros() >> 3) as usize) & 7;
                            i = total - rest.len() + offset;
                            break chunk[offset];
                        }
                        rest = next;
                    } else {
                        i = total - rest.len();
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
                found
            }
            None => return Err(ScanError::Syntax("EOF while parsing a string")),
        };
        if stop == b'"' {
            return Ok((i + 1, escaped));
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

/// Scans an RFC 8259 JSON number starting at `start`, verifying overflow on
/// long or exponentiated numbers against `serde_json`.
#[inline]
fn scan_number(bytes: &[u8], start: usize) -> Result<usize, ScanError> {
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
    if has_exp || (i - start) > 20 {
        serde_json::from_slice::<serde::de::IgnoredAny>(&bytes[start..i])
            .map_err(|_| ScanError::Syntax("number out of range"))?;
    }
    Ok(i)
}

#[inline(always)]
fn scan_object_key(bytes: &[u8], pos: usize) -> Result<usize, ScanError> {
    let (next, _) = scan_string(bytes, pos)?;
    let next = skip_ws(bytes, next);
    if bytes.get(next) != Some(&b':') {
        return Err(ScanError::Syntax("expected `:` after object key"));
    }
    Ok(next + 1)
}

/// Validates one JSON value starting at `pos` (after leading whitespace) and
/// nesting depth `start_depth`, fast-pathing scalar values without setting up
/// container nesting state. Returns `(next_pos, string_escaped)`.
#[inline]
fn scan_value(
    bytes: &[u8],
    pos: usize,
    start_depth: usize,
    max_depth: usize,
) -> Result<(usize, bool), ScanError> {
    match bytes.get(pos) {
        Some(b'"') => scan_string(bytes, pos),
        Some(b'-' | b'0'..=b'9') => scan_number(bytes, pos).map(|next| (next, false)),
        Some(b't')
            if bytes
                .get(pos..)
                .is_some_and(|rest| rest.starts_with(b"true")) =>
        {
            Ok((pos + 4, false))
        }
        Some(b'f')
            if bytes
                .get(pos..)
                .is_some_and(|rest| rest.starts_with(b"false")) =>
        {
            Ok((pos + 5, false))
        }
        Some(b'n')
            if bytes
                .get(pos..)
                .is_some_and(|rest| rest.starts_with(b"null")) =>
        {
            Ok((pos + 4, false))
        }
        Some(b'{' | b'[') => {
            scan_container(bytes, pos, start_depth, max_depth).map(|next| (next, false))
        }
        _ => Err(ScanError::Syntax("expected a JSON value")),
    }
}

/// Iteratively validates a JSON object or array starting at `pos` (pointing at
/// `{` or `[`) and nesting depth `start_depth`, tracking container kinds in one
/// 64-bit register (`MAX_DEPTH == 64`: bit `d` set means object at depth `d`,
/// clear means array).
fn scan_container(
    bytes: &[u8],
    mut i: usize,
    start_depth: usize,
    max_depth: usize,
) -> Result<usize, ScanError> {
    let limit = max_depth.min(MAX_DEPTH);
    let mut is_object = 0_u64;
    let mut depth = start_depth;
    'value: loop {
        match bytes.get(i) {
            Some(b'{') => {
                if depth >= limit {
                    return Err(ScanError::TooDeep);
                }
                i = skip_ws(bytes, i + 1);
                if bytes.get(i) == Some(&b'}') {
                    i += 1;
                } else {
                    is_object |= 1_u64 << depth;
                    depth += 1;
                    i = skip_ws(bytes, scan_object_key(bytes, i)?);
                    continue 'value;
                }
            }
            Some(b'[') => {
                if depth >= limit {
                    return Err(ScanError::TooDeep);
                }
                i = skip_ws(bytes, i + 1);
                if bytes.get(i) == Some(&b']') {
                    i += 1;
                } else {
                    is_object &= !(1_u64 << depth);
                    depth += 1;
                    continue 'value;
                }
            }
            Some(b'"') => {
                (i, _) = scan_string(bytes, i)?;
            }
            Some(b't') if bytes.get(i..).is_some_and(|rest| rest.starts_with(b"true")) => {
                i += 4;
            }
            Some(b'f')
                if bytes
                    .get(i..)
                    .is_some_and(|rest| rest.starts_with(b"false")) =>
            {
                i += 5;
            }
            Some(b'n') if bytes.get(i..).is_some_and(|rest| rest.starts_with(b"null")) => {
                i += 4;
            }
            Some(b'-' | b'0'..=b'9') => {
                i = scan_number(bytes, i)?;
            }
            _ => return Err(ScanError::Syntax("expected a JSON value")),
        }

        while depth > start_depth {
            i = skip_ws(bytes, i);
            if (is_object & (1_u64 << (depth - 1))) != 0 {
                match bytes.get(i) {
                    Some(b',') => {
                        i = skip_ws(bytes, i + 1);
                        i = skip_ws(bytes, scan_object_key(bytes, i)?);
                        continue 'value;
                    }
                    Some(b'}') => {
                        i += 1;
                        depth -= 1;
                    }
                    _ => return Err(ScanError::Syntax("expected `,` or `}`")),
                }
            } else {
                match bytes.get(i) {
                    Some(b',') => {
                        i = skip_ws(bytes, i + 1);
                        continue 'value;
                    }
                    Some(b']') => {
                        i += 1;
                        depth -= 1;
                    }
                    _ => return Err(ScanError::Syntax("expected `,` or `]`")),
                }
            }
        }
        return Ok(i);
    }
}

/// Scans the body of a top-level JSON object starting just after `{` at `pos`
/// and invokes `on_field` with each decoded key, raw value byte range, and
/// whether a string value contained a backslash escape.
fn parse_object_body(
    line: &str,
    mut pos: usize,
    max_depth: usize,
    mut on_field: impl FnMut(RawKey, Range<usize>, bool),
) -> Result<(), ScanError> {
    if max_depth == 0 {
        return Err(ScanError::TooDeep);
    }
    let bytes = line.as_bytes();
    pos = skip_ws(bytes, pos);
    if bytes.get(pos) == Some(&b'}') {
        pos += 1;
    } else {
        loop {
            let key_start = pos;
            let (key_end, key_escaped) = scan_string(bytes, pos)?;
            let key = if key_escaped {
                let unescaped = serde_json::from_str::<String>(&line[key_start..key_end])
                    .map_err(|_| ScanError::Syntax("invalid escaped object key"))?;
                RawKey::Unescaped(unescaped)
            } else {
                RawKey::Plain(key_start + 1..key_end - 1)
            };
            pos = skip_ws(bytes, key_end);
            if bytes.get(pos) != Some(&b':') {
                return Err(ScanError::Syntax("expected `:` after object key"));
            }
            pos = skip_ws(bytes, pos + 1);
            let value_start = pos;
            let (value_end, value_escaped) = scan_value(bytes, pos, 1, max_depth)?;
            on_field(key, value_start..value_end, value_escaped);
            pos = skip_ws(bytes, value_end);
            match bytes.get(pos) {
                Some(b',') => {
                    pos = skip_ws(bytes, pos + 1);
                }
                Some(b'}') => {
                    pos += 1;
                    break;
                }
                _ => return Err(ScanError::Syntax("expected `,` or `}`")),
            }
        }
    }
    pos = skip_ws(bytes, pos);
    if pos != bytes.len() {
        return Err(ScanError::Syntax("trailing characters"));
    }
    Ok(())
}

/// Scans a top-level JSON object and invokes `on_field` with each decoded key
/// and raw value byte range in one pass.
pub(super) fn parse_object_fields(
    line: &str,
    max_depth: usize,
    on_field: impl FnMut(RawKey, Range<usize>, bool),
) -> Result<(), ScanError> {
    let bytes = line.as_bytes();
    let pos = skip_ws(bytes, 0);
    if bytes.get(pos) != Some(&b'{') {
        return Err(ScanError::Syntax("expected a JSON object"));
    }
    parse_object_body(line, pos + 1, max_depth, on_field)
}

/// Validates a JSON line in a single pass while enforcing `max_depth` and
/// passing top-level object members to `on_field`.
pub(super) fn parse_top_level(
    line: &str,
    max_depth: usize,
    on_field: impl FnMut(RawKey, Range<usize>, bool),
) -> Result<TopLevel, ScanError> {
    let bytes = line.as_bytes();
    let pos = skip_ws(bytes, 0);
    match bytes.get(pos) {
        Some(b'{') => {
            parse_object_body(line, pos + 1, max_depth, on_field)?;
            Ok(TopLevel::Object)
        }
        Some(b'[') => {
            let next = scan_container(bytes, pos, 0, max_depth)?;
            if skip_ws(bytes, next) != bytes.len() {
                return Err(ScanError::Syntax("trailing characters"));
            }
            Ok(TopLevel::Batch)
        }
        Some(b'"') => {
            let (next, escaped) = scan_string(bytes, pos)?;
            if escaped {
                serde_json::from_str::<String>(&line[pos..next])
                    .map_err(|_| ScanError::Syntax("invalid escaped scalar string"))?;
            }
            if skip_ws(bytes, next) != bytes.len() {
                return Err(ScanError::Syntax("trailing characters"));
            }
            Ok(TopLevel::Scalar)
        }
        Some(_) => {
            let (next, _) = scan_value(bytes, pos, 0, max_depth)?;
            if skip_ws(bytes, next) != bytes.len() {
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
