//! Bounded PDF `XRef` table and compressed `/Type /XRef` stream decoder
//! (spec #4755 / #4853).
//!
//! Feeds normal, free, and compressed `XRef` entries from both uncompressed
//! `xref` tables and PDF 1.5+ cross-reference streams into preflight so
//! duplicate offsets, offsets inside streams/strings, encrypted object overlaps,
//! and indirect stream `/Length` targets are verified uniformly before `lopdf`
//! loads the document.

use std::collections::HashMap;

use lopdf::{Dictionary, Object, Stream};

use super::MAX_PDF_LOAD_STREAM_BYTES;
use super::decompress::{ByteBudget, decompress_stream_bounded};
use super::preflight::{MAX_PDF_INDIRECT_OBJECTS, MAX_PDF_XREF_SECTIONS, preflight_limit};
use super::raw_lex::{
    decode_pdf_name, parse_nonneg_u64, scan_regular_token_end, skip_hex_string,
    skip_literal_string, skip_ws_and_comments,
};
use crate::convert_error::ConvertError;

/// Maximum nesting depth permitted inside a `/Type /XRef` stream dictionary.
const MAX_XREF_DICT_DEPTH: usize = 4;

/// Maximum tokens scanned while parsing one `/Type /XRef` stream dictionary.
const MAX_XREF_DICT_TOKENS: usize = 4_096;

/// Per-object `XRef` resolution status across all `XRef` sections in the file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum XrefIdStatus {
    /// Every `XRef` section that names this object ID maps it to the same
    /// uncompressed `(offset, generation)`.
    SingleNormal { offset: usize, generation: u16 },
    /// Object ID was marked free, compressed inside an `ObjStm`, or given
    /// conflicting normal offsets/generations across sections.
    NonNormalOrConflicting,
}

/// Collects `XRef` entries across uncompressed `xref` tables and decoded
/// `/Type /XRef` streams for uniform preflight verification.
#[derive(Default)]
pub(super) struct XrefCollector {
    pub(super) normal_entries: Vec<(u32, usize)>,
    pub(super) id_status: HashMap<u32, XrefIdStatus>,
    total_entries: usize,
}

impl XrefCollector {
    fn record_normal(
        &mut self,
        obj_id: u32,
        offset: usize,
        generation: u16,
    ) -> Result<(), ConvertError> {
        self.bump_total()?;
        self.normal_entries.push((obj_id, offset));
        match self.id_status.get_mut(&obj_id) {
            Some(status) => {
                if *status != (XrefIdStatus::SingleNormal { offset, generation }) {
                    *status = XrefIdStatus::NonNormalOrConflicting;
                }
            }
            None => {
                self.id_status
                    .insert(obj_id, XrefIdStatus::SingleNormal { offset, generation });
            }
        }
        self.check_distinct_limit()
    }

    fn record_non_normal(&mut self, obj_id: u32) -> Result<(), ConvertError> {
        self.bump_total()?;
        self.id_status
            .insert(obj_id, XrefIdStatus::NonNormalOrConflicting);
        self.check_distinct_limit()
    }

    fn bump_total(&mut self) -> Result<(), ConvertError> {
        self.total_entries += 1;
        let max_total = MAX_PDF_INDIRECT_OBJECTS.saturating_mul(MAX_PDF_XREF_SECTIONS);
        if self.total_entries > max_total {
            return Err(preflight_limit(format!(
                "PDF XRef entries exceeded {max_total} aggregate limit"
            )));
        }
        Ok(())
    }

    fn check_distinct_limit(&self) -> Result<(), ConvertError> {
        if self.id_status.len() > MAX_PDF_INDIRECT_OBJECTS {
            return Err(preflight_limit(format!(
                "PDF XRef entries exceeded {MAX_PDF_INDIRECT_OBJECTS} limit"
            )));
        }
        Ok(())
    }
}

