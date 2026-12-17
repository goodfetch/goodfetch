//! Forward-only bounded PDF `/ToUnicode` CMap parser and incremental decoder
//! (spec #4755 / #4853).
//!
//! Replaces `lopdf::ToUnicodeCMap` on the extraction path to eliminate:
//! - 4.29B-iteration `bfrange` array CPU hangs (`<00000000> <FFFFFFFF> [<0041>]`)
//! - 40 MiB/font unused `reverse_map` allocations
//! - Quadratic linear `codespace_ranges` scans
//! - Unbounded 1-byte -> 256-code-unit UTF-16/UTF-8 amplification before budget checks

use std::collections::HashMap;

use goodfetch_protocol::convert::ConvertInvalidReason;

use crate::convert_error::ConvertError;

/// Maximum decompressed `/ToUnicode` CMap stream size (1 MiB).
pub(super) const MAX_PDF_CMAP_BYTES: usize = 1024 * 1024;

/// Maximum number of `codespace_ranges` entries accepted in one CMap.
const MAX_CMAP_CODESPACE_RANGES: usize = 256;

/// Maximum total `bfchar` + `bfrange` mappings accepted in one CMap.
const MAX_CMAP_MAPPINGS: usize = 65_536;

/// Maximum UTF-16 code units permitted for a single CMap target mapping.
const MAX_CMAP_UTF16_UNITS_PER_MAPPING: usize = 64;

#[derive(Clone, Copy, Debug)]
struct CodespaceRange {
    low: [u8; 4],
    high: [u8; 4],
}

impl CodespaceRange {
    fn matches(&self, bytes: &[u8]) -> bool {
        bytes
            .iter()
            .enumerate()
            .all(|(i, &b)| b >= self.low[i] && b <= self.high[i])
    }
}

#[derive(Clone, Debug)]
struct BfRange {
    start: u32,
    end: u32,
    /// All UTF-16 code units of the starting target (1..=64 units).
    /// For code `c` in `start..=end`, the final unit is incremented by `(c - start)`.
    dst_units: Vec<u16>,
}

/// Compact, decode-only `/ToUnicode` CMap partitioned by code byte length (`1..=4`).
#[derive(Clone, Debug, Default)]
pub(super) struct PdfToUnicodeCMap {
    /// Codespace ranges partitioned by byte length (`index = len - 1`, `len in 1..=4`).
    codespaces: [Vec<CodespaceRange>; 4],
    /// Direct single-code mappings (`bfchar` and array-form `bfrange`), by byte length.
    bfchars: [HashMap<u32, String>; 4],
    /// Compact incrementing range mappings (`bfrange`), sorted by `start`, by byte length.
    bfranges: [Vec<BfRange>; 4],
    has_codespaces: bool,
}

