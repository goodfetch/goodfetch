//! Linear preflight PDF structural scanner (spec #4755 / #4853).
//!
//! Runs before `lopdf::Document::load_mem_with_options` to reject raw-byte
//! structural bombs that `lopdf` would otherwise materialize before
//! `LoadOptions::filter` executes:
//! - Excessive indirect objects, top-level streams, or `/Prev` / `/XRefStm` chains
//! - Unterminated, top-level, or file-spanning literal/hex strings and `XRef`
//!   entries pointing inside stream payloads or strings
//! - Overlapping top-level streams
//! - `Object::Real` stream `/Length` values or indirect `/Length` references not
//!   pointing to a unique, XRef-matched top-level direct non-negative integer
//! - Overlapping `N G obj ... endobj` ranges in `/Encrypt` documents and fast
//!   rejection of encrypted trailers before `lopdf` loads them

use std::collections::HashMap;

use goodfetch_protocol::convert::ConvertInvalidReason;

use super::MAX_PDF_DECOMPRESSED_BYTES;
use super::decompress::ByteBudget;
use super::raw_lex::{
    TailXrefMarkers, contains_line_start_obj_header, decode_pdf_name, find_tail_xref_markers,
    is_pdf_delim, is_pdf_ws, parse_nonneg_u64, scan_regular_token_end, skip_hex_string,
    skip_literal_string, skip_ws_and_comments,
};
use super::xref::{XrefCollector, XrefIdStatus, decode_xref_stream_into, parse_xref_table_offsets};
use crate::convert_error::ConvertError;

/// Maximum top-level indirect object definitions (`N G obj`) scanned in one PDF.
pub(super) const MAX_PDF_INDIRECT_OBJECTS: usize = 65_536;

/// Maximum top-level `stream` sections scanned in one PDF.
pub(super) const MAX_PDF_STREAMS: usize = 16_384;

/// Maximum `XRef` / incremental sections (`/Prev`, `/XRefStm`, `xref`, `/XRef`) in one PDF.
pub(super) const MAX_PDF_XREF_SECTIONS: usize = 16;

/// Maximum total objects allowed across top-level + `ObjStm` containers.
pub(super) const MAX_PDF_TOTAL_OBJECTS: usize = 65_536;

/// Maximum objects allowed inside a single `ObjStm` container.
pub(super) const MAX_PDF_OBJSTM_OBJECTS_PER_STREAM: usize = 4_096;

