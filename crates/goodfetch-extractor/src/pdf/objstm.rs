//! Bounded PDF `ObjStm` header and body structural validator (spec #4755 / #4853).
//!
//! Validates decompressed object stream containers before `lopdf` invokes
//! `ObjectStream::new_with_limit`, rejecting non-UTF-8 or malformed headers,
//! trailing index pairs past `/N`, duplicate or non-increasing offsets, and
//! dense token amplification bombs.

use lopdf::{Dictionary, Object};

use super::preflight::{MAX_PDF_OBJSTM_OBJECTS_PER_STREAM, preflight_limit};
use super::raw_lex::{
    is_pdf_delim, is_pdf_ws, parse_nonneg_u64, scan_regular_token_end, skip_hex_string,
    skip_literal_string, skip_ws_and_comments,
};
use crate::convert_error::ConvertError;

/// Maximum tokens allowed across one `ObjStm` body so `[0 0 ...]` cannot
/// amplify 104x into `lopdf::Object` heap allocations.
const MAX_PDF_OBJSTM_BODY_TOKENS: usize = 250_000;

/// Maximum container nesting depth inside an `ObjStm` direct object
/// (matches `lopdf::reader::MAX_NESTING_DEPTH`).
const MAX_OBJSTM_NESTING_DEPTH: usize = 100;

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

    // Verify each object slice `&body[start..end]` contains at least one
    // non-whitespace/non-comment token, starts with a valid self-contained
    // direct PDF object, and ends with balanced delimiters/strings (zero
    // unclosed `[`, `<<`, `(`, `<` crossing `end`), while enforcing the
    // aggregate token cap.
    let mut total_tokens = 0usize;
    for (idx, &start) in rel_offsets.iter().enumerate() {
        let end = rel_offsets.get(idx + 1).copied().unwrap_or(body.len());
        let remaining_tokens = MAX_PDF_OBJSTM_BODY_TOKENS.saturating_sub(total_tokens);
        let slice_tokens = validate_objstm_slice(&body[start..end], remaining_tokens)?;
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ContainerFrame {
    Array,
    DictExpectKey,
    DictExpectVal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PrefixStep {
    /// Consumed a closing delimiter or dictionary key; keep looping.
    Consumed,
    /// Completed the top-level direct object (stack became empty).
    FinishedObject,
    /// Expect a direct object value at `self.pos`.
    ParseValue,
}

enum SliceError {
    TokenLimit,
    Malformed(&'static str),
}

/// Validates that one object slice `&body[start..end]` contains at least one
/// non-whitespace/non-comment token, starts with a valid self-contained direct
/// PDF object, and has balanced delimiters/strings throughout.
fn validate_objstm_slice(slice: &[u8], max_tokens: usize) -> Result<usize, ConvertError> {
    let mut parser = ObjStmSliceParser {
        bytes: slice,
        pos: 0,
        tokens: 0,
        max_tokens,
    };
    parser.skip_ws();
    if parser.pos >= slice.len() {
        return Err(preflight_limit(
            "PDF ObjStm object slice contains no tokens before next object offset".to_owned(),
        ));
    }

    parser.parse_direct_object().map_err(|err| match err {
        SliceError::TokenLimit => preflight_limit(format!(
            "PDF ObjStm body exceeded {MAX_PDF_OBJSTM_BODY_TOKENS}-token safety limit"
        )),
        SliceError::Malformed(msg) => preflight_limit(msg.to_owned()),
    })?;

    // Charge any trailing bytes in `&slice[parser.pos..]` against the token
    // cap and verify zero unclosed `[`, `<<`, `(`, `<` delimiters cross `end`
    // (preserving non-object trailing bytes such as PostScript `{ ... }` that
    // `lopdf::parser::direct_object` stops before).
    parser.scan_trailing_balanced().map_err(|err| match err {
        SliceError::TokenLimit => preflight_limit(format!(
            "PDF ObjStm body exceeded {MAX_PDF_OBJSTM_BODY_TOKENS}-token safety limit"
        )),
        SliceError::Malformed(msg) => preflight_limit(msg.to_owned()),
    })?;

    if parser.tokens == 0 {
        return Err(preflight_limit(
            "PDF ObjStm object slice contains no tokens".to_owned(),
        ));
    }
    Ok(parser.tokens)
}

struct ObjStmSliceParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    tokens: usize,
    max_tokens: usize,
}

impl ObjStmSliceParser<'_> {
    fn skip_ws(&mut self) {
        self.pos = skip_ws_and_comments(self.bytes, self.pos);
    }

    fn charge_token(&mut self) -> Result<(), SliceError> {
        self.tokens += 1;
        if self.tokens > self.max_tokens {
            return Err(SliceError::TokenLimit);
        }
        Ok(())
    }

    fn parse_direct_object(&mut self) -> Result<(), SliceError> {
        let mut stack: Vec<ContainerFrame> = Vec::new();
        loop {
            self.skip_ws();
            match self.step_container_prefix(&mut stack)? {
                PrefixStep::FinishedObject => return Ok(()),
                PrefixStep::Consumed => continue,
                PrefixStep::ParseValue => {}
            }

            let Some(&b) = self.bytes.get(self.pos) else {
                return Err(SliceError::Malformed(
                    "PDF ObjStm object has an unclosed container crossing slice boundary",
                ));
            };
            match b {
                b'[' => {
                    if stack.len() >= MAX_OBJSTM_NESTING_DEPTH {
                        return Err(SliceError::Malformed(
                            "PDF ObjStm object nesting depth exceeds safety limit",
                        ));
                    }
                    self.charge_token()?;
                    self.pos += 1;
                    stack.push(ContainerFrame::Array);
                    continue;
                }
                b'<' if self.bytes.get(self.pos + 1) == Some(&b'<') => {
                    if stack.len() >= MAX_OBJSTM_NESTING_DEPTH {
                        return Err(SliceError::Malformed(
                            "PDF ObjStm object nesting depth exceeds safety limit",
                        ));
                    }
                    self.charge_token()?;
                    self.pos += 2;
                    stack.push(ContainerFrame::DictExpectKey);
                    continue;
                }
                _ => self.parse_scalar_value(b)?,
            }

            if complete_value(&mut stack) {
                return Ok(());
            }
        }
    }

    fn step_container_prefix(
        &mut self,
        stack: &mut Vec<ContainerFrame>,
    ) -> Result<PrefixStep, SliceError> {
        match stack.last() {
            Some(ContainerFrame::Array) if self.bytes.get(self.pos) == Some(&b']') => {
                self.charge_token()?;
                self.pos += 1;
                stack.pop();
                Ok(if complete_value(stack) {
                    PrefixStep::FinishedObject
                } else {
                    PrefixStep::Consumed
                })
            }
            Some(ContainerFrame::DictExpectKey) => {
                if self
                    .bytes
                    .get(self.pos..)
                    .is_some_and(|rest| rest.starts_with(b">>"))
                {
                    self.charge_token()?;
                    self.pos += 2;
                    stack.pop();
                    return Ok(if complete_value(stack) {
                        PrefixStep::FinishedObject
                    } else {
                        PrefixStep::Consumed
                    });
                }
                if self.bytes.get(self.pos) != Some(&b'/') {
                    return Err(SliceError::Malformed(
                        "PDF ObjStm dictionary is malformed or unclosed before next object offset",
                    ));
                }
                self.parse_name()?;
                if let Some(top) = stack.last_mut() {
                    *top = ContainerFrame::DictExpectVal;
                }
                Ok(PrefixStep::Consumed)
            }
            Some(ContainerFrame::Array | ContainerFrame::DictExpectVal) | None => {
                Ok(PrefixStep::ParseValue)
            }
        }
    }

    fn parse_scalar_value(&mut self, first: u8) -> Result<(), SliceError> {
        match first {
            b'(' => {
                self.charge_token()?;
                let Some(next) = skip_literal_string(self.bytes, self.pos) else {
                    return Err(SliceError::Malformed(
                        "PDF ObjStm contains an unclosed literal string crossing slice boundary",
                    ));
                };
                self.pos = next;
                Ok(())
            }
            b'<' => self.parse_hex_string(),
            b'/' => self.parse_name(),
            b'0'..=b'9' => self.parse_nonneg_number_or_ref(),
            b'+' | b'-' | b'.' => self.parse_signed_or_dot_number(),
            b'n' => self.consume_keyword(b"null"),
            b't' => self.consume_keyword(b"true"),
            b'f' => self.consume_keyword(b"false"),
            _ => Err(SliceError::Malformed(
                "PDF ObjStm object slice does not start with a valid direct object",
            )),
        }
    }

    fn parse_hex_string(&mut self) -> Result<(), SliceError> {
        self.charge_token()?;
        let len = self.bytes.len();
        let mut p = self.pos + 1;
        while p < len {
            let b = self.bytes[p];
            if b == b'>' {
                self.pos = p + 1;
                return Ok(());
            }
            if b.is_ascii_hexdigit() || is_pdf_ws(b) {
                p += 1;
            } else {
                return Err(SliceError::Malformed(
                    "PDF ObjStm contains an invalid hexadecimal string",
                ));
            }
        }
        Err(SliceError::Malformed(
            "PDF ObjStm contains an unclosed hexadecimal string crossing slice boundary",
        ))
    }

    fn parse_name(&mut self) -> Result<(), SliceError> {
        self.charge_token()?;
        let len = self.bytes.len();
        let mut p = self.pos + 1;
        while p < len {
            let b = self.bytes[p];
            if is_pdf_ws(b) || is_pdf_delim(b) {
                break;
            }
            if b == b'#' {
                if p + 2 < len
                    && self.bytes[p + 1].is_ascii_hexdigit()
                    && self.bytes[p + 2].is_ascii_hexdigit()
                {
                    p += 3;
                } else {
                    break;
                }
            } else {
                p += 1;
            }
        }
        self.pos = p;
        Ok(())
    }

    fn parse_nonneg_number_or_ref(&mut self) -> Result<(), SliceError> {
        self.charge_token()?;
        let start = self.pos;
        let end = scan_regular_token_end(self.bytes, start);
        let tok = &self.bytes[start..end];

        if let Some(first) = parse_nonneg_u64(tok) {
            self.pos = end;
            if u32::try_from(first).is_ok() {
                let gen_start = skip_ws_and_comments(self.bytes, end);
                let gen_end = scan_regular_token_end(self.bytes, gen_start);
                if let Some(gen_u64) = parse_nonneg_u64(&self.bytes[gen_start..gen_end])
                    && u16::try_from(gen_u64).is_ok()
                {
                    let r_start = skip_ws_and_comments(self.bytes, gen_end);
                    let r_end = scan_regular_token_end(self.bytes, r_start);
                    if &self.bytes[r_start..r_end] == b"R" {
                        self.charge_token()?;
                        self.charge_token()?;
                        self.pos = r_end;
                    }
                }
            }
            return Ok(());
        }

        if is_valid_pdf_real(tok) {
            self.pos = end;
            return Ok(());
        }
        Err(SliceError::Malformed(
            "PDF ObjStm contains an invalid numeric token",
        ))
    }

    fn parse_signed_or_dot_number(&mut self) -> Result<(), SliceError> {
        self.charge_token()?;
        let start = self.pos;
        let end = scan_regular_token_end(self.bytes, start);
        let tok = &self.bytes[start..end];
        if is_valid_signed_int(tok) || is_valid_pdf_real(tok) {
            self.pos = end;
            return Ok(());
        }
        Err(SliceError::Malformed(
            "PDF ObjStm contains an invalid signed or real numeric token",
        ))
    }

    fn consume_keyword(&mut self, expected: &[u8]) -> Result<(), SliceError> {
        self.charge_token()?;
        let end = scan_regular_token_end(self.bytes, self.pos);
        if &self.bytes[self.pos..end] == expected {
            self.pos = end;
            Ok(())
        } else {
            Err(SliceError::Malformed(
                "PDF ObjStm contains an invalid keyword token",
            ))
        }
    }

    fn scan_trailing_balanced(&mut self) -> Result<(), SliceError> {
        let len = self.bytes.len();
        let mut array_depth = 0usize;
        let mut dict_depth = 0usize;
        while self.pos < len {
            self.skip_ws();
            if self.pos >= len {
                break;
            }
            self.charge_token()?;
            match self.bytes[self.pos] {
                b'(' => {
                    let Some(next) = skip_literal_string(self.bytes, self.pos) else {
                        return Err(SliceError::Malformed(
                            "PDF ObjStm trailing slice has an unclosed literal string",
                        ));
                    };
                    self.pos = next;
                }
                b'<' if self.bytes.get(self.pos + 1) == Some(&b'<') => {
                    dict_depth += 1;
                    self.pos += 2;
                }
                b'<' => {
                    let Some(next) = skip_hex_string(self.bytes, self.pos) else {
                        return Err(SliceError::Malformed(
                            "PDF ObjStm trailing slice has an unclosed hexadecimal string",
                        ));
                    };
                    self.pos = next;
                }
                b'>' if self.bytes.get(self.pos + 1) == Some(&b'>') => {
                    dict_depth = dict_depth.checked_sub(1).ok_or(SliceError::Malformed(
                        "PDF ObjStm trailing slice has an unmatched >> delimiter",
                    ))?;
                    self.pos += 2;
                }
                b'[' => {
                    array_depth += 1;
                    self.pos += 1;
                }
                b']' => {
                    array_depth = array_depth.checked_sub(1).ok_or(SliceError::Malformed(
                        "PDF ObjStm trailing slice has an unmatched ] delimiter",
                    ))?;
                    self.pos += 1;
                }
                b'/' => {
                    self.pos = scan_regular_token_end(self.bytes, self.pos + 1);
                }
                b')' | b'>' | b'{' | b'}' => {
                    self.pos += 1;
                }
                _ => {
                    self.pos = scan_regular_token_end(self.bytes, self.pos);
                }
            }
        }
        if array_depth != 0 || dict_depth != 0 {
            return Err(SliceError::Malformed(
                "PDF ObjStm trailing slice has an unclosed delimiter crossing slice boundary",
            ));
        }
        Ok(())
    }
}

fn complete_value(stack: &mut [ContainerFrame]) -> bool {
    if stack.is_empty() {
        return true;
    }
    if let Some(top) = stack.last_mut()
        && *top == ContainerFrame::DictExpectVal
    {
        *top = ContainerFrame::DictExpectKey;
    }
    false
}

fn is_valid_signed_int(tok: &[u8]) -> bool {
    let digits = if matches!(tok.first(), Some(b'+' | b'-')) {
        &tok[1..]
    } else {
        tok
    };
    !digits.is_empty() && digits.len() <= 20 && digits.iter().all(u8::is_ascii_digit)
}

fn is_valid_pdf_real(tok: &[u8]) -> bool {
    let body = if matches!(tok.first(), Some(b'+' | b'-')) {
        &tok[1..]
    } else {
        tok
    };
    let Some(dot) = body.iter().position(|&b| b == b'.') else {
        return false;
    };
    let int_part = &body[..dot];
    let frac_part = &body[dot + 1..];
    if !int_part.iter().all(u8::is_ascii_digit) {
        return false;
    }
    if int_part.is_empty() {
        // Leading-dot form `.25` requires at least one leading digit after `.`.
        matches!(frac_part.first(), Some(b) if b.is_ascii_digit())
            && frac_part.iter().all(|&b| b.is_ascii_digit() || b == b'-')
    } else {
        // Mirror `lopdf::parser::real` accepting optional `-` inside fraction.
        frac_part.iter().all(|&b| b.is_ascii_digit() || b == b'-')
    }
}