impl PdfToUnicodeCMap {
    /// Parses a decompressed `/ToUnicode` CMap byte slice with strict caps.
    ///
    /// # Errors
    ///
    /// Returns [`ConvertError::Invalid`] with [`ConvertInvalidReason::LimitExceeded`]
    /// if the CMap exceeds codespace, mapping-count, or UTF-16 target-length caps.
    pub(super) fn parse(bytes: &[u8]) -> Result<Self, ConvertError> {
        let mut cmap = Self::default();
        let mut codespace_count = 0usize;
        let mut mapping_count = 0usize;

        let mut cursor = CMapCursor::new(bytes);
        while let Some(tok) = cursor.next_token() {
            match tok {
                CMapToken::Keyword(b"begincodespacerange") => {
                    while let Some(next) = cursor.next_token() {
                        match next {
                            CMapToken::Keyword(b"endcodespacerange") => break,
                            CMapToken::Hex(lo_hex) => {
                                let Some(CMapToken::Hex(hi_hex)) = cursor.next_token() else {
                                    break;
                                };
                                let Some((lo_bytes, lo_len)) = decode_code_hex(lo_hex) else {
                                    continue;
                                };
                                let Some((hi_bytes, hi_len)) = decode_code_hex(hi_hex) else {
                                    continue;
                                };
                                if lo_len != hi_len || lo_len == 0 || lo_len > 4 {
                                    continue;
                                }
                                codespace_count += 1;
                                if codespace_count > MAX_CMAP_CODESPACE_RANGES {
                                    return Err(cmap_limit_error(format!(
                                        "PDF ToUnicode CMap exceeded {MAX_CMAP_CODESPACE_RANGES} codespace ranges"
                                    )));
                                }
                                cmap.codespaces[lo_len - 1].push(CodespaceRange {
                                    low: lo_bytes,
                                    high: hi_bytes,
                                });
                                cmap.has_codespaces = true;
                            }
                            _ => {}
                        }
                    }
                }
                CMapToken::Keyword(b"beginbfchar") => {
                    while let Some(next) = cursor.next_token() {
                        match next {
                            CMapToken::Keyword(b"endbfchar") => break,
                            CMapToken::Hex(src_hex) => {
                                let Some(CMapToken::Hex(dst_hex)) = cursor.next_token() else {
                                    break;
                                };
                                let Some((code, code_len)) = decode_code_u32(src_hex) else {
                                    continue;
                                };
                                let units = decode_utf16_target(dst_hex)?;
                                if units.is_empty() {
                                    continue;
                                }
                                mapping_count += 1;
                                if mapping_count > MAX_CMAP_MAPPINGS {
                                    return Err(cmap_limit_error(format!(
                                        "PDF ToUnicode CMap exceeded {MAX_CMAP_MAPPINGS} mappings"
                                    )));
                                }
                                cmap.bfchars[code_len - 1]
                                    .insert(code, decode_utf16_slice_to_string(&units));
                            }
                            _ => {}
                        }
                    }
                }
                CMapToken::Keyword(b"beginbfrange") => {
                    while let Some(next) = cursor.next_token() {
                        match next {
                            CMapToken::Keyword(b"endbfrange") => break,
                            CMapToken::Hex(start_hex) => {
                                let Some(CMapToken::Hex(end_hex)) = cursor.next_token() else {
                                    break;
                                };
                                let Some((start_code, start_len)) = decode_code_u32(start_hex)
                                else {
                                    continue;
                                };
                                let Some((end_code, end_len)) = decode_code_u32(end_hex) else {
                                    continue;
                                };
                                if start_len != end_len || start_code > end_code {
                                    // Consume target token/array to stay in sync.
                                    skip_bfrange_target(&mut cursor);
                                    continue;
                                }
                                match cursor.next_token() {
                                    Some(CMapToken::Hex(dst_hex)) => {
                                        let units = decode_utf16_target(dst_hex)?;
                                        if units.is_empty() {
                                            continue;
                                        }
                                        mapping_count += 1;
                                        if mapping_count > MAX_CMAP_MAPPINGS {
                                            return Err(cmap_limit_error(format!(
                                                "PDF ToUnicode CMap exceeded {MAX_CMAP_MAPPINGS} mappings"
                                            )));
                                        }
                                        cmap.bfranges[start_len - 1].push(BfRange {
                                            start: start_code,
                                            end: end_code,
                                            dst_units: units,
                                        });
                                    }
                                    Some(CMapToken::ArrayStart) => {
                                        // Clamp iteration strictly to the array's actual
                                        // elements and `start..=end` (never looping past
                                        // `arr.len()` on `<00000000> <FFFFFFFF> [...]`).
                                        let span_minus_one = end_code - start_code;
                                        let mut idx = 0u32;
                                        let mut reached_end = false;
                                        while let Some(elem) = cursor.next_token() {
                                            match elem {
                                                CMapToken::ArrayEnd => break,
                                                CMapToken::Hex(dst_hex) => {
                                                    if reached_end {
                                                        continue;
                                                    }
                                                    let units = decode_utf16_target(dst_hex)?;
                                                    if !units.is_empty() {
                                                        mapping_count += 1;
                                                        if mapping_count > MAX_CMAP_MAPPINGS {
                                                            return Err(cmap_limit_error(format!(
                                                                "PDF ToUnicode CMap exceeded {MAX_CMAP_MAPPINGS} mappings"
                                                            )));
                                                        }
                                                        if let Some(code) =
                                                            start_code.checked_add(idx)
                                                        {
                                                            cmap.bfchars[start_len - 1].insert(
                                                                code,
                                                                decode_utf16_slice_to_string(
                                                                    &units,
                                                                ),
                                                            );
                                                        }
                                                    }
                                                    if idx == span_minus_one {
                                                        reached_end = true;
                                                    } else {
                                                        idx += 1;
                                                    }
                                                }
                                                CMapToken::Keyword(b"endbfrange") => break,
                                                _ => {}
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }

        for ranges in &mut cmap.bfranges {
            ranges.sort_by_key(|r| (r.start, r.end));
        }

        Ok(cmap)
    }

    /// Incrementally decodes `bytes` directly into `out`, returning
    /// `LimitExceeded` immediately if `out.len()` would exceed `max_bytes`.
    pub(super) fn decode_bounded(
        &self,
        bytes: &[u8],
        out: &mut String,
        max_bytes: usize,
    ) -> Result<(), ConvertError> {
        let mut pos = 0usize;
        let len = bytes.len();

        while pos < len {
            let remaining = len - pos;
            let matched_len = if self.has_codespaces {
                self.match_codespace_len(&bytes[pos..])
            } else {
                self.match_mapping_len(&bytes[pos..])
            };

            let code_len = matched_len.unwrap_or(1).min(remaining);
            let code = bytes_to_u32(&bytes[pos..pos + code_len]);
            pos += code_len;

            if let Some(mapped) = self.bfchars[code_len - 1].get(&code) {
                push_str_bounded(out, mapped, max_bytes)?;
                continue;
            }

            if let Some(range) = lookup_bfrange(&self.bfranges[code_len - 1], code) {
                let offset = code - range.start;
                push_bfrange_units_bounded(out, &range.dst_units, offset, max_bytes)?;
                continue;
            }

            push_char_bounded(out, '\u{FFFD}', max_bytes)?;
        }

        Ok(())
    }

    fn match_codespace_len(&self, slice: &[u8]) -> Option<usize> {
        let max_len = slice.len().min(4);
        for len in 1..=max_len {
            let prefix = &slice[..len];
            if self.codespaces[len - 1].iter().any(|r| r.matches(prefix)) {
                return Some(len);
            }
        }
        None
    }

    fn match_mapping_len(&self, slice: &[u8]) -> Option<usize> {
        let max_len = slice.len().min(4);
        for len in 1..=max_len {
            let code = bytes_to_u32(&slice[..len]);
            if self.bfchars[len - 1].contains_key(&code)
                || lookup_bfrange(&self.bfranges[len - 1], code).is_some()
            {
                return Some(len);
            }
        }
        None
    }
}

fn lookup_bfrange(ranges: &[BfRange], code: u32) -> Option<&BfRange> {
    if ranges.is_empty() {
        return None;
    }
    let idx = ranges.partition_point(|r| r.start <= code);
    // Walk backwards slightly in case earlier overlapping ranges exist, bounded
    // to the local neighborhood.
    let mut i = idx;
    while i > 0 {
        i -= 1;
        let candidate = &ranges[i];
        if code >= candidate.start && code <= candidate.end {
            return Some(candidate);
        }
        if candidate.end < code {
            break;
        }
    }
    None
}

fn push_bfrange_units_bounded(
    out: &mut String,
    base_units: &[u16],
    offset: u32,
    max_bytes: usize,
) -> Result<(), ConvertError> {
    let Some((&last, prefix)) = base_units.split_last() else {
        return Ok(());
    };
    let delta = u16::try_from(offset & 0xFFFF).unwrap_or(0);
    let bumped_last = last.wrapping_add(delta);
    let iter = prefix.iter().copied().chain(std::iter::once(bumped_last));
    for decoded in char::decode_utf16(iter) {
        let ch = decoded.unwrap_or('\u{FFFD}');
        push_char_bounded(out, ch, max_bytes)?;
    }
    Ok(())
}

fn push_str_bounded(out: &mut String, s: &str, max_bytes: usize) -> Result<(), ConvertError> {
    if out.len().saturating_add(s.len()) > max_bytes {
        return Err(text_limit_error());
    }
    out.push_str(s);
    Ok(())
}

fn push_char_bounded(out: &mut String, ch: char, max_bytes: usize) -> Result<(), ConvertError> {
    if out.len().saturating_add(ch.len_utf8()) > max_bytes {
        return Err(text_limit_error());
    }
    out.push(ch);
    Ok(())
}

fn decode_utf16_slice_to_string(units: &[u16]) -> String {
    char::decode_utf16(units.iter().copied())
        .map(|res| res.unwrap_or('\u{FFFD}'))
        .collect()
}

fn decode_utf16_target(hex: &[u8]) -> Result<Vec<u16>, ConvertError> {
    let mut raw_bytes = Vec::new();
    let mut high_nibble: Option<u8> = None;

    for &b in hex {
        if b.is_ascii_whitespace() {
            continue;
        }
        let Some(nib) = hex_nibble(b) else {
            return Ok(Vec::new());
        };
        if let Some(hi) = high_nibble.take() {
            raw_bytes.push((hi << 4) | nib);
            if raw_bytes.len() > MAX_CMAP_UTF16_UNITS_PER_MAPPING * 2 {
                return Err(cmap_limit_error(format!(
                    "PDF ToUnicode CMap target exceeded {MAX_CMAP_UTF16_UNITS_PER_MAPPING} UTF-16 code units"
                )));
            }
        } else {
            high_nibble = Some(nib);
        }
    }
    if let Some(hi) = high_nibble {
        raw_bytes.push(hi << 4);
    }

    if raw_bytes.is_empty() {
        return Ok(Vec::new());
    }
    if raw_bytes.len() == 1 {
        return Ok(vec![u16::from(raw_bytes[0])]);
    }
    if raw_bytes.len() % 2 == 1 {
        raw_bytes.push(0);
    }
    let units: Vec<u16> = raw_bytes
        .chunks_exact(2)
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
        .collect();
    if units.len() > MAX_CMAP_UTF16_UNITS_PER_MAPPING {
        return Err(cmap_limit_error(format!(
            "PDF ToUnicode CMap target exceeded {MAX_CMAP_UTF16_UNITS_PER_MAPPING} UTF-16 code units"
        )));
    }
    Ok(units)
}

fn decode_code_hex(hex: &[u8]) -> Option<([u8; 4], usize)> {
    let mut out = [0u8; 4];
    let mut count = 0usize;
    let mut high_nibble: Option<u8> = None;

    for &b in hex {
        if b.is_ascii_whitespace() {
            continue;
        }
        let nib = hex_nibble(b)?;
        if let Some(hi) = high_nibble.take() {
            if count >= 4 {
                return None;
            }
            out[count] = (hi << 4) | nib;
            count += 1;
        } else {
            high_nibble = Some(nib);
        }
    }
    if let Some(hi) = high_nibble {
        if count >= 4 {
            return None;
        }
        out[count] = hi << 4;
        count += 1;
    }
    (count > 0).then_some((out, count))
}

fn decode_code_u32(hex: &[u8]) -> Option<(u32, usize)> {
    let (bytes, len) = decode_code_hex(hex)?;
    Some((bytes_to_u32(&bytes[..len]), len))
}

fn bytes_to_u32(slice: &[u8]) -> u32 {
    let mut acc = 0u32;
    for &b in slice {
        acc = (acc << 8) | u32::from(b);
    }
    acc
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn skip_bfrange_target(cursor: &mut CMapCursor<'_>) {
    match cursor.next_token() {
        Some(CMapToken::ArrayStart) => {
            while let Some(tok) = cursor.next_token() {
                if matches!(tok, CMapToken::ArrayEnd | CMapToken::Keyword(b"endbfrange")) {
                    break;
                }
            }
        }
        _ => {}
    }
}

enum CMapToken<'a> {
    Hex(&'a [u8]),
    ArrayStart,
    ArrayEnd,
    Keyword(&'a [u8]),
}

struct CMapCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> CMapCursor<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn next_token(&mut self) -> Option<CMapToken<'a>> {
        let len = self.bytes.len();
        loop {
            while self.pos < len && is_ws(self.bytes[self.pos]) {
                self.pos += 1;
            }
            if self.pos >= len {
                return None;
            }
            let b = self.bytes[self.pos];
            if b == b'%' {
                self.pos += 1;
                while self.pos < len
                    && self.bytes[self.pos] != b'\n'
                    && self.bytes[self.pos] != b'\r'
                {
                    self.pos += 1;
                }
                continue;
            }
            if b == b'<' {
                if self.pos + 1 < len && self.bytes[self.pos + 1] == b'<' {
                    self.pos += 2;
                    continue;
                }
                let start = self.pos + 1;
                self.pos = start;
                while self.pos < len && self.bytes[self.pos] != b'>' {
                    self.pos += 1;
                }
                let slice = &self.bytes[start..self.pos];
                if self.pos < len {
                    self.pos += 1;
                }
                return Some(CMapToken::Hex(slice));
            }
            if b == b'>' {
                if self.pos + 1 < len && self.bytes[self.pos + 1] == b'>' {
                    self.pos += 2;
                } else {
                    self.pos += 1;
                }
                continue;
            }
            if b == b'[' {
                self.pos += 1;
                return Some(CMapToken::ArrayStart);
            }
            if b == b']' {
                self.pos += 1;
                return Some(CMapToken::ArrayEnd);
            }
            if b == b'(' {
                self.pos += 1;
                let mut depth = 1usize;
                while self.pos < len && depth > 0 {
                    match self.bytes[self.pos] {
                        b'\\' => self.pos = (self.pos + 2).min(len),
                        b'(' => {
                            depth += 1;
                            self.pos += 1;
                        }
                        b')' => {
                            depth -= 1;
                            self.pos += 1;
                        }
                        _ => self.pos += 1,
                    }
                }
                continue;
            }
            if b == b'/' {
                self.pos += 1;
                while self.pos < len
                    && !is_ws(self.bytes[self.pos])
                    && !is_delim(self.bytes[self.pos])
                {
                    self.pos += 1;
                }
                continue;
            }
            let start = self.pos;
            while self.pos < len && !is_ws(self.bytes[self.pos]) && !is_delim(self.bytes[self.pos])
            {
                self.pos += 1;
            }
            return Some(CMapToken::Keyword(&self.bytes[start..self.pos]));
        }
    }
}

fn is_ws(b: u8) -> bool {
    matches!(b, 0x00 | b'\t' | b'\n' | 0x0C | b'\r' | b' ')
}

fn is_delim(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

fn cmap_limit_error(detail: String) -> ConvertError {
    ConvertError::Invalid {
        reason: ConvertInvalidReason::LimitExceeded,
        detail,
        fix: "Supply a PDF with a smaller or simpler font ToUnicode CMap.".to_owned(),
    }
}

fn text_limit_error() -> ConvertError {
    ConvertError::Invalid {
        reason: ConvertInvalidReason::LimitExceeded,
        detail: format!(
            "PDF extracted text exceeded {} bytes",
            super::MAX_PDF_OUTPUT_BYTES
        ),
        fix: "Supply a smaller PDF within the extracted text budget.".to_owned(),
    }
}
