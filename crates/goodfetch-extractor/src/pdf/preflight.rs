//! Linear preflight PDF scanner and `ObjStm` structural validator (spec #4755 / #4853).
//!
//! Runs before `lopdf::Document::load_mem_with_options` to reject raw-byte
//! structural bombs that `lopdf` would otherwise materialize before
//! `LoadOptions::filter` executes:
//! - Excessive indirect objects, top-level streams, or `/Prev` / `/XRefStm` chains
//! - Overlapping top-level streams or `XRef` entries pointing inside stream payloads
//! - `Object::Real` stream `/Length` values or indirect `/Length` references not
//!   pointing to a top-level direct non-negative integer object
//! - Overlapping `N G obj ... endobj` ranges in `/Encrypt` documents
//! - Single-`ObjStm` duplicate/non-increasing offsets or dense token array bombs

use std::collections::{HashMap, HashSet};

use goodfetch_protocol::convert::ConvertInvalidReason;
use lopdf::{Dictionary, Object};

use crate::convert_error::ConvertError;

/// Maximum top-level indirect object definitions (`N G obj`) scanned in one PDF.
pub(super) const MAX_PDF_INDIRECT_OBJECTS: usize = 65_536;

/// Maximum top-level `stream` sections scanned in one PDF.
pub(super) const MAX_PDF_STREAMS: usize = 16_384;

/// Maximum XRef / incremental sections (`/Prev`, `/XRefStm`, `xref`, `/XRef`) in one PDF.
pub(super) const MAX_PDF_XREF_SECTIONS: usize = 16;

/// Maximum total objects allowed across top-level + `ObjStm` containers.
pub(super) const MAX_PDF_TOTAL_OBJECTS: usize = 65_536;

/// Maximum objects allowed inside a single `ObjStm` container.
pub(super) const MAX_PDF_OBJSTM_OBJECTS_PER_STREAM: usize = 4_096;

/// Maximum tokens allowed across one `ObjStm` body so `[0 0 ...]` cannot
/// amplify 104x into `lopdf::Object` heap allocations.
const MAX_PDF_OBJSTM_BODY_TOKENS: usize = 250_000;

#[derive(Clone, Copy, Debug)]
enum ParsedLength {
    DirectInt(usize),
    IndirectRef((u32, u16)),
    Invalid,
}

#[derive(Clone, Copy, Debug)]
struct PendingIndirectStream {
    ref_id: (u32, u16),
    data_start: usize,
}

#[derive(Clone, Copy, Debug)]
struct StreamInterval {
    start: usize,
    end: usize,
}

#[derive(Clone, Copy, Debug)]
struct ObjRange {
    start: usize,
    end: usize,
}

