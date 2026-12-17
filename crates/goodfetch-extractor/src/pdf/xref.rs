//! Bounded PDF `XRef` table and compressed `/Type /XRef` stream decoder
//! (spec #4755 / #4853).
//!
//! Feeds normal, free, and compressed `XRef` entries from both uncompressed
//! `xref` tables and PDF 1.5+ cross-reference streams into preflight so
//! duplicate offsets, offsets inside streams/strings, encrypted object overlaps,
//! and indirect stream `/Length` targets are verified uniformly before `lopdf`
//! loads the document.

use std::collections::{HashMap, HashSet, VecDeque};

use lopdf::{Dictionary, Object, Stream};

use super::MAX_PDF_DECOMPRESSED_BYTES;
use super::MAX_PDF_LOAD_STREAM_BYTES;
use super::decompress::{ByteBudget, decompress_stream_bounded};
use super::preflight::{MAX_PDF_INDIRECT_OBJECTS, MAX_PDF_XREF_SECTIONS, preflight_limit};
use super::raw_lex::{
    ByteInterval, decode_pdf_name, is_pdf_delim, is_pdf_ws, offset_inside_any_interval,
    parse_indirect_object_header, parse_nonneg_u64, scan_regular_token_end, skip_hex_string,
    skip_literal_string, skip_stream_eol, skip_ws_and_comments, starts_indirect_object_header,
};
use crate::convert_error::ConvertError;

/// Maximum nesting depth permitted inside an `XRef` stream or trailer dictionary.
const MAX_XREF_DICT_DEPTH: usize = 16;

/// Maximum tokens scanned while parsing one `XRef` stream or trailer dictionary.
const MAX_XREF_DICT_TOKENS: usize = 4_096;

/// Recovery window radius matching `lopdf::Reader::correct_xref_offset` (±64 B).
const XREF_RECOVERY_WINDOW: usize = 64;

/// Maximum raw `trailer` occurrences scanned backwards when no `startxref` is present.
const MAX_RAW_TRAILER_SCANS: usize = 64;

/// Trailer/XRef-stream metadata extracted from a validated dictionary.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct DecodedXrefMeta {
    pub(super) has_encrypt: bool,
    pub(super) prev: Option<usize>,
    pub(super) xrefstm: Option<usize>,
}

/// Sorted, disjoint raw-byte intervals skipped by the linear preflight scanner.
pub(super) struct HiddenIntervals<'a> {
    pub(super) streams: &'a [ByteInterval],
    pub(super) strings: &'a [ByteInterval],
    pub(super) comments: &'a [ByteInterval],
}

impl HiddenIntervals<'_> {
    pub(super) fn contains(&self, offset: usize) -> Option<&'static str> {
        if offset_inside_any_interval(offset, self.streams) {
            Some("stream payload")
        } else if offset_inside_any_interval(offset, self.strings) {
            Some("string literal")
        } else if offset_inside_any_interval(offset, self.comments) {
            Some("comment")
        } else {
            None
        }
    }
}

/// Result of directly walking the `startxref` -> `/Prev` -> `/XRefStm` chain.
pub(super) struct XrefChainOutcome {
    pub(super) trailer_encrypted: bool,
    pub(super) visited_targets: Vec<usize>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ObjRange {
    pub(super) start: usize,
    pub(super) end: usize,
}

pub(super) struct XRefDecompressBudget {
    remaining: usize,
}

impl XRefDecompressBudget {
    pub(super) const fn new() -> Self {
        Self {
            remaining: MAX_PDF_DECOMPRESSED_BYTES,
        }
    }
}

impl ByteBudget for XRefDecompressBudget {
    fn remaining(&self) -> usize {
        self.remaining
    }