/// Parses an uncompressed `xref` table immediately following the `xref`
/// keyword, recording active (`n`) and free (`f`) entries into `collector`.
pub(super) fn parse_xref_table_offsets(
    bytes: &[u8],
    mut pos: usize,
    collector: &mut XrefCollector,
) -> Result<usize, ConvertError> {
    let len = bytes.len();
    loop {
        pos = skip_ws_and_comments(bytes, pos);
        if pos >= len {
            return Ok(pos);
        }
        let tok_end = scan_regular_token_end(bytes, pos);
        let tok = &bytes[pos..tok_end];
        if tok == b"trailer" {
            return Ok(pos);
        }
        let Some(first_id_u64) = parse_nonneg_u64(tok) else {
            return Ok(pos);
        };
        let pos_after_first = skip_ws_and_comments(bytes, tok_end);
        let count_end = scan_regular_token_end(bytes, pos_after_first);
        let Some(count_u64) = parse_nonneg_u64(&bytes[pos_after_first..count_end]) else {
            return Ok(pos);
        };
        let Ok(first_id) = u32::try_from(first_id_u64) else {
            return Err(preflight_limit(
                "PDF XRef subsection object ID overflows u32".to_owned(),
            ));
        };
        let Ok(count) = usize::try_from(count_u64) else {
            return Err(preflight_limit(
                "PDF XRef subsection count overflows usize".to_owned(),
            ));
        };
        if count > MAX_PDF_INDIRECT_OBJECTS {
            return Err(preflight_limit(format!(
                "PDF XRef subsection count ({count}) exceeds {MAX_PDF_INDIRECT_OBJECTS} limit"
            )));
        }
        pos = count_end;

        for idx in 0..count {
            pos = skip_ws_and_comments(bytes, pos);
            if pos >= len {
                return Ok(pos);
            }
            let off_end = scan_regular_token_end(bytes, pos);
            let Some(offset_u64) = parse_nonneg_u64(&bytes[pos..off_end]) else {
                return Ok(pos);
            };
            let gen_start = skip_ws_and_comments(bytes, off_end);
            let gen_end = scan_regular_token_end(bytes, gen_start);
            let Some(gen_u64) = parse_nonneg_u64(&bytes[gen_start..gen_end]) else {
                return Ok(pos);
            };
            let flag_start = skip_ws_and_comments(bytes, gen_end);
            let flag_end = scan_regular_token_end(bytes, flag_start);
            let flag = &bytes[flag_start..flag_end];
            if flag != b"n" && flag != b"f" {
                return Ok(pos);
            }
            pos = flag_end;

            if let Ok(idx_u32) = u32::try_from(idx)
                && let Some(obj_id) = first_id.checked_add(idx_u32)
            {
                if flag == b"n" {
                    let Ok(offset) = usize::try_from(offset_u64) else {
                        return Err(preflight_limit(
                            "PDF XRef entry offset overflows usize".to_owned(),
                        ));
                    };
                    let Ok(generation) = u16::try_from(gen_u64) else {
                        return Err(preflight_limit(
                            "PDF XRef entry generation overflows u16".to_owned(),
                        ));
                    };
                    collector.record_normal(obj_id, offset, generation)?;
                } else {
                    collector.record_non_normal(obj_id)?;
                }
            }
        }
    }
}

/// Decodes a compressed `/Type /XRef` stream's dictionary and binary entry
/// table into `collector` using bounded stage-charging decompression.
///
/// Returns:
/// - `Ok(true)` when the `/Type /XRef` stream was fully parsed and recorded.
/// - `Ok(false)` when the stream dictionary or compressed payload is malformed
///   (non-limit corruption); callers treat this as an unvalidated `XRef` stream.
/// - `Err(LimitExceeded)` when decompression or entry counts exceed safety caps.
pub(super) fn decode_xref_stream_into(
    dict_bytes: &[u8],
    raw_payload: &[u8],
    budget: &mut dyn ByteBudget,
    collector: &mut XrefCollector,
) -> Result<bool, ConvertError> {
    let Some(dict) = parse_xref_dict(dict_bytes) else {
        return Ok(false);
    };
    if !dict.has_type(b"XRef") {
        return Ok(false);
    }

    let stream = Stream::new(dict, raw_payload.to_vec());
    let Ok(plain) = decompress_stream_bounded(&stream, budget, MAX_PDF_LOAD_STREAM_BYTES)? else {
        return Ok(false);
    };

    decode_xref_binary(&stream.dict, &plain, collector)
}