/// Scans raw PDF bytes once in linear time before handing them to `lopdf`.
///
/// # Errors
///
/// Returns [`ConvertError::Invalid`] with [`ConvertInvalidReason::LimitExceeded`]
/// when the input violates structural safety bounds (excessive objects/streams/
/// XRef chains, overlapping streams or encrypted object definitions, or
/// non-integer / compressed indirect stream `/Length`).
pub(super) fn preflight_pdf_bytes(bytes: &[u8]) -> Result<(), ConvertError> {
    let mut pos = 0usize;
    let len = bytes.len();

    let mut indirect_objects = 0usize;
    let mut stream_count = 0usize;
    let mut xref_sections = 0usize;
    let mut prev_links = 0usize;
    let mut xrefstm_links = 0usize;

    let mut has_encrypt = false;
    let mut has_overlapping_objs = false;

    let mut in_obj: Option<((u32, u16), usize)> = None;
    let mut obj_token_count = 0usize;
    let mut obj_single_int: Option<usize> = None;

    let mut direct_int_objects: HashMap<(u32, u16), usize> = HashMap::new();
    let mut stream_intervals: Vec<StreamInterval> = Vec::new();
    let mut pending_indirect_streams: Vec<PendingIndirectStream> = Vec::new();
    let mut obj_ranges: Vec<ObjRange> = Vec::new();
    let mut xref_normal_offsets: HashMap<u32, usize> = HashMap::new();

    // Small sliding window of recent numeric tokens for recognizing `N G obj`
    // and `/Length N G R`.
    let mut prev2_int: Option<(u64, usize)> = None;
    let mut prev1_int: Option<(u64, usize)> = None;

    // Dict nesting depth and last top-level dict's `/Length` value.
    let mut dict_depth = 0usize;
    let mut last_dict_length: Option<ParsedLength> = None;
    let mut expect_length_value = false;
    let mut pending_length_int1: Option<u64> = None;
    let mut pending_length_int2: Option<u64> = None;
    let mut expect_type_name = false;

    while pos < len {
        pos = skip_ws_and_comments(bytes, pos);
        if pos >= len {
            break;
        }

        let b = bytes[pos];

        // Literal string `(...)`
        if b == b'(' {
            pos = skip_literal_string(bytes, pos);
            clear_int_window(&mut prev2_int, &mut prev1_int);
            if expect_length_value {
                last_dict_length = Some(ParsedLength::Invalid);
                expect_length_value = false;
                pending_length_int1 = None;
                pending_length_int2 = None;
            }
            expect_type_name = false;
            if in_obj.is_some() {
                obj_token_count = obj_token_count.saturating_add(1);
                obj_single_int = None;
            }
            continue;
        }

        // Dictionary start `<<` or hex string `<...>`
        if b == b'<' {
            if pos + 1 < len && bytes[pos + 1] == b'<' {
                pos += 2;
                if dict_depth == 0 {
                    last_dict_length = None;
                }
                dict_depth = dict_depth.saturating_add(1);
                clear_int_window(&mut prev2_int, &mut prev1_int);
                expect_length_value = false;
                pending_length_int1 = None;
                pending_length_int2 = None;
                expect_type_name = false;
                if in_obj.is_some() {
                    obj_token_count = obj_token_count.saturating_add(1);
                    obj_single_int = None;
                }
                continue;
            }
            pos = skip_hex_string(bytes, pos);
            clear_int_window(&mut prev2_int, &mut prev1_int);
            if expect_length_value {
                last_dict_length = Some(ParsedLength::Invalid);
                expect_length_value = false;
                pending_length_int1 = None;
                pending_length_int2 = None;
            }
            expect_type_name = false;
            if in_obj.is_some() {
                obj_token_count = obj_token_count.saturating_add(1);
                obj_single_int = None;
            }
            continue;
        }

        // Dictionary end `>>`
        if b == b'>' && pos + 1 < len && bytes[pos + 1] == b'>' {
            pos += 2;
            finalize_pending_length(
                &mut expect_length_value,
                &mut pending_length_int1,
                &mut pending_length_int2,
                &mut last_dict_length,
            );
            dict_depth = dict_depth.saturating_sub(1);
            clear_int_window(&mut prev2_int, &mut prev1_int);
            expect_type_name = false;
            if in_obj.is_some() {
                obj_token_count = obj_token_count.saturating_add(1);
                obj_single_int = None;
            }
            continue;
        }

        // Array or stray delimiter `[` `]` `>`
        if matches!(b, b'[' | b']' | b'>') {
            pos += 1;
            finalize_pending_length(
                &mut expect_length_value,
                &mut pending_length_int1,
                &mut pending_length_int2,
                &mut last_dict_length,
            );
            clear_int_window(&mut prev2_int, &mut prev1_int);
            expect_type_name = false;
            if in_obj.is_some() {
                obj_token_count = obj_token_count.saturating_add(1);
                obj_single_int = None;
            }
            continue;
        }

        // Name `/...`
        if b == b'/' {
            let start = pos + 1;
            pos = scan_regular_token_end(bytes, start);
            let name = &bytes[start..pos];

            finalize_pending_length(
                &mut expect_length_value,
                &mut pending_length_int1,
                &mut pending_length_int2,
                &mut last_dict_length,
            );

            if expect_type_name {
                expect_type_name = false;
                if name == b"XRef" {
                    xref_sections += 1;
                    if xref_sections > MAX_PDF_XREF_SECTIONS {
                        return Err(preflight_limit(format!(
                            "PDF XRef sections exceeded {MAX_PDF_XREF_SECTIONS} limit"
                        )));
                    }
                }
            } else if name == b"Type" {
                expect_type_name = true;
            } else if name == b"Length" && dict_depth == 1 {
                expect_length_value = true;
                pending_length_int1 = None;
                pending_length_int2 = None;
            } else if name == b"Prev" {
                prev_links += 1;
                if prev_links > MAX_PDF_XREF_SECTIONS {
                    return Err(preflight_limit(format!(
                        "PDF XRef /Prev chain exceeded {MAX_PDF_XREF_SECTIONS} sections"
                    )));
                }
            } else if name == b"XRefStm" {
                xrefstm_links += 1;
                if xrefstm_links > MAX_PDF_XREF_SECTIONS {
                    return Err(preflight_limit(format!(
                        "PDF /XRefStm chain exceeded {MAX_PDF_XREF_SECTIONS} sections"
                    )));
                }
            } else if name == b"Encrypt" {
                has_encrypt = true;
            }

            clear_int_window(&mut prev2_int, &mut prev1_int);
            if in_obj.is_some() {
                obj_token_count = obj_token_count.saturating_add(1);
                obj_single_int = None;
            }
            continue;
        }

        // Regular token (number or keyword)
        let tok_start = pos;
        pos = scan_regular_token_end(bytes, pos);
        let token = &bytes[tok_start..pos];
        expect_type_name = false;

        // Handle `/Length` value tracking when inside a depth-1 dictionary.
        if expect_length_value {
            if let Some(val) = parse_nonneg_u64(token) {
                if pending_length_int1.is_none() {
                    pending_length_int1 = Some(val);
                } else if pending_length_int2.is_none() {
                    pending_length_int2 = Some(val);
                } else {
                    last_dict_length = Some(ParsedLength::Invalid);
                    expect_length_value = false;
                    pending_length_int1 = None;
                    pending_length_int2 = None;
                }
                shift_int_window(&mut prev2_int, &mut prev1_int, (val, tok_start));
                if in_obj.is_some() {
                    obj_token_count = obj_token_count.saturating_add(1);
                    obj_single_int = None;
                }
                continue;
            } else if token == b"R"
                && let (Some(obj_num), Some(gen_num)) = (pending_length_int1, pending_length_int2)
            {
                let parsed = match (u32::try_from(obj_num), u16::try_from(gen_num)) {
                    (Ok(o), Ok(g)) => ParsedLength::IndirectRef((o, g)),
                    _ => ParsedLength::Invalid,
                };
                last_dict_length = Some(parsed);
                expect_length_value = false;
                pending_length_int1 = None;
                pending_length_int2 = None;
                clear_int_window(&mut prev2_int, &mut prev1_int);
                if in_obj.is_some() {
                    obj_token_count = obj_token_count.saturating_add(1);
                    obj_single_int = None;
                }
                continue;
            } else {
                // Non-integer value (including `Object::Real` like `100.0`, negative
                // integers, booleans, or malformed values) is disallowed as `/Length`.
                if pending_length_int1.is_some() && pending_length_int2.is_none() {
                    // Single integer was already parsed; this token starts the next entry.
                    finalize_pending_length(
                        &mut expect_length_value,
                        &mut pending_length_int1,
                        &mut pending_length_int2,
                        &mut last_dict_length,
                    );
                } else {
                    last_dict_length = Some(ParsedLength::Invalid);
                    expect_length_value = false;
                    pending_length_int1 = None;
                    pending_length_int2 = None;
                }
            }
        }

        if let Some(val) = parse_nonneg_u64(token) {
            if in_obj.is_some() {
                obj_token_count = obj_token_count.saturating_add(1);
                if obj_token_count == 1 {
                    obj_single_int = usize::try_from(val).ok();
                } else {
                    obj_single_int = None;
                }
            }
            shift_int_window(&mut prev2_int, &mut prev1_int, (val, tok_start));
            continue;
        }

        match token {
            b"obj" => {
                if let (Some((obj_num, obj_start)), Some((gen_num, _))) = (prev2_int, prev1_int)
                    && let (Ok(o), Ok(g)) = (u32::try_from(obj_num), u16::try_from(gen_num))
                {
                    indirect_objects += 1;
                    if indirect_objects > MAX_PDF_INDIRECT_OBJECTS {
                        return Err(preflight_limit(format!(
                            "PDF indirect objects exceeded {MAX_PDF_INDIRECT_OBJECTS} limit"
                        )));
                    }
                    if in_obj.is_some() {
                        has_overlapping_objs = true;
                    }
                    in_obj = Some(((o, g), obj_start));
                    obj_token_count = 0;
                    obj_single_int = None;
                    dict_depth = 0;
                    last_dict_length = None;
                }
            }
            b"endobj" => {
                if let Some((obj_id, obj_start)) = in_obj.take() {
                    obj_ranges.push(ObjRange {
                        start: obj_start,
                        end: pos,
                    });
                    if obj_token_count == 1
                        && let Some(val) = obj_single_int
                    {
                        direct_int_objects.insert(obj_id, val);
                    }
                }
                obj_token_count = 0;
                obj_single_int = None;
                dict_depth = 0;
                last_dict_length = None;
            }
            b"stream" => {
                stream_count += 1;
                if stream_count > MAX_PDF_STREAMS {
                    return Err(preflight_limit(format!(
                        "PDF top-level streams exceeded {MAX_PDF_STREAMS} limit"
                    )));
                }
                if in_obj.is_some() {
                    obj_token_count = obj_token_count.saturating_add(1);
                    obj_single_int = None;
                }

                // Per PDF 1.7 §7.3.8.1, `stream` is followed by CRLF or LF
                // (ignoring optional horizontal spaces before EOL, matching lopdf).
                let data_start = skip_stream_eol(bytes, pos);
                match last_dict_length {
                    Some(ParsedLength::DirectInt(stream_len)) => {
                        let Some(data_end) = data_start.checked_add(stream_len) else {
                            return Err(preflight_limit(
                                "PDF stream /Length overflows document bounds".to_owned(),
                            ));
                        };
                        if data_end > len {
                            return Err(preflight_limit(
                                "PDF stream /Length extends past end of document".to_owned(),
                            ));
                        }
                        if let Some(after_endstream) = match_endstream_at(bytes, data_end) {
                            stream_intervals.push(StreamInterval {
                                start: data_start,
                                end: data_end,
                            });
                            pos = after_endstream;
                        } else if let Some((found_end, after_endstream)) =
                            find_next_endstream(bytes, data_start)
                        {
                            // Record the declared range if valid, or the scanned range.
                            stream_intervals.push(StreamInterval {
                                start: data_start,
                                end: found_end,
                            });
                            pos = after_endstream;
                        } else {
                            pos = data_end;
                        }
                    }
                    Some(ParsedLength::IndirectRef(ref_id)) => {
                        pending_indirect_streams.push(PendingIndirectStream { ref_id, data_start });
                        if let Some((_, after_endstream)) = find_next_endstream(bytes, data_start) {
                            pos = after_endstream;
                        } else {
                            pos = len;
                        }
                    }
                    Some(ParsedLength::Invalid) | None => {
                        return Err(preflight_limit(
                            "PDF stream has a missing or non-integer /Length entry".to_owned(),
                        ));
                    }
                }
                last_dict_length = None;
            }
            b"xref" => {
                xref_sections += 1;
                if xref_sections > MAX_PDF_XREF_SECTIONS {
                    return Err(preflight_limit(format!(
                        "PDF XRef sections exceeded {MAX_PDF_XREF_SECTIONS} limit"
                    )));
                }
                pos = parse_xref_table_offsets(bytes, pos, &mut xref_normal_offsets)?;
            }
            _ => {
                if in_obj.is_some() {
                    obj_token_count = obj_token_count.saturating_add(1);
                    obj_single_int = None;
                }
            }
        }
        clear_int_window(&mut prev2_int, &mut prev1_int);
    }

    // Resolve indirect `/Length` references against top-level direct non-negative
    // integer objects only (rejecting `Object::Real` or objects compressed inside
    // an `ObjStm`).
    for pending in pending_indirect_streams {
        let Some(&resolved_len) = direct_int_objects.get(&pending.ref_id) else {
            return Err(preflight_limit(format!(
                "PDF stream indirect /Length {} {} R does not resolve to a top-level integer object",
                pending.ref_id.0, pending.ref_id.1
            )));
        };
        let Some(data_end) = pending.data_start.checked_add(resolved_len) else {
            return Err(preflight_limit(
                "PDF indirect stream /Length overflows document bounds".to_owned(),
            ));
        };
        if data_end > len {
            return Err(preflight_limit(
                "PDF indirect stream /Length extends past end of document".to_owned(),
            ));
        }
        stream_intervals.push(StreamInterval {
            start: pending.data_start,
            end: data_end,
        });
    }

    // Verify all top-level stream intervals are strictly non-overlapping.
    stream_intervals.sort_unstable_by_key(|interval| (interval.start, interval.end));
    for pair in stream_intervals.windows(2) {
        if pair[0].end > pair[1].start {
            return Err(preflight_limit(
                "PDF contains overlapping top-level stream byte ranges".to_owned(),
            ));
        }
    }

    // Verify uncompressed XRef offsets are unique across live object numbers
    // and never point inside a stream payload.
    if !xref_normal_offsets.is_empty() {
        let mut seen_offsets: HashSet<usize> = HashSet::with_capacity(xref_normal_offsets.len());
        let mut sorted_xref_offsets: Vec<usize> = Vec::with_capacity(xref_normal_offsets.len());
        for &offset in xref_normal_offsets.values() {
            if !seen_offsets.insert(offset) {
                return Err(preflight_limit(
                    "PDF XRef table contains duplicate offsets for distinct objects".to_owned(),
                ));
            }
            if offset_inside_any_stream(offset, &stream_intervals) {
                return Err(preflight_limit(
                    "PDF XRef entry points inside another stream payload".to_owned(),
                ));
            }
            sorted_xref_offsets.push(offset);
        }

        if has_encrypt {
            sorted_xref_offsets.sort_unstable();
            if has_overlapping_objs || xref_overlaps_obj_ranges(&sorted_xref_offsets, &obj_ranges) {
                return Err(preflight_limit(
                    "Encrypted PDF contains overlapping indirect object definitions".to_owned(),
                ));
            }
        }
    } else if has_encrypt && has_overlapping_objs {
        return Err(preflight_limit(
            "Encrypted PDF contains overlapping indirect object definitions".to_owned(),
        ));
    }

    Ok(())
}