    fn charge(&mut self, bytes: usize) -> Result<(), ConvertError> {
        if bytes > self.remaining {
            return Err(preflight_limit(format!(
                "PDF XRef stream decompression exceeded {MAX_PDF_DECOMPRESSED_BYTES} bytes"
            )));
        }
        self.remaining -= bytes;
        Ok(())
    }
}

pub(super) fn xref_overlaps_obj_ranges(sorted_offsets: &[usize], obj_ranges: &[ObjRange]) -> bool {
    for range in obj_ranges {
        let idx = sorted_offsets.partition_point(|&offset| offset <= range.start);
        if let Some(&next_offset) = sorted_offsets.get(idx)
            && next_offset < range.end
        {
            return true;
        }
    }
    false
}

/// Deduplicates `entries`' offsets and resolves `skip_ws_and_comments` for each
/// in one `O(slice.len() + E log E)` reverse pass.
pub(super) fn canonicalize_xref_offsets(
    slice: &[u8],
    entries: &[(u32, usize)],
) -> (Vec<usize>, Vec<usize>) {
    let mut unique: Vec<usize> = entries.iter().map(|&(_, offset)| offset).collect();
    unique.sort_unstable();
    unique.dedup();
    let len = slice.len();
    let mut out = unique.clone();
    let mut idx = unique.partition_point(|&offset| offset < len);
    if idx == 0 {
        return (unique, out);
    }
    let (mut canonical, mut eol_canonical) = (len, len);
    for p in (0..len).rev() {
        match slice[p] {
            b'\n' | b'\r' => eol_canonical = canonical,
            b'%' => canonical = eol_canonical,
            b if !is_pdf_ws(b) => canonical = p,
            _ => {}
        }
        if unique[idx - 1] == p {
            idx -= 1;
            out[idx] = canonical;
            if idx == 0 {
                break;
            }
        }
    }
    (unique, out)
}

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