#[derive(Clone, Copy, Debug)]
enum ParsedLength {
    DirectInt(usize),
    IndirectRef((u32, u16)),
    Invalid,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum PendingLength {
    #[default]
    None,
    ExpectValue,
    OneInt(u64),
    TwoInts(u64, u64),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum ExpectNext {
    #[default]
    None,
    TypeName,
    TrailerDict,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum TopDictKind {
    #[default]
    Normal,
    Trailer,
    XRef,
}

#[derive(Clone, Copy, Debug, Default)]
struct TopDictState {
    start: Option<usize>,
    kind: TopDictKind,
    has_encrypt: bool,
}

impl TopDictState {
    const fn is_trailer_or_xref_encrypted(self) -> bool {
        self.has_encrypt && matches!(self.kind, TopDictKind::Trailer | TopDictKind::XRef)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum EncryptStatus {
    #[default]
    None,
    /// `/Encrypt` appeared anywhere in the document (enables overlap checks).
    NameSeen,
    /// `/Encrypt` appeared at depth 1 of a `trailer` or `/Type /XRef` dict.
    Trailer,
}

impl EncryptStatus {
    const fn seen_any(self) -> bool {
        !matches!(self, Self::None)
    }

    fn mark_name_seen(&mut self) {
        if matches!(self, Self::None) {
            *self = Self::NameSeen;
        }
    }

    fn mark_trailer(&mut self) {
        *self = Self::Trailer;
    }
}

#[derive(Clone, Copy, Debug)]
struct PendingIndirectStream {
    ref_id: (u32, u16),
    data_start: usize,
}

#[derive(Clone, Copy, Debug)]
struct PendingXRefStream {
    dict_start: usize,
    dict_end: usize,
    data_start: usize,
    data_end: usize,
}

struct XRefDecompressBudget {
    remaining: usize,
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

#[derive(Clone, Copy, Debug)]
struct ByteInterval {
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
/// `XRef` chains, unterminated or file-spanning strings, overlapping streams or
/// encrypted object definitions, or non-integer / compressed indirect stream
/// `/Length`), or [`ConvertInvalidReason::UnreadableDocument`] when the trailer
/// or `/Type /XRef` dictionary declares `/Encrypt`.
pub(super) fn preflight_pdf_bytes(bytes: &[u8]) -> Result<(), ConvertError> {
    // Match `lopdf::Reader::read`: align all offsets to the `%PDF-` header.
    // Inputs lacking `%PDF-` fail immediately at `lopdf::parser::header` as
    // `UnreadableDocument` before reading any XRef or object.
    let Some(pdf_offset) = bytes.windows(5).position(|w| w == b"%PDF-") else {
        return Ok(());
    };
    let slice = &bytes[pdf_offset..];
    let tail = find_tail_xref_markers(slice);
    let mut state = PreflightState {
        tail,
        ..PreflightState::default()
    };
    state.scan(slice)?;
    state.verify_collected(slice)
}

#[derive(Default)]
struct PreflightState {
    indirect_objects: usize,
    stream_count: usize,
    xref_sections: usize,
    prev_links: usize,
    xrefstm_links: usize,

    encrypt_status: EncryptStatus,
    has_overlapping_objs: bool,
    has_unvalidated_xref_stream: bool,

    in_obj: Option<((u32, u16), usize)>,
    obj_token_count: usize,
    obj_single_int: Option<usize>,

    tail: TailXrefMarkers,
    /// Maps `(obj_num, gen_num)` to `Some((value, obj_start))` when defined
    /// exactly once as a single non-negative direct integer, or `None` once
    /// poisoned by any duplicate, unclosed, or non-integer definition.
    direct_int_objects: HashMap<(u32, u16), Option<(usize, usize)>>,
    stream_intervals: Vec<ByteInterval>,
    string_intervals: Vec<ByteInterval>,
    pending_indirect_streams: Vec<PendingIndirectStream>,
    pending_xref_streams: Vec<PendingXRefStream>,
    obj_ranges: Vec<ObjRange>,
    xref: XrefCollector,

    // Small sliding window of recent numeric tokens for recognizing `N G obj`
    // and `/Length N G R`.
    prev2_int: Option<(u64, usize)>,
    prev1_int: Option<(u64, usize)>,

    // Dict nesting depth and top-level dict `/Length`, `/Type /XRef`, and
    // trailer `/Encrypt` tracking.
    dict_depth: usize,
    last_dict_length: Option<ParsedLength>,
    last_dict_xref_span: Option<(usize, usize)>,
    pending_length: PendingLength,
    expect_next: ExpectNext,
    cur_dict: TopDictState,
}

impl PreflightState {
    fn scan(&mut self, bytes: &[u8]) -> Result<(), ConvertError> {
        let mut pos = 0usize;
        let len = bytes.len();

        while pos < len {
            pos = skip_ws_and_comments(bytes, pos);
            if pos >= len {
                break;
            }

            let b = bytes[pos];
            if self.expect_next == ExpectNext::TrailerDict
                && !(b == b'<' && pos + 1 < len && bytes[pos + 1] == b'<')
            {
                self.expect_next = ExpectNext::None;
            }
            if let Some(next_pos) = self.scan_delimited(bytes, pos, b)? {
                pos = next_pos;
                continue;
            }

            // Regular token (number or keyword)
            let tok_start = pos;
            pos = scan_regular_token_end(bytes, pos);
            let token = &bytes[tok_start..pos];
            if self.expect_next == ExpectNext::TypeName {
                self.expect_next = ExpectNext::None;
            }

            // Handle `/Length` value tracking when inside a depth-1 dictionary.
            if self.pending_length != PendingLength::None
                && self.handle_length_token(token, tok_start)
            {
                continue;
            }

            if let Some(val) = parse_nonneg_u64(token) {
                if self.in_obj.is_some() {
                    self.obj_token_count = self.obj_token_count.saturating_add(1);
                    self.obj_single_int = if self.obj_token_count == 1 {
                        usize::try_from(val).ok()
                    } else {
                        None
                    };
                }
                self.shift_int_window((val, tok_start));
                continue;
            }

            pos = self.handle_keyword(bytes, token, pos)?;
            self.clear_int_window();
        }

        if let Some((unclosed_id, _)) = self.in_obj.take() {
            self.direct_int_objects.insert(unclosed_id, None);
        }
        if self.cur_dict.is_trailer_or_xref_encrypted() {
            self.encrypt_status.mark_trailer();
        }

        Ok(())
    }

    fn scan_delimited(
        &mut self,
        bytes: &[u8],
        pos: usize,
        b: u8,
    ) -> Result<Option<usize>, ConvertError> {
        let len = bytes.len();
        match b {
            b'(' => self.scan_string_token(bytes, pos, true).map(Some),
            b'<' if pos + 1 < len && bytes[pos + 1] == b'<' => {
                self.enter_dict(pos);
                Ok(Some(pos + 2))
            }
            b'<' => self.scan_string_token(bytes, pos, false).map(Some),
            b'>' if pos + 1 < len && bytes[pos + 1] == b'>' => {
                self.exit_dict(pos + 2);
                Ok(Some(pos + 2))
            }
            // Array, PostScript procedure, or stray delimiter `[` `]` `>` `)` `{` `}`
            b'[' | b']' | b'>' | b')' | b'{' | b'}' => {
                self.finalize_pending_length();
                self.clear_int_window();
                self.expect_next = ExpectNext::None;
                self.record_obj_non_int_token();
                Ok(Some(pos + 1))
            }
            // Name `/...`
            b'/' => {
                let start = pos + 1;
                let next_pos = scan_regular_token_end(bytes, start);
                self.handle_name(&bytes[start..next_pos])?;
                Ok(Some(next_pos))
            }
            _ => Ok(None),
        }
    }

    fn scan_string_token(
        &mut self,
        bytes: &[u8],
        pos: usize,
        is_literal: bool,
    ) -> Result<usize, ConvertError> {
        let kind = if is_literal { "literal" } else { "hex" };
        if self.in_obj.is_none() && self.dict_depth == 0 {
            return Err(preflight_limit(format!(
                "PDF {kind} string is not allowed outside an object or dictionary"
            )));
        }
        let next_pos = if is_literal {
            skip_literal_string(bytes, pos)
        } else {
            skip_hex_string(bytes, pos)
        };
        let Some(next_pos) = next_pos else {
            return Err(preflight_limit(format!(
                "PDF contains an unterminated {kind} string"
            )));
        };
        self.check_string_interval(bytes, pos, next_pos)?;
        self.string_intervals.push(ByteInterval {
            start: pos,
            end: next_pos,
        });
        self.clear_int_window();
        if self.pending_length != PendingLength::None {
            self.invalidate_length_value();
        }
        self.expect_next = ExpectNext::None;
        self.record_obj_non_int_token();
        Ok(next_pos)
    }

    fn enter_dict(&mut self, pos: usize) {
        if self.dict_depth == 0 {
            self.last_dict_length = None;
            self.last_dict_xref_span = None;
            let kind = if self.expect_next == ExpectNext::TrailerDict {
                TopDictKind::Trailer
            } else {
                TopDictKind::Normal
            };
            self.cur_dict = TopDictState {
                start: Some(pos),
                kind,
                has_encrypt: false,
            };
        } else if self.pending_length != PendingLength::None {
            self.invalidate_length_value();
        }
        self.expect_next = ExpectNext::None;
        self.dict_depth = self.dict_depth.saturating_add(1);
        self.clear_int_window();
        self.pending_length = PendingLength::None;
        self.record_obj_non_int_token();
    }

    fn exit_dict(&mut self, end_pos: usize) {
        self.finalize_pending_length();
        if self.dict_depth == 1 {
            if self.cur_dict.is_trailer_or_xref_encrypted() {
                self.encrypt_status.mark_trailer();
            }
            self.last_dict_xref_span = if self.cur_dict.kind == TopDictKind::XRef {
                self.cur_dict.start.map(|start| (start, end_pos))
            } else {
                None
            };
            self.cur_dict = TopDictState::default();
        }
        self.dict_depth = self.dict_depth.saturating_sub(1);
        self.clear_int_window();
        self.expect_next = ExpectNext::None;
        self.record_obj_non_int_token();
    }

    fn handle_name(&mut self, raw_name: &[u8]) -> Result<(), ConvertError> {
        self.finalize_pending_length();
        let decoded = decode_pdf_name(raw_name);
        let name = decoded.as_ref();

        if self.expect_next == ExpectNext::TypeName {
            self.expect_next = ExpectNext::None;
            if name == b"XRef" {
                if self.dict_depth == 1 {
                    self.cur_dict.kind = TopDictKind::XRef;
                }
                self.xref_sections += 1;
                if self.xref_sections > MAX_PDF_XREF_SECTIONS {
                    return Err(preflight_limit(format!(
                        "PDF XRef sections exceeded {MAX_PDF_XREF_SECTIONS} limit"
                    )));
                }
            } else if name == b"Type" && self.dict_depth == 1 {
                self.expect_next = ExpectNext::TypeName;
            }
        } else if name == b"Type" && self.dict_depth == 1 {
            self.expect_next = ExpectNext::TypeName;
        } else if name == b"Length" && self.dict_depth == 1 {
            self.pending_length = PendingLength::ExpectValue;
        } else if name == b"Prev" {
            self.prev_links += 1;
            if self.prev_links > MAX_PDF_XREF_SECTIONS {
                return Err(preflight_limit(format!(
                    "PDF XRef /Prev chain exceeded {MAX_PDF_XREF_SECTIONS} sections"
                )));
            }
        } else if name == b"XRefStm" {
            self.xrefstm_links += 1;
            if self.xrefstm_links > MAX_PDF_XREF_SECTIONS {
                return Err(preflight_limit(format!(
                    "PDF /XRefStm chain exceeded {MAX_PDF_XREF_SECTIONS} sections"
                )));
            }
        } else if name == b"Encrypt" {
            self.encrypt_status.mark_name_seen();
            if self.dict_depth == 1 {
                self.cur_dict.has_encrypt = true;
            }
        }

        self.clear_int_window();
        self.record_obj_non_int_token();
        Ok(())
    }

    fn handle_length_token(&mut self, token: &[u8], tok_start: usize) -> bool {
        if let Some(val) = parse_nonneg_u64(token) {
            match self.pending_length {
                PendingLength::ExpectValue => self.pending_length = PendingLength::OneInt(val),
                PendingLength::OneInt(first) => {
                    self.pending_length = PendingLength::TwoInts(first, val);
                }
                PendingLength::TwoInts(_, _) => self.invalidate_length_value(),
                PendingLength::None => {}
            }
            self.shift_int_window((val, tok_start));
            self.record_obj_non_int_token();
            return true;
        }
        if token == b"R"
            && let PendingLength::TwoInts(obj_num, gen_num) = self.pending_length
        {
            let parsed = match (u32::try_from(obj_num), u16::try_from(gen_num)) {
                (Ok(o), Ok(g)) => ParsedLength::IndirectRef((o, g)),
                _ => ParsedLength::Invalid,
            };
            self.last_dict_length = Some(parsed);
            self.pending_length = PendingLength::None;
            self.clear_int_window();
            self.record_obj_non_int_token();
            return true;
        }
        // Non-integer value (including `Object::Real` like `100.0`, negative
        // integers, booleans, or malformed values) is disallowed as `/Length`.
        if matches!(self.pending_length, PendingLength::OneInt(_)) {
            // Single integer was already parsed; this token starts the next entry.
            self.finalize_pending_length();
        } else {
            self.invalidate_length_value();
        }
        false
    }

    fn handle_keyword(
        &mut self,
        bytes: &[u8],
        token: &[u8],
        mut pos: usize,
    ) -> Result<usize, ConvertError> {
        match token {
            b"obj" => {
                if let (Some((obj_num, obj_start)), Some((gen_num, _))) =
                    (self.prev2_int, self.prev1_int)
                    && let (Ok(o), Ok(g)) = (u32::try_from(obj_num), u16::try_from(gen_num))
                {
                    self.indirect_objects += 1;
                    if self.indirect_objects > MAX_PDF_INDIRECT_OBJECTS {
                        return Err(preflight_limit(format!(
                            "PDF indirect objects exceeded {MAX_PDF_INDIRECT_OBJECTS} limit"
                        )));
                    }
                    if let Some((prev_id, _)) = self.in_obj {
                        self.has_overlapping_objs = true;
                        self.direct_int_objects.insert(prev_id, None);
                    }
                    if self.direct_int_objects.contains_key(&(o, g)) {
                        self.direct_int_objects.insert((o, g), None);
                    }
                    self.in_obj = Some(((o, g), obj_start));
                    self.obj_token_count = 0;
                    self.obj_single_int = None;
                    self.dict_depth = 0;
                    self.last_dict_length = None;
                    self.last_dict_xref_span = None;
                    self.cur_dict = TopDictState::default();
                }
            }
            b"endobj" => {
                if let Some((obj_id, obj_start)) = self.in_obj.take() {
                    self.obj_ranges.push(ObjRange {
                        start: obj_start,
                        end: pos,
                    });
                    if self.obj_token_count == 1
                        && let Some(val) = self.obj_single_int
                        && !self.direct_int_objects.contains_key(&obj_id)
                    {
                        self.direct_int_objects
                            .insert(obj_id, Some((val, obj_start)));
                    } else {
                        self.direct_int_objects.insert(obj_id, None);
                    }
                }
                self.obj_token_count = 0;
                self.obj_single_int = None;
                self.dict_depth = 0;
                self.last_dict_length = None;
                self.last_dict_xref_span = None;
            }
            b"stream" => {
                pos = self.handle_stream_keyword(bytes, pos)?;
            }
            b"xref" => {
                self.xref_sections += 1;
                if self.xref_sections > MAX_PDF_XREF_SECTIONS {
                    return Err(preflight_limit(format!(
                        "PDF XRef sections exceeded {MAX_PDF_XREF_SECTIONS} limit"
                    )));
                }
                pos = parse_xref_table_offsets(bytes, pos, &mut self.xref)?;
            }
            b"trailer" => {
                if self.dict_depth == 0 {
                    self.expect_next = ExpectNext::TrailerDict;
                }
                self.record_obj_non_int_token();
            }
            _ => self.record_obj_non_int_token(),
        }
        Ok(pos)
    }

    fn handle_stream_keyword(&mut self, bytes: &[u8], pos: usize) -> Result<usize, ConvertError> {
        let len = bytes.len();
        self.stream_count += 1;
        if self.stream_count > MAX_PDF_STREAMS {
            return Err(preflight_limit(format!(
                "PDF top-level streams exceeded {MAX_PDF_STREAMS} limit"
            )));
        }
        self.record_obj_non_int_token();

        // Per PDF 1.7 §7.3.8.1, `stream` is followed by CRLF or LF
        // (ignoring optional horizontal spaces before EOL, matching lopdf).
        let xref_dict_span = self.last_dict_xref_span.take();
        let data_start = skip_stream_eol(bytes, pos);
        let next_pos = match self.last_dict_length {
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
                if let Some((dict_start, dict_end)) = xref_dict_span {
                    self.pending_xref_streams.push(PendingXRefStream {
                        dict_start,
                        dict_end,
                        data_start,
                        data_end,
                    });
                }
                if let Some(after_endstream) = match_endstream_at(bytes, data_end) {
                    self.stream_intervals.push(ByteInterval {
                        start: data_start,
                        end: data_end,
                    });
                    after_endstream
                } else if let Some((found_end, after_endstream)) =
                    find_next_endstream(bytes, data_start)
                {
                    self.stream_intervals.push(ByteInterval {
                        start: data_start,
                        end: found_end,
                    });
                    after_endstream
                } else {
                    data_end
                }
            }
            Some(ParsedLength::IndirectRef(ref_id)) => {
                if xref_dict_span.is_some() {
                    self.has_unvalidated_xref_stream = true;
                }
                self.pending_indirect_streams
                    .push(PendingIndirectStream { ref_id, data_start });
                if let Some((_, after_endstream)) = find_next_endstream(bytes, data_start) {
                    after_endstream
                } else {
                    len
                }
            }
            Some(ParsedLength::Invalid) | None => {
                return Err(preflight_limit(
                    "PDF stream has a missing or non-integer /Length entry".to_owned(),
                ));
            }
        };
        self.last_dict_length = None;
        Ok(next_pos)
    }

    fn verify_collected(mut self, slice: &[u8]) -> Result<(), ConvertError> {
        let mut xref_budget = XRefDecompressBudget {
            remaining: MAX_PDF_DECOMPRESSED_BYTES,
        };
        for pending in std::mem::take(&mut self.pending_xref_streams) {
            let dict_bytes = &slice[pending.dict_start..pending.dict_end];
            let raw_payload = &slice[pending.data_start..pending.data_end];
            if !decode_xref_stream_into(dict_bytes, raw_payload, &mut xref_budget, &mut self.xref)?
            {
                self.has_unvalidated_xref_stream = true;
            }
        }

        self.resolve_indirect_streams(slice)?;
        self.verify_stream_and_string_intervals()?;
        let sorted_xref_offsets = self.verify_xref_normal_offsets()?;

        if self.encrypt_status.seen_any()
            && (self.has_overlapping_objs
                || xref_overlaps_obj_ranges(&sorted_xref_offsets, &self.obj_ranges))
        {
            return Err(preflight_limit(
                "Encrypted PDF contains overlapping indirect object definitions".to_owned(),
            ));
        }

        // Fast-reject encrypted PDFs before `lopdf::Document::load_mem_with_options`
        // runs `load_encrypted_document` (matching `pdf.rs`'s `UnreadableDocument`
        // contract for encrypted documents).
        if self.encrypt_status == EncryptStatus::Trailer {
            return Err(ConvertError::Invalid {
                reason: ConvertInvalidReason::UnreadableDocument,
                detail: "PDF is encrypted and cannot be read without a key".to_owned(),
                fix: "Supply an unencrypted PDF or decrypt it before converting.".to_owned(),
            });
        }

        Ok(())
    }

    fn resolve_indirect_streams(&mut self, slice: &[u8]) -> Result<(), ConvertError> {
        let len = slice.len();
        for pending in std::mem::take(&mut self.pending_indirect_streams) {
            if self.has_unvalidated_xref_stream {
                return Err(preflight_limit(format!(
                    "PDF stream indirect /Length {} {} R cannot be validated with an unreadable /Type /XRef stream",
                    pending.ref_id.0, pending.ref_id.1
                )));
            }
            let Some(&Some((resolved_len, obj_start))) =
                self.direct_int_objects.get(&pending.ref_id)
            else {
                return Err(preflight_limit(format!(
                    "PDF stream indirect /Length {} {} R does not resolve to a unique top-level integer object",
                    pending.ref_id.0, pending.ref_id.1
                )));
            };
            let matches_xref = matches!(
                self.xref.id_status.get(&pending.ref_id.0),
                Some(&XrefIdStatus::SingleNormal { offset, generation })
                    if generation == pending.ref_id.1
                        && offset <= obj_start
                        && slice
                            .get(offset..obj_start)
                            .is_some_and(|ws| ws.iter().all(u8::is_ascii_whitespace))
            );
            if !matches_xref {
                return Err(preflight_limit(format!(
                    "PDF stream indirect /Length {} {} R XRef entry does not match top-level integer object offset",
                    pending.ref_id.0, pending.ref_id.1
                )));
            }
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
            self.stream_intervals.push(ByteInterval {
                start: pending.data_start,
                end: data_end,
            });
        }
        Ok(())
    }

    fn verify_stream_and_string_intervals(&mut self) -> Result<(), ConvertError> {
        self.stream_intervals
            .sort_unstable_by_key(|interval| (interval.start, interval.end));
        for pair in self.stream_intervals.windows(2) {
            if pair[0].end > pair[1].start {
                return Err(preflight_limit(
                    "PDF contains overlapping top-level stream byte ranges".to_owned(),
                ));
            }
        }

        self.string_intervals
            .sort_unstable_by_key(|interval| (interval.start, interval.end));
        if let Some(sx_target) = self.tail.startxref_target {
            if offset_inside_any_interval(sx_target, &self.stream_intervals) {
                return Err(preflight_limit(
                    "PDF startxref offset points inside a stream payload".to_owned(),
                ));
            }
            if offset_inside_any_interval(sx_target, &self.string_intervals) {
                return Err(preflight_limit(
                    "PDF startxref offset points inside a string literal".to_owned(),
                ));
            }
        }
        Ok(())
    }

    fn verify_xref_normal_offsets(&self) -> Result<Vec<usize>, ConvertError> {
        let mut sorted_xref_offsets = Vec::with_capacity(self.xref.normal_entries.len());
        let mut offset_owner: HashMap<usize, u32> =
            HashMap::with_capacity(self.xref.normal_entries.len());
        for &(obj_id, offset) in &self.xref.normal_entries {
            if let Some(&prev_id) = offset_owner.get(&offset) {
                if prev_id != obj_id {
                    return Err(preflight_limit(
                        "PDF XRef table contains duplicate offsets for distinct objects".to_owned(),
                    ));
                }
            } else {
                offset_owner.insert(offset, obj_id);
            }
            if offset_inside_any_interval(offset, &self.stream_intervals) {
                return Err(preflight_limit(
                    "PDF XRef entry points inside another stream payload".to_owned(),
                ));
            }
            if offset_inside_any_interval(offset, &self.string_intervals) {
                return Err(preflight_limit(
                    "PDF XRef entry points inside a string literal".to_owned(),
                ));
            }
            sorted_xref_offsets.push(offset);
        }
        sorted_xref_offsets.sort_unstable();
        sorted_xref_offsets.dedup();
        Ok(sorted_xref_offsets)
    }

    fn record_obj_non_int_token(&mut self) {
        if self.in_obj.is_some() {
            self.obj_token_count = self.obj_token_count.saturating_add(1);
            self.obj_single_int = None;
        }
    }

    fn invalidate_length_value(&mut self) {
        self.last_dict_length = Some(ParsedLength::Invalid);
        self.pending_length = PendingLength::None;
    }

    fn finalize_pending_length(&mut self) {
        match self.pending_length {
            PendingLength::None => return,
            PendingLength::OneInt(val) => {
                self.last_dict_length = Some(
                    usize::try_from(val).map_or(ParsedLength::Invalid, ParsedLength::DirectInt),
                );
            }
            PendingLength::ExpectValue | PendingLength::TwoInts(_, _) => {
                self.last_dict_length = Some(ParsedLength::Invalid);
            }
        }
        self.pending_length = PendingLength::None;
    }

    fn check_string_interval(
        &self,
        bytes: &[u8],
        start: usize,
        end: usize,
    ) -> Result<(), ConvertError> {
        if let Some(sx) = self.tail.startxref_pos
            && start <= sx
            && end > sx
        {
            return Err(preflight_limit(
                "PDF string spans past startxref".to_owned(),
            ));
        }
        if let Some(eof) = self.tail.eof_pos
            && start <= eof
            && end > eof
        {
            return Err(preflight_limit("PDF string spans past %%EOF".to_owned()));
        }
        if end > start + 2 && contains_line_start_obj_header(&bytes[start + 1..end - 1]) {
            return Err(preflight_limit(
                "PDF string contains embedded indirect object header".to_owned(),
            ));
        }
        Ok(())
    }

    fn shift_int_window(&mut self, val: (u64, usize)) {
        self.prev2_int = self.prev1_int;
        self.prev1_int = Some(val);
    }

    fn clear_int_window(&mut self) {
        self.prev2_int = None;
        self.prev1_int = None;
    }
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

fn offset_inside_any_interval(offset: usize, intervals: &[ByteInterval]) -> bool {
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

pub(super) fn preflight_limit(detail: String) -> ConvertError {
    ConvertError::Invalid {
        reason: ConvertInvalidReason::LimitExceeded,
        detail,
        fix: "Supply a smaller or well-formed PDF within safety limits.".to_owned(),
    }
}