/// Validates a decompressed `ObjStm` header and body BEFORE `lopdf` invokes
/// `ObjectStream::new_with_limit`, returning the object count `N`.
///
/// Rejects:
/// - Missing/invalid `/N` or `/First`
/// - `N > MAX_PDF_OBJSTM_OBJECTS_PER_STREAM` or exceeding `remaining_total_objects`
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
    let mut cursor = 0usize;
    let mut prev_offset: Option<usize> = None;

    for _ in 0..n {
        let Some((_, next)) = read_header_u64(header, cursor) else {
            return Err(preflight_limit(
                "PDF ObjStm header has malformed object number".to_owned(),
            ));
        };
        let Some((rel_offset_u64, next)) = read_header_u64(header, next) else {
            return Err(preflight_limit(
                "PDF ObjStm header has malformed object offset".to_owned(),
            ));
        };
        cursor = next;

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
    }

    // Enforce a linear token cap over the ObjStm body so dense primitives like
    // `[0 0 0 ...]` cannot amplify 104x into `lopdf::Object` heap allocations.
    if count_objstm_body_tokens(body, MAX_PDF_OBJSTM_BODY_TOKENS).is_none() {
        return Err(preflight_limit(format!(
            "PDF ObjStm body exceeded {MAX_PDF_OBJSTM_BODY_TOKENS}-token safety limit"
        )));
    }

    Ok(n)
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
            b'(' => pos = skip_literal_string(body, pos),
            b'<' if pos + 1 < len && body[pos + 1] == b'<' => pos += 2,
            b'<' => pos = skip_hex_string(body, pos),
            b'>' if pos + 1 < len && body[pos + 1] == b'>' => pos += 2,
            b'[' | b']' | b'>' => pos += 1,
            b'/' => pos = scan_regular_token_end(body, pos + 1),
            _ => pos = scan_regular_token_end(body, pos),
        }
    }
    Some(count)
}