fn decode_xref_binary(
    dict: &Dictionary,
    plain: &[u8],
    collector: &mut XrefCollector,
) -> Result<bool, ConvertError> {
    let Ok(size) = dict.get(b"Size").and_then(Object::as_i64) else {
        return Ok(false);
    };
    let Some(widths) = dict.get(b"W").ok().and_then(parse_int_array) else {
        return Ok(false);
    };
    if widths.len() < 3
        || widths[0] < 0
        || widths[1] < 0
        || widths[2] < 0
        || widths[0] > 8
        || widths[1] > 8
        || widths[2] > 8
    {
        return Ok(false);
    }
    let w0 = usize::try_from(widths[0]).unwrap_or(0);
    let w1 = usize::try_from(widths[1]).unwrap_or(0);
    let w2 = usize::try_from(widths[2]).unwrap_or(0);
    let entry_width = w0 + w1 + w2;
    if entry_width == 0 {
        return Ok(false);
    }

    let index = dict
        .get(b"Index")
        .ok()
        .and_then(parse_int_array)
        .unwrap_or_else(|| vec![0, size]);
    let mut total_entries = 0usize;
    for section in index.as_chunks::<2>().0 {
        let Ok(count) = usize::try_from(section[1]) else {
            return Ok(false);
        };
        let Some(next_total) = total_entries.checked_add(count) else {
            return Ok(false);
        };
        total_entries = next_total;
    }
    // Mirror `lopdf::parser_aux::decode_xref_stream_with_limit`'s width guard.
    if total_entries > plain.len() / entry_width.max(3) {
        return Ok(false);
    }

    let mut pos = 0usize;
    for section in index.as_chunks::<2>().0 {
        let start = section[0];
        let count = section[1];
        for j in 0..count {
            let entry_type = if w0 == 0 {
                1
            } else {
                let Some(val) = read_be_u64(plain, &mut pos, w0) else {
                    return Ok(false);
                };
                val
            };
            let Some(field2) = read_be_u64(plain, &mut pos, w1) else {
                return Ok(false);
            };
            let Some(field3) = read_be_u64(plain, &mut pos, w2) else {
                return Ok(false);
            };

            let Some(obj_id) = start.checked_add(j).and_then(|id| u32::try_from(id).ok()) else {
                continue;
            };
            match entry_type {
                0 | 2 => collector.record_non_normal(obj_id)?,
                1 => {
                    let Ok(offset) = usize::try_from(field2) else {
                        return Err(preflight_limit(
                            "PDF XRef stream entry offset overflows usize".to_owned(),
                        ));
                    };
                    let generation = u16::try_from(field3 & 0xFFFF).unwrap_or(0);
                    collector.record_normal(obj_id, offset, generation)?;
                }
                _ => {}
            }
        }
    }

    Ok(true)
}

fn read_be_u64(bytes: &[u8], pos: &mut usize, width: usize) -> Option<u64> {
    let slice = bytes.get(*pos..pos.checked_add(width)?)?;
    *pos += width;
    let mut value = 0u64;
    for &b in slice {
        value = (value << 8) | u64::from(b);
    }
    Some(value)
}

fn parse_int_array(obj: &Object) -> Option<Vec<i64>> {
    let arr = obj.as_array().ok()?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        out.push(item.as_i64().ok()?);
    }
    Some(out)
}

/// Bounded parser for direct `/Type /XRef` stream dictionaries.
///
/// Extracts only direct PDF primitives (`Dictionary`, `Array`, `Name`,
/// `Integer`, `Reference`, `Null`) needed to validate `/Type /XRef`, `/Size`,
/// `/W`, `/Index`, `/Filter`, and `/DecodeParms`.
fn parse_xref_dict(bytes: &[u8]) -> Option<Dictionary> {
    let mut parser = XrefDictParser {
        bytes,
        pos: 0,
        tokens: 0,
    };
    parser.skip_ws();
    match parser.parse_dict(1)? {
        Object::Dictionary(dict) => Some(dict),
        _ => None,
    }
}

struct XrefDictParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    tokens: usize,
}