        // Match `lopdf::parser::xref`'s `many0(xref_entry)`: consume every
        // `offset gen (n|f)` line in the subsection regardless of `count`
        // (defeating `0 0` early-exit desyncs) while still enforcing total and
        // distinct entry caps.
        let mut idx = 0u64;
        loop {
            let entry_pos = skip_ws_and_comments(bytes, pos);
            let Some((offset_u64, gen_u64, is_normal, flag_end)) =
                parse_xref_entry_line(bytes, entry_pos)
            else {
                pos = entry_pos;
                break;
            };
            pos = flag_end;

            let Some(obj_id) = first_id
                .checked_add(u32::try_from(idx).unwrap_or(u32::MAX))
                .filter(|_| u32::try_from(idx).is_ok())
            else {
                collector.bump_total()?;
                idx = idx.saturating_add(1);
                continue;
            };
            idx = idx.saturating_add(1);

            if is_normal {
                if offset_u64 > u64::from(u32::MAX) {
                    return Err(preflight_limit(
                        "PDF XRef entry offset overflows u32".to_owned(),
                    ));
                }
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

/// Parses a single `offset gen (n|f)` cross-reference entry on one line
/// (horizontal spaces only between the three fields so a subsequent subsection
/// header `start count\n` is never misread as an entry).
fn parse_xref_entry_line(bytes: &[u8], start: usize) -> Option<(u64, u64, bool, usize)> {
    let len = bytes.len();
    if start >= len {
        return None;
    }
    let off_end = scan_regular_token_end(bytes, start);
    let offset_u64 = parse_nonneg_u64(&bytes[start..off_end])?;

    let mut gen_start = off_end;
    while gen_start < len && matches!(bytes[gen_start], b' ' | b'\t') {
        gen_start += 1;
    }
    if gen_start == off_end || gen_start >= len {
        return None;
    }
    let gen_end = scan_regular_token_end(bytes, gen_start);
    let gen_u64 = parse_nonneg_u64(&bytes[gen_start..gen_end])?;

    let mut flag_start = gen_end;
    while flag_start < len && matches!(bytes[flag_start], b' ' | b'\t') {
        flag_start += 1;
    }
    if flag_start == gen_end || flag_start >= len {
        return None;
    }
    let flag_end = scan_regular_token_end(bytes, flag_start);
    let flag = &bytes[flag_start..flag_end];
    let is_normal = match flag {
        b"n" => true,
        b"f" => false,
        _ => return None,
    };
    Some((offset_u64, gen_u64, is_normal, flag_end))
}

/// Decodes a cross-reference stream's dictionary and binary entry table into
/// `collector` using bounded stage-charging decompression.
///
/// Treats any stream with `/Type /XRef`, both `/Size` and `/W`, or directly
/// targeted by `startxref` / `/Prev` / `/XRefStm` (`is_targeted == true`) as
/// an `XRef` stream and fails closed with `LimitExceeded` on any parser
/// overflow, malformed dictionary/body, `/W` width > 4, or decompression error.
pub(super) fn decode_xref_stream_into(
    dict_bytes: &[u8],
    raw_payload: &[u8],
    budget: &mut dyn ByteBudget,
    collector: &mut XrefCollector,
    is_targeted: bool,
) -> Result<Option<DecodedXrefMeta>, ConvertError> {
    let dict = parse_xref_dict(dict_bytes)?;
    let is_xref = is_targeted || dict.has_type(b"XRef") || (dict.has(b"Size") && dict.has(b"W"));
    if !is_xref {
        return Ok(None);
    }

    decode_xref_stream_dict(&dict, raw_payload, budget, collector).map(Some)
}

fn decode_xref_stream_dict(
    dict: &Dictionary,
    raw_payload: &[u8],
    budget: &mut dyn ByteBudget,
    collector: &mut XrefCollector,
) -> Result<DecodedXrefMeta, ConvertError> {
    let meta = extract_trailer_meta(dict)?;
    let stream = Stream::new(dict.clone(), raw_payload.to_vec());
    let Ok(plain) = decompress_stream_bounded(&stream, budget, MAX_PDF_LOAD_STREAM_BYTES)? else {
        return Err(preflight_limit(
            "PDF XRef stream payload could not be decompressed cleanly".to_owned(),
        ));
    };

    decode_xref_binary(&stream.dict, &plain, collector)?;
    Ok(meta)
}

fn extract_trailer_meta(dict: &Dictionary) -> Result<DecodedXrefMeta, ConvertError> {
    let has_encrypt = dict.has(b"Encrypt");
    let prev = extract_optional_offset(dict, b"Prev")?;
    let xrefstm = extract_optional_offset(dict, b"XRefStm")?;
    Ok(DecodedXrefMeta {
        has_encrypt,
        prev,
        xrefstm,
    })
}

fn extract_optional_offset(dict: &Dictionary, key: &[u8]) -> Result<Option<usize>, ConvertError> {
    let Ok(obj) = dict.get(key) else {
        return Ok(None);
    };
    let Ok(val) = obj.as_i64() else {
        return Ok(None);
    };
    let Ok(offset) = usize::try_from(val) else {
        return Err(preflight_limit(format!(
            "PDF trailer /{} offset ({val}) is negative or out of bounds",
            String::from_utf8_lossy(key)
        )));
    };
    Ok(Some(offset))
}

fn decode_xref_binary(
    dict: &Dictionary,
    plain: &[u8],
    collector: &mut XrefCollector,
) -> Result<(), ConvertError> {
    let Ok(size) = dict.get(b"Size").and_then(Object::as_i64) else {
        return Err(preflight_limit(
            "PDF XRef stream is missing integer /Size".to_owned(),
        ));
    };
    let Some(widths) = dict.get(b"W").ok().and_then(parse_int_array) else {
        return Err(preflight_limit(
            "PDF XRef stream is missing integer array /W".to_owned(),
        ));
    };
    if widths.len() < 3 || widths[0] < 0 || widths[1] < 0 || widths[2] < 0 {
        return Err(preflight_limit(
            "PDF XRef stream /W widths are malformed or negative".to_owned(),
        ));
    }
    // `lopdf::parser_aux::read_big_endian_integer` shifts each field into `u32`,
    // silently truncating widths > 4 bytes. Reject any field width > 4 so
    // preflight and `lopdf` cannot diverge on truncated high bytes.
    if widths[0] > 4 || widths[1] > 4 || widths[2] > 4 {
        return Err(preflight_limit(
            "PDF XRef stream /W field width exceeds 4-byte u32 limit".to_owned(),
        ));
    }
    let w0 = usize::try_from(widths[0]).unwrap_or(0);
    let w1 = usize::try_from(widths[1]).unwrap_or(0);
    let w2 = usize::try_from(widths[2]).unwrap_or(0);
    let entry_width = w0 + w1 + w2;
    if entry_width == 0 {
        return Err(preflight_limit(
            "PDF XRef stream /W total width is zero".to_owned(),
        ));
    }

    let index = dict
        .get(b"Index")
        .ok()
        .and_then(parse_int_array)
        .unwrap_or_else(|| vec![0, size]);
    let mut total_entries = 0usize;
    for section in index.as_chunks::<2>().0 {
        let Ok(count) = usize::try_from(section[1]) else {
            return Err(preflight_limit(
                "PDF XRef stream /Index section count is negative or overflows".to_owned(),
            ));
        };
        let Some(next_total) = total_entries.checked_add(count) else {
            return Err(preflight_limit(
                "PDF XRef stream /Index entry count overflows".to_owned(),
            ));
        };
        total_entries = next_total;
    }
    // Mirror `lopdf::parser_aux::decode_xref_stream_with_limit`'s width guard.
    if total_entries > plain.len() / entry_width.max(3) {
        return Err(preflight_limit(
            "PDF XRef stream /Index entry count exceeds decoded stream length".to_owned(),
        ));
    }

    let mut pos = 0usize;
    for section in index.as_chunks::<2>().0 {
        let start = section[0];
        let count = section[1];
        for j in 0..count {
            let entry_type = if w0 == 0 {
                1
            } else {
                read_be_u64(plain, &mut pos, w0).ok_or_else(|| {
                    preflight_limit("PDF XRef stream payload truncated reading type".to_owned())
                })?
            };
            let field2 = read_be_u64(plain, &mut pos, w1).ok_or_else(|| {
                preflight_limit("PDF XRef stream payload truncated reading field 2".to_owned())
            })?;
            let field3 = read_be_u64(plain, &mut pos, w2).ok_or_else(|| {
                preflight_limit("PDF XRef stream payload truncated reading field 3".to_owned())
            })?;

            let Some(obj_id) = start.checked_add(j).and_then(|id| u32::try_from(id).ok()) else {
                collector.bump_total()?;
                continue;
            };
            match entry_type {
                0 | 2 => collector.record_non_normal(obj_id)?,
                1 => {
                    if field2 > u64::from(u32::MAX) {
                        return Err(preflight_limit(
                            "PDF XRef stream entry offset exceeds u32::MAX".to_owned(),
                        ));
                    }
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

    Ok(())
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

/// Follows `startxref` -> `/Prev` -> `/XRefStm` targets directly in `slice`,
/// checking each target and its ±64-byte `correct_xref_offset` neighborhood
/// against `stream_intervals`, `string_intervals`, and `comment_intervals`, and
/// validating any `xref` table or `XRef` stream reached along the chain.
pub(super) fn verify_xref_chain(
    slice: &[u8],
    initial_targets: &[usize],
    parsed_table_ends: &mut HashMap<usize, usize>,
    decoded_stream_dict_starts: &mut HashSet<usize>,
    intervals: &HiddenIntervals<'_>,
    budget: &mut dyn ByteBudget,
    collector: &mut XrefCollector,
) -> Result<XrefChainOutcome, ConvertError> {
    let mut worklist: VecDeque<usize> = initial_targets.iter().copied().collect();
    let mut visited: HashSet<usize> = HashSet::new();
    let mut visited_targets = Vec::new();
    let mut trailer_encrypted = false;

    while let Some(target) = worklist.pop_front() {
        if !visited.insert(target) {
            continue;
        }
        if visited.len() > MAX_PDF_XREF_SECTIONS {
            return Err(preflight_limit(format!(
                "PDF XRef target chain exceeded {MAX_PDF_XREF_SECTIONS} sections"
            )));
        }
        visited_targets.push(target);

        if let Some(kind) = intervals.contains(target) {
            return Err(preflight_limit(format!(
                "PDF XRef target offset points inside a {kind}"
            )));
        }
        let Some(rest) = slice.get(target..) else {
            continue;
        };
        if !rest.starts_with(b"xref") && !starts_indirect_object_header(rest) {
            reject_hidden_recovery_markers(slice, target, intervals)?;
        }

        if let Some(meta) = inspect_xref_target(
            slice,
            target,
            parsed_table_ends,
            decoded_stream_dict_starts,
            intervals,
            budget,
            collector,
        )? {
            if meta.has_encrypt {
                trailer_encrypted = true;
            }
            if let Some(prev) = meta.prev {
                worklist.push_back(prev);
            }
            if let Some(xrefstm) = meta.xrefstm {
                worklist.push_back(xrefstm);
            }
        }
    }

    Ok(XrefChainOutcome {
        trailer_encrypted,
        visited_targets,
    })
}

fn reject_hidden_recovery_markers(
    slice: &[u8],
    target: usize,
    intervals: &HiddenIntervals<'_>,
) -> Result<(), ConvertError> {
    let window_start = target.saturating_sub(XREF_RECOVERY_WINDOW);
    let window_end = slice.len().min(target.saturating_add(XREF_RECOVERY_WINDOW));
    for pos in window_start..window_end {
        let is_xref_kw =
            slice[pos..].starts_with(b"xref") && !(pos >= 5 && &slice[pos - 5..pos] == b"start");
        let is_obj_hdr = (pos == 0 || !slice[pos - 1].is_ascii_alphanumeric())
            && starts_indirect_object_header(&slice[pos..]);
        if (is_xref_kw || is_obj_hdr)
            && let Some(kind) = intervals.contains(pos)
        {
            return Err(preflight_limit(format!(
                "PDF XRef target recovery window intersects hidden marker inside a {kind}"
            )));
        }
    }
    Ok(())
}

fn inspect_xref_target(
    slice: &[u8],
    target: usize,
    parsed_table_ends: &mut HashMap<usize, usize>,
    decoded_stream_dict_starts: &mut HashSet<usize>,
    intervals: &HiddenIntervals<'_>,
    budget: &mut dyn ByteBudget,
    collector: &mut XrefCollector,
) -> Result<Option<DecodedXrefMeta>, ConvertError> {
    let rest = &slice[target..];
    if rest.starts_with(b"xref")
        && rest
            .get(b"xref".len())
            .is_none_or(|&b| is_pdf_ws(b) || is_pdf_delim(b))
    {
        let after_table = if let Some(&known_end) = parsed_table_ends.get(&target) {
            known_end
        } else {
            let end = parse_xref_table_offsets(slice, target + b"xref".len(), collector)?;
            parsed_table_ends.insert(target, end);
            end
        };
        let trailer_pos = skip_ws_and_comments(slice, after_table);
        if let Some(after_kw) = slice
            .get(trailer_pos..)
            .and_then(|s| s.strip_prefix(b"trailer"))
            && after_kw
                .first()
                .is_none_or(|&b| is_pdf_ws(b) || is_pdf_delim(b))
        {
            let dict_pos = skip_ws_and_comments(slice, trailer_pos + b"trailer".len());
            if let Some(kind) = intervals.contains(dict_pos) {
                return Err(preflight_limit(format!(
                    "PDF trailer dictionary starts inside a {kind}"
                )));
            }
            if slice.get(dict_pos..).is_some_and(|s| s.starts_with(b"<<")) {
                let (dict, _) = parse_xref_dict_with_end(&slice[dict_pos..])?;
                return extract_trailer_meta(&dict).map(Some);
            }
        }
        return Ok(None);
    }

    let obj_pos = skip_ws_and_comments(slice, target);
    if obj_pos >= slice.len() {
        return Ok(None);
    }
    if let Some(kind) = intervals.contains(obj_pos) {
        return Err(preflight_limit(format!(
            "PDF XRef target object header lies inside a {kind}"
        )));
    }
    let Some((_, hdr_len)) = parse_indirect_object_header(&slice[obj_pos..]) else {
        return Ok(None);
    };
    let dict_start = skip_ws_and_comments(slice, obj_pos + hdr_len);
    if let Some(kind) = intervals.contains(dict_start) {
        return Err(preflight_limit(format!(
            "PDF XRef stream dictionary lies inside a {kind}"
        )));
    }
    if !slice
        .get(dict_start..)
        .is_some_and(|s| s.starts_with(b"<<"))
    {
        return Ok(None);
    }
    let (dict, dict_len) = parse_xref_dict_with_end(&slice[dict_start..])?;
    let meta = extract_trailer_meta(&dict)?;
    let kw_pos = skip_ws_and_comments(slice, dict_start + dict_len);
    if slice
        .get(kw_pos..)
        .is_some_and(|s| s.starts_with(b"stream"))
        && decoded_stream_dict_starts.insert(dict_start)
    {
        let Ok(len_i64) = dict.get(b"Length").and_then(Object::as_i64) else {
            return Err(preflight_limit(
                "PDF targeted XRef stream has missing or non-integer /Length".to_owned(),
            ));
        };
        let Ok(stream_len) = usize::try_from(len_i64) else {
            return Err(preflight_limit(
                "PDF targeted XRef stream has negative /Length".to_owned(),
            ));
        };
        let data_start = skip_stream_eol(slice, kw_pos + b"stream".len());
        let Some(data_end) = data_start.checked_add(stream_len) else {
            return Err(preflight_limit(
                "PDF targeted XRef stream /Length overflows document bounds".to_owned(),
            ));
        };
        if data_end > slice.len() {
            return Err(preflight_limit(
                "PDF targeted XRef stream /Length extends past end of document".to_owned(),
            ));
        }
        decode_xref_stream_dict(&dict, &slice[data_start..data_end], budget, collector)?;
    }
    Ok(Some(meta))
}

/// Scans backwards for raw `trailer << ... >>` dictionaries outside stream
/// payloads (mirroring `lopdf::Reader::find_latest_trailer` during
/// reconstruction fallback when `startxref` is absent), returning `true` if
/// any candidate declares `/Encrypt`.
pub(super) fn raw_trailer_has_encrypt_outside_streams(
    slice: &[u8],
    stream_intervals: &[ByteInterval],
) -> bool {
    let needle = b"trailer";
    let mut bound = slice.len();
    for _ in 0..MAX_RAW_TRAILER_SCANS {
        let Some(pos) = slice[..bound]
            .windows(needle.len())
            .rposition(|w| w == needle)
        else {
            break;
        };
        bound = pos;
        if offset_inside_any_interval(pos, stream_intervals) {
            continue;
        }
        let after = &slice[pos + needle.len()..];
        let ws_len = after.iter().take_while(|b| b.is_ascii_whitespace()).count();
        let dict_slice = &after[ws_len..];
        if !dict_slice.starts_with(b"<<") {
            continue;
        }
        match parse_xref_dict_with_end(dict_slice) {
            Ok((dict, _)) if dict.has(b"Encrypt") => return true,
            Ok(_) => {}
            Err(_) => {
                let probe = &dict_slice[..dict_slice.len().min(4096)];
                if probe.windows(b"/Encrypt".len()).any(|w| w == b"/Encrypt") {
                    return true;
                }
            }
        }
    }
    false
}

/// Bounded fail-closed parser for `XRef` stream and trailer dictionaries.
///
/// Extracts direct PDF primitives (`Dictionary`, `Array`, `Name`, `Integer`,
/// `Reference`, `Boolean`, `Null`) needed to validate `/Type /XRef`, `/Size`,
/// `/W`, `/Index`, `/Filter`, `/DecodeParms`, `/Prev`, `/XRefStm`, and `/Encrypt`.
fn parse_xref_dict(bytes: &[u8]) -> Result<Dictionary, ConvertError> {
    parse_xref_dict_with_end(bytes).map(|(dict, _)| dict)
}

fn parse_xref_dict_with_end(bytes: &[u8]) -> Result<(Dictionary, usize), ConvertError> {
    let mut parser = XrefDictParser {
        bytes,
        pos: 0,
        tokens: 0,
    };
    parser.skip_ws();
    match parser.parse_dict(1)? {
        Object::Dictionary(dict) => Ok((dict, parser.pos)),
        _ => Err(preflight_limit(
            "PDF XRef or trailer dictionary is malformed".to_owned(),
        )),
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

    fn charge_token(&mut self) -> Result<(), ConvertError> {
        self.tokens += 1;
        if self.tokens > MAX_XREF_DICT_TOKENS {
            return Err(preflight_limit(format!(
                "PDF XRef or trailer dictionary exceeded {MAX_XREF_DICT_TOKENS}-token limit"
            )));
        }
        Ok(())
    }

    fn parse_dict(&mut self, depth: usize) -> Result<Object, ConvertError> {
        if depth > MAX_XREF_DICT_DEPTH {
            return Err(preflight_limit(format!(
                "PDF XRef or trailer dictionary nesting depth exceeded {MAX_XREF_DICT_DEPTH} limit"
            )));
        }
        self.charge_token()?;
        if !self
            .bytes
            .get(self.pos..)
            .is_some_and(|rest| rest.starts_with(b"<<"))
        {
            return Err(preflight_limit(
                "PDF XRef or trailer dictionary is missing opening <<".to_owned(),
            ));
        }
        self.pos += 2;
        let mut dict = Dictionary::new();
        loop {
            self.skip_ws();
            if self.pos >= self.bytes.len() {
                return Err(preflight_limit(
                    "PDF XRef or trailer dictionary is unterminated".to_owned(),
                ));
            }
            if self.bytes[self.pos..].starts_with(b">>") {
                self.pos += 2;
                return Ok(Object::Dictionary(dict));
            }
            if self.bytes[self.pos] != b'/' {
                return Err(preflight_limit(
                    "PDF XRef or trailer dictionary has non-name key".to_owned(),
                ));
            }
            let key = self.parse_name_bytes()?;
            let val = self.parse_value(depth)?;
            dict.set(key, val);
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<Object, ConvertError> {
        if depth > MAX_XREF_DICT_DEPTH {
            return Err(preflight_limit(format!(
                "PDF XRef or trailer dictionary nesting depth exceeded {MAX_XREF_DICT_DEPTH} limit"
            )));
        }
        self.charge_token()?;
        if self.bytes.get(self.pos) != Some(&b'[') {
            return Err(preflight_limit(
                "PDF XRef or trailer array is missing opening [".to_owned(),
            ));
        }
        self.pos += 1;
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            if self.pos >= self.bytes.len() {
                return Err(preflight_limit(
                    "PDF XRef or trailer array is unterminated".to_owned(),
                ));
            }
            if self.bytes[self.pos] == b']' {
                self.pos += 1;
                return Ok(Object::Array(items));
            }
            items.push(self.parse_value(depth)?);
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<Object, ConvertError> {
        self.skip_ws();
        let Some(&b) = self.bytes.get(self.pos) else {
            return Err(preflight_limit(
                "PDF XRef or trailer dictionary truncated before value".to_owned(),
            ));
        };
        match b {
            b'<' if self.bytes.get(self.pos + 1) == Some(&b'<') => self.parse_dict(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'/' => Ok(Object::Name(self.parse_name_bytes()?)),
            b'(' => {
                self.charge_token()?;
                self.pos = skip_literal_string(self.bytes, self.pos).ok_or_else(|| {
                    preflight_limit("PDF XRef or trailer literal string is unterminated".to_owned())
                })?;
                Ok(Object::Null)
            }
            b'<' => {
                self.charge_token()?;
                self.pos = skip_hex_string(self.bytes, self.pos).ok_or_else(|| {
                    preflight_limit("PDF XRef or trailer hex string is unterminated".to_owned())
                })?;
                Ok(Object::Null)
            }
            b'>' | b']' | b')' | b'{' | b'}' => Err(preflight_limit(
                "PDF XRef or trailer dictionary contains unexpected delimiter".to_owned(),
            )),
            _ => self.parse_scalar_or_ref(),
        }
    }

    fn parse_name_bytes(&mut self) -> Result<Vec<u8>, ConvertError> {
        self.charge_token()?;
        let start = self.pos + 1;
        let end = scan_regular_token_end(self.bytes, start);
        self.pos = end;
        Ok(decode_pdf_name(&self.bytes[start..end]).into_owned())
    }

    fn parse_scalar_or_ref(&mut self) -> Result<Object, ConvertError> {
        self.charge_token()?;
        let start = self.pos;
        let end = scan_regular_token_end(self.bytes, start);
        if end == start {
            return Err(preflight_limit(
                "PDF XRef or trailer dictionary contains empty scalar token".to_owned(),
            ));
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
                    return Ok(Object::Reference((o, g)));
                }
            }
            self.pos = saved;
            return Ok(Object::Integer(first));
        }

        match tok {
            b"true" => Ok(Object::Boolean(true)),
            b"false" => Ok(Object::Boolean(false)),
            _ => Ok(Object::Null),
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