fn finalize_pending_length(
    expect_length_value: &mut bool,
    pending_int1: &mut Option<u64>,
    pending_int2: &mut Option<u64>,
    last_dict_length: &mut Option<ParsedLength>,
) {
    if !*expect_length_value {
        return;
    }
    if let (Some(val), None) = (*pending_int1, *pending_int2) {
        *last_dict_length =
            Some(usize::try_from(val).map_or(ParsedLength::Invalid, ParsedLength::DirectInt));
    } else {
        *last_dict_length = Some(ParsedLength::Invalid);
    }
    *expect_length_value = false;
    *pending_int1 = None;
    *pending_int2 = None;
}

fn shift_int_window(
    prev2: &mut Option<(u64, usize)>,
    prev1: &mut Option<(u64, usize)>,
    val: (u64, usize),
) {
    *prev2 = *prev1;
    *prev1 = Some(val);
}

fn clear_int_window(prev2: &mut Option<(u64, usize)>, prev1: &mut Option<(u64, usize)>) {
    *prev2 = None;
    *prev1 = None;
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

fn skip_literal_string(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
    // Skip opening '('
    pos += 1;
    let mut depth = 1usize;
    while pos < len && depth > 0 {
        match bytes[pos] {
            b'\\' => {
                pos = (pos + 2).min(len);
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
    pos
}

fn skip_hex_string(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
    pos += 1;
    while pos < len {
        if bytes[pos] == b'>' {
            return pos + 1;
        }
        pos += 1;
    }
    len
}

fn skip_stream_eol(bytes: &[u8], mut pos: usize) -> usize {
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

fn match_endstream_at(bytes: &[u8], mut pos: usize) -> Option<usize> {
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

fn find_next_endstream(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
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

fn parse_nonneg_u64(token: &[u8]) -> Option<u64> {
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

/// Parses an uncompressed `xref` table immediately following the `xref` keyword,
/// recording active (`n`) entry offsets in `offsets`.
fn parse_xref_table_offsets(
    bytes: &[u8],
    mut pos: usize,
    offsets: &mut HashMap<u32, usize>,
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
            if parse_nonneg_u64(&bytes[gen_start..gen_end]).is_none() {
                return Ok(pos);
            }
            let flag_start = skip_ws_and_comments(bytes, gen_end);
            let flag_end = scan_regular_token_end(bytes, flag_start);
            let flag = &bytes[flag_start..flag_end];
            if flag != b"n" && flag != b"f" {
                return Ok(pos);
            }
            pos = flag_end;

            if flag == b"n" {
                let Ok(offset) = usize::try_from(offset_u64) else {
                    return Err(preflight_limit(
                        "PDF XRef entry offset overflows usize".to_owned(),
                    ));
                };
                if let Ok(idx_u32) = u32::try_from(idx)
                    && let Some(obj_id) = first_id.checked_add(idx_u32)
                {
                    offsets.insert(obj_id, offset);
                    if offsets.len() > MAX_PDF_INDIRECT_OBJECTS {
                        return Err(preflight_limit(format!(
                            "PDF XRef entries exceeded {MAX_PDF_INDIRECT_OBJECTS} limit"
                        )));
                    }
                }
            }
        }
    }
}

fn offset_inside_any_stream(offset: usize, intervals: &[StreamInterval]) -> bool {
    let idx = intervals.partition_point(|interval| interval.start <= offset);
    if idx == 0 {
        return false;
    }
    let candidate = intervals[idx - 1];
    offset >= candidate.start && offset < candidate.end
}

fn xref_overlaps_obj_ranges(sorted_offsets: &[usize], obj_ranges: &[ObjRange]) -> bool {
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

fn preflight_limit(detail: String) -> ConvertError {
    ConvertError::Invalid {
        reason: ConvertInvalidReason::LimitExceeded,
        detail,
        fix: "Supply a smaller or well-formed PDF within safety limits.".to_owned(),
    }
}