impl XrefDictParser<'_> {
    fn skip_ws(&mut self) {
        self.pos = skip_ws_and_comments(self.bytes, self.pos);
    }

    fn charge_token(&mut self) -> Option<()> {
        self.tokens += 1;
        (self.tokens <= MAX_XREF_DICT_TOKENS).then_some(())
    }

    fn parse_dict(&mut self, depth: usize) -> Option<Object> {
        if depth > MAX_XREF_DICT_DEPTH {
            return None;
        }
        self.charge_token()?;
        if !self.bytes.get(self.pos..)?.starts_with(b"<<") {
            return None;
        }
        self.pos += 2;
        let mut dict = Dictionary::new();
        loop {
            self.skip_ws();
            if self.pos >= self.bytes.len() {
                return None;
            }
            if self.bytes[self.pos..].starts_with(b">>") {
                self.pos += 2;
                return Some(Object::Dictionary(dict));
            }
            if self.bytes[self.pos] != b'/' {
                return None;
            }
            let key = self.parse_name_bytes()?;
            let val = self.parse_value(depth)?;
            dict.set(key, val);
        }
    }

    fn parse_array(&mut self, depth: usize) -> Option<Object> {
        if depth > MAX_XREF_DICT_DEPTH {
            return None;
        }
        self.charge_token()?;
        if self.bytes.get(self.pos) != Some(&b'[') {
            return None;
        }
        self.pos += 1;
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            if self.pos >= self.bytes.len() {
                return None;
            }
            if self.bytes[self.pos] == b']' {
                self.pos += 1;
                return Some(Object::Array(items));
            }
            items.push(self.parse_value(depth)?);
        }
    }

    fn parse_value(&mut self, depth: usize) -> Option<Object> {
        self.skip_ws();
        let &b = self.bytes.get(self.pos)?;
        match b {
            b'<' if self.bytes.get(self.pos + 1) == Some(&b'<') => self.parse_dict(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'/' => Some(Object::Name(self.parse_name_bytes()?)),
            b'(' => {
                self.charge_token()?;
                self.pos = skip_literal_string(self.bytes, self.pos)?;
                Some(Object::Null)
            }
            b'<' => {
                self.charge_token()?;
                self.pos = skip_hex_string(self.bytes, self.pos)?;
                Some(Object::Null)
            }
            b'>' | b']' | b')' | b'{' | b'}' => None,
            _ => self.parse_scalar_or_ref(),
        }
    }

    fn parse_name_bytes(&mut self) -> Option<Vec<u8>> {
        self.charge_token()?;
        let start = self.pos + 1;
        let end = scan_regular_token_end(self.bytes, start);
        self.pos = end;
        Some(decode_pdf_name(&self.bytes[start..end]).into_owned())
    }

    fn parse_scalar_or_ref(&mut self) -> Option<Object> {
        self.charge_token()?;
        let start = self.pos;
        let end = scan_regular_token_end(self.bytes, start);
        if end == start {
            return None;
        }
        let tok = &self.bytes[start..end];
        self.pos = end;

        if let Some(first) = parse_signed_i64(tok) {
            // Look ahead for `N G R` indirect reference.
            let saved = self.pos;
            self.skip_ws();
            let gen_start = self.pos;
            let gen_end = scan_regular_token_end(self.bytes, gen_start);
            if let Some(gen_u64) = parse_nonneg_u64(&self.bytes[gen_start..gen_end]) {
                let r_start = skip_ws_and_comments(self.bytes, gen_end);
                let r_end = scan_regular_token_end(self.bytes, r_start);
                if &self.bytes[r_start..r_end] == b"R"
                    && let (Ok(o), Ok(g)) = (u32::try_from(first), u16::try_from(gen_u64))
                {
                    self.pos = r_end;
                    return Some(Object::Reference((o, g)));
                }
            }
            self.pos = saved;
            return Some(Object::Integer(first));
        }

        match tok {
            b"true" => Some(Object::Boolean(true)),
            b"false" => Some(Object::Boolean(false)),
            _ => Some(Object::Null),
        }
    }
}

fn parse_signed_i64(token: &[u8]) -> Option<i64> {
    if token.is_empty() || token.len() > 21 {
        return None;
    }
    let digits = if matches!(token[0], b'-' | b'+') {
        &token[1..]
    } else {
        token
    };
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(token).ok()?.parse::<i64>().ok()
}
