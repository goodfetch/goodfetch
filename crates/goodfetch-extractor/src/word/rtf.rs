//! Clean-room bounded Rich Text Format (`.rtf`) parser (spec #4854).
//!
//! Zero external `rtf-parser` crate, zero panics, strictly `O(N)` scanning,
//! guaranteed cursor progress on every loop iteration, bounded `\bin<N>`
//! binary skipping with typed refusal on negative/overflowing/truncated runs,
//! bounded group nesting depth, `\ansicpg` codepage decoding via
//! [`crate::bounded_io::decode_text_bytes`], `\u<N>` Unicode escapes (with
//! UTF-16 surrogate pairs and `\uc<K>` fallback skipping), `\stylesheet` +
//! `\outlinelevel` headings, `\info` metadata, and `\intbl`/`\cell`/`\row`
//! Markdown + structured tables.

use std::collections::BTreeMap;

use encoding_rs::{Encoding, MACINTOSH, WINDOWS_1252};
use goodfetch_protocol::convert::ConvertEncodingSource;
use goodfetch_protocol::page::Table;

use crate::bounded_io::{
    ExpansionBudget, decode_text_bytes, limit_exceeded_error, unreadable_document_error,
};
use crate::convert_error::ConvertError;
use crate::whitespace::collapsed;

use super::render::{MAX_TOTAL_TABLE_CELLS, WordDocumentBuilder, heading_level_from_style_name};
use super::rtf_tables::{
    InfoField, RtfDest, codepage_to_encoding, decode_hex_nibble, destination_for_word,
    info_field_for_word, skip_ascii_ws, starts_with_rtf_header,
};
use super::{ParsedWordDocument, RTF_CONTENT_TYPE};

const MAX_RTF_DEPTH: usize = 128;
const MAX_RTF_UC_SKIP: usize = 64;
const MAX_CONTROL_WORD_LEN: usize = 64;
const MAX_STYLE_ENTRIES: usize = 4_096;

#[derive(Clone, Copy, Debug)]
struct GroupState {
    dest: RtfDest,
    uc: usize,
    just_opened: bool,
}

#[derive(Default)]
struct StyleEntryScratch {
    style_id: Option<i32>,
    outline_level: Option<u8>,
    name: String,
}

/// Parses an `.rtf` byte slice into a [`ParsedWordDocument`] within `budget`.
pub(super) fn parse_rtf(
    bytes: &[u8],
    budget: &mut ExpansionBudget,
    forced_encoding: Option<&'static Encoding>,
    declared_charset: Option<&str>,
) -> Result<ParsedWordDocument, ConvertError> {
    let start = skip_ascii_ws(bytes, 0);
    if !starts_with_rtf_header(&bytes[start..]) {
        return Err(unreadable_document_error(
            "input does not begin with a valid RTF header (`{\\rtf`)".to_owned(),
        ));
    }

    budget.reserve_bytes(bytes.len())?;

    let header_encoding = declared_charset.and_then(|c| Encoding::for_label(c.trim().as_bytes()));
    let (initial_encoding, initial_source, encoding_locked) =
        match (forced_encoding, header_encoding) {
            (Some(enc), _) => (enc, ConvertEncodingSource::Forced, true),
            (None, Some(enc)) => (enc, ConvertEncodingSource::Header, true),
            (None, None) => (WINDOWS_1252, ConvertEncodingSource::Meta, false),
        };

    let mut parser = RtfParser {
        bytes,
        pos: start,
        max_bin_skip: budget.limits().max_member_bytes,
        stack: Vec::new(),
        active_encoding: initial_encoding,
        encoding_source: initial_source,
        encoding_locked,
        style_headings: BTreeMap::new(),
        style_scratch: StyleEntryScratch::default(),
        info_scratch: String::new(),
        raw_byte_run: Vec::new(),
        pending_high_surrogate: None,
        skip_fallback_chars: 0,
        para_buf: String::new(),
        para_heading: None,
        in_table_para: false,
        row_is_header: false,
        current_row: Vec::new(),
        table_header_rows: Vec::new(),
        table_body_rows: Vec::new(),
        total_cells_seen: 0,
        builder: WordDocumentBuilder::new(RTF_CONTENT_TYPE, budget),
    };

    parser.run()?;
    parser
        .builder
        .set_encoding(parser.active_encoding.name(), parser.encoding_source);
    Ok(parser.builder.finish())
}

struct RtfParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    max_bin_skip: usize,
    stack: Vec<GroupState>,
    active_encoding: &'static Encoding,
    encoding_source: ConvertEncodingSource,
    encoding_locked: bool,
    style_headings: BTreeMap<i32, u8>,
    style_scratch: StyleEntryScratch,
    info_scratch: String,
    raw_byte_run: Vec<u8>,
    pending_high_surrogate: Option<u16>,
    skip_fallback_chars: usize,
    para_buf: String,
    para_heading: Option<u8>,
    in_table_para: bool,
    row_is_header: bool,
    current_row: Vec<String>,
    table_header_rows: Vec<Vec<String>>,
    table_body_rows: Vec<Vec<String>>,
    total_cells_seen: usize,
    builder: WordDocumentBuilder,
}

impl RtfParser<'_> {
    fn current_state(&self) -> GroupState {
        self.stack.last().copied().unwrap_or(GroupState {
            dest: RtfDest::Body,
            uc: 1,
            just_opened: false,
        })
    }

    fn current_dest(&self) -> RtfDest {
        self.current_state().dest
    }

    fn run(&mut self) -> Result<(), ConvertError> {
        let mut saw_root_group = false;

        while self.pos < self.bytes.len() {
            let prev_pos = self.pos;
            let byte = self.bytes[self.pos];

            match byte {
                b'{' => {
                    self.flush_raw_bytes()?;
                    self.pos += 1;
                    saw_root_group = true;
                    self.open_group()?;
                }
                b'}' => {
                    self.flush_raw_bytes()?;
                    self.pos += 1;
                    self.close_group()?;
                    if self.stack.is_empty() {
                        let rest = skip_ascii_ws(self.bytes, self.pos);
                        if rest < self.bytes.len() && self.bytes[rest] != 0 {
                            return Err(unreadable_document_error(
                                "RTF contains unexpected trailing content after root group"
                                    .to_owned(),
                            ));
                        }
                        self.pos = self.bytes.len();
                    }
                }
                b'\r' | b'\n' => {
                    self.pos += 1;
                }
                b'\\' => {
                    self.handle_backslash()?;
                }
                other => {
                    self.pos += 1;
                    if let Some(top) = self.stack.last_mut() {
                        top.just_opened = false;
                    }
                    if self.skip_fallback_chars > 0 {
                        self.skip_fallback_chars -= 1;
                    } else {
                        self.pending_high_surrogate = None;
                        self.push_encoded_byte(other);
                    }
                }
            }

            if self.pos <= prev_pos {
                return Err(unreadable_document_error(
                    "RTF parser halted on non-advancing token".to_owned(),
                ));
            }
        }

        if !saw_root_group || !self.stack.is_empty() {
            return Err(unreadable_document_error(
                "RTF document ended with unclosed group brace(s)".to_owned(),
            ));
        }

        self.flush_raw_bytes()?;
        self.flush_remaining_content()
    }

    fn open_group(&mut self) -> Result<(), ConvertError> {
        if self.stack.len() >= MAX_RTF_DEPTH {
            return Err(limit_exceeded_error(format!(
                "RTF group nesting depth exceeded limit ({MAX_RTF_DEPTH})"
            )));
        }
        let parent = self.current_state();
        let child_dest = match parent.dest {
            RtfDest::Stylesheet => {
                self.style_scratch = StyleEntryScratch::default();
                RtfDest::StyleEntry
            }
            RtfDest::Info => {
                self.info_scratch.clear();
                RtfDest::Info
            }
            other => other,
        };
        if let Some(top) = self.stack.last_mut() {
            top.just_opened = false;
        }
        self.stack.push(GroupState {
            dest: child_dest,
            uc: parent.uc,
            just_opened: true,
        });
        Ok(())
    }

    fn close_group(&mut self) -> Result<(), ConvertError> {
        let Some(closed) = self.stack.pop() else {
            return Err(unreadable_document_error(
                "RTF contains unmatched closing brace `}`".to_owned(),
            ));
        };
        self.pending_high_surrogate = None;
        self.skip_fallback_chars = 0;

        match closed.dest {
            RtfDest::StyleEntry if self.current_dest() != RtfDest::StyleEntry => {
                self.commit_style_entry();
            }
            RtfDest::InfoText(field) if self.current_dest() != RtfDest::InfoText(field) => {
                let val = std::mem::take(&mut self.info_scratch);
                match field {
                    InfoField::Title => self.builder.set_title(&val),
                    InfoField::Author => self.builder.insert_meta("author", &val),
                    InfoField::Subject => self.builder.insert_meta("subject", &val),
                    InfoField::Description => self.builder.set_description(&val),
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn commit_style_entry(&mut self) {
        if self.style_headings.len() >= MAX_STYLE_ENTRIES {
            self.style_scratch = StyleEntryScratch::default();
            return;
        }
        let scratch = std::mem::take(&mut self.style_scratch);
        let Some(id) = scratch.style_id else {
            return;
        };
        let clean_name = scratch.name.trim().trim_end_matches(';').trim();
        let level = scratch
            .outline_level
            .or_else(|| heading_level_from_style_name(clean_name));
        if let Some(level) = level {
            self.style_headings.insert(id, level);
        }
    }

    fn handle_backslash(&mut self) -> Result<(), ConvertError> {
        self.pos += 1;
        let Some(&next) = self.bytes.get(self.pos) else {
            return Err(unreadable_document_error(
                "RTF ended immediately after escape backslash".to_owned(),
            ));
        };

        if next.is_ascii_alphabetic() {
            return self.handle_control_word();
        }

        self.pos += 1;
        let was_just_opened = self.stack.last().is_some_and(|g| g.just_opened);
        if let Some(top) = self.stack.last_mut() {
            top.just_opened = false;
        }

        match next {
            b'*' => {
                if was_just_opened && let Some(top) = self.stack.last_mut() {
                    top.dest = RtfDest::Skip;
                }
            }
            b'\'' => {
                let hex = self.bytes.get(self.pos..self.pos + 2).ok_or_else(|| {
                    unreadable_document_error("RTF hex escape `\\'` is truncated".to_owned())
                })?;
                let hi = decode_hex_nibble(hex[0])?;
                let lo = decode_hex_nibble(hex[1])?;
                self.pos += 2;
                let value = (hi << 4) | lo;
                if self.skip_fallback_chars > 0 {
                    self.skip_fallback_chars -= 1;
                } else {
                    self.pending_high_surrogate = None;
                    self.push_encoded_byte(value);
                }
            }
            b'\\' | b'{' | b'}' => {
                if self.skip_fallback_chars > 0 {
                    self.skip_fallback_chars -= 1;
                } else {
                    self.flush_raw_bytes()?;
                    self.pending_high_surrogate = None;
                    self.emit_char(char::from(next));
                }
            }
            b'~' => self.emit_special_char('\u{00A0}')?,
            b'_' => self.emit_special_char('-')?,
            b'\r' | b'\n' => {
                self.flush_raw_bytes()?;
                self.pending_high_surrogate = None;
                if self.current_dest() == RtfDest::Body {
                    self.handle_par()?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_control_word(&mut self) -> Result<(), ConvertError> {
        let word_start = self.pos;
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_alphabetic() {
            self.pos += 1;
            if self.pos - word_start > MAX_CONTROL_WORD_LEN {
                return Err(unreadable_document_error(
                    "RTF control word exceeded maximum length".to_owned(),
                ));
            }
        }
        let word = &self.bytes[word_start..self.pos];
        let param = self.parse_optional_param()?;

        if self.bytes.get(self.pos) == Some(&b' ') {
            self.pos += 1;
        }

        let was_just_opened = self.stack.last().is_some_and(|g| g.just_opened);
        if let Some(top) = self.stack.last_mut() {
            top.just_opened = false;
        }

        if word == b"bin" {
            return self.handle_bin_skip(param);
        }

        if word == b"uc" {
            let count = param.unwrap_or(1);
            if count < 0 {
                return Err(unreadable_document_error(format!(
                    "RTF `\\uc` parameter must be non-negative (found {count})"
                )));
            }
            let clamped = usize::try_from(count)
                .unwrap_or(MAX_RTF_UC_SKIP)
                .min(MAX_RTF_UC_SKIP);
            if let Some(top) = self.stack.last_mut() {
                top.uc = clamped;
            }
            return Ok(());
        }

        if self.current_dest() == RtfDest::Skip {
            return Ok(());
        }

        if was_just_opened && self.try_enter_destination(word) {
            return Ok(());
        }

        self.dispatch_control_word(word, param)
    }

    fn parse_optional_param(&mut self) -> Result<Option<i64>, ConvertError> {
        let start = self.pos;
        let negative = if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
            true
        } else {
            false
        };
        let digits_start = self.pos;
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        if self.pos == digits_start {
            self.pos = start;
            return Ok(None);
        }
        let mut value: i64 = 0;
        for &d in &self.bytes[digits_start..self.pos] {
            let digit = i64::from(d - b'0');
            value = value
                .checked_mul(10)
                .and_then(|v| v.checked_add(digit))
                .ok_or_else(|| {
                    limit_exceeded_error(
                        "RTF control word numeric parameter overflowed integer bounds".to_owned(),
                    )
                })?;
        }
        if negative {
            value = value.checked_neg().ok_or_else(|| {
                limit_exceeded_error(
                    "RTF control word numeric parameter overflowed integer bounds".to_owned(),
                )
            })?;
        }
        Ok(Some(value))
    }

    fn handle_bin_skip(&mut self, param: Option<i64>) -> Result<(), ConvertError> {
        let len_i64 = param.unwrap_or(0);
        if len_i64 < 0 {
            return Err(unreadable_document_error(format!(
                "RTF `\\bin` length must be non-negative (found {len_i64})"
            )));
        }
        let skip_len = usize::try_from(len_i64).map_err(|_| {
            limit_exceeded_error(format!(
                "RTF `\\bin` length ({len_i64}) exceeded supported size"
            ))
        })?;
        if skip_len > self.max_bin_skip {
            return Err(limit_exceeded_error(format!(
                "RTF `\\bin{skip_len}` exceeded binary skip limit ({} bytes)",
                self.max_bin_skip
            )));
        }
        let next = self.pos.checked_add(skip_len).ok_or_else(|| {
            limit_exceeded_error("RTF `\\bin` skip length overflowed input bounds".to_owned())
        })?;
        if next > self.bytes.len() {
            return Err(unreadable_document_error(format!(
                "RTF `\\bin{skip_len}` extends past end of input ({} bytes remaining)",
                self.bytes.len() - self.pos
            )));
        }
        self.pos = next;
        Ok(())
    }

    fn try_enter_destination(&mut self, word: &[u8]) -> bool {
        if self.current_dest() == RtfDest::Info {
            if let Some(field) = info_field_for_word(word) {
                if let Some(top) = self.stack.last_mut() {
                    top.dest = RtfDest::InfoText(field);
                }
                self.info_scratch.clear();
            } else if let Some(top) = self.stack.last_mut() {
                top.dest = RtfDest::Skip;
            }
            return true;
        }
        if let Some(dest) = destination_for_word(word) {
            if let Some(top) = self.stack.last_mut() {
                top.dest = dest;
            }
            return true;
        }
        false
    }

    fn dispatch_control_word(
        &mut self,
        word: &[u8],
        param: Option<i64>,
    ) -> Result<(), ConvertError> {
        let dest = self.current_dest();
        match word {
            b"ansicpg" => {
                if !self.encoding_locked
                    && let Some(cp) = param
                    && let Some(enc) = codepage_to_encoding(cp)
                {
                    self.flush_raw_bytes()?;
                    self.active_encoding = enc;
                    self.encoding_source = ConvertEncodingSource::Meta;
                }
            }
            b"mac" => {
                if !self.encoding_locked {
                    self.flush_raw_bytes()?;
                    self.active_encoding = MACINTOSH;
                    self.encoding_source = ConvertEncodingSource::Meta;
                }
            }
            b"u" => {
                self.flush_raw_bytes()?;
                if let Some(raw_val) = param {
                    self.handle_unicode_escape(raw_val)?;
                }
            }
            b"s" => {
                if let Some(id_i64) = param
                    && let Ok(id) = i32::try_from(id_i64)
                {
                    if dest == RtfDest::StyleEntry {
                        self.style_scratch.style_id = Some(id);
                    } else if dest == RtfDest::Body
                        && let Some(&level) = self.style_headings.get(&id)
                    {
                        self.para_heading = Some(level);
                    }
                }
            }
            b"outlinelevel" => {
                if let Some(lvl) = param
                    && (0..=8).contains(&lvl)
                {
                    let level = u8::try_from(lvl + 1).unwrap_or(6).min(6);
                    if dest == RtfDest::StyleEntry {
                        self.style_scratch.outline_level = Some(level);
                    } else if dest == RtfDest::Body {
                        self.para_heading = Some(level);
                    }
                }
            }
            // RTF `\pard` resets paragraph formatting properties.
            [b'p', b'a', b'r', b'd'] if dest == RtfDest::Body => {
                self.flush_raw_bytes()?;
                self.para_heading = None;
                self.in_table_para = false;
            }
            b"intbl" if dest == RtfDest::Body => self.in_table_para = true,
            b"trowd" if dest == RtfDest::Body => self.row_is_header = false,
            b"trhdr" if dest == RtfDest::Body => self.row_is_header = true,
            b"cell" | b"nestcell" if dest == RtfDest::Body => self.handle_cell()?,
            b"row" | b"nestrow" if dest == RtfDest::Body => self.handle_row()?,
            b"par" | b"sect" | b"page" if dest == RtfDest::Body => {
                self.flush_raw_bytes()?;
                self.pending_high_surrogate = None;
                self.handle_par()?;
            }
            b"line" if dest == RtfDest::Body => {
                self.emit_special_char(if self.in_table_para { ' ' } else { '\n' })?;
            }
            b"tab" if dest == RtfDest::Body => {
                self.emit_special_char(if self.in_table_para { ' ' } else { '\t' })?;
            }
            b"emdash" => self.emit_special_char('\u{2014}')?,
            b"endash" => self.emit_special_char('\u{2013}')?,
            b"lquote" => self.emit_special_char('\u{2018}')?,
            b"rquote" => self.emit_special_char('\u{2019}')?,
            b"ldblquote" => self.emit_special_char('\u{201C}')?,
            b"rdblquote" => self.emit_special_char('\u{201D}')?,
            b"bullet" => self.emit_special_char('\u{2022}')?,
            _ => {}
        }
        Ok(())
    }

    fn handle_cell(&mut self) -> Result<(), ConvertError> {
        self.flush_raw_bytes()?;
        self.pending_high_surrogate = None;
        self.push_table_cell()
    }

    fn handle_row(&mut self) -> Result<(), ConvertError> {
        self.flush_raw_bytes()?;
        self.pending_high_surrogate = None;
        if !self.para_buf.trim().is_empty() {
            self.push_table_cell()?;
        }
        let row = std::mem::take(&mut self.current_row);
        if !row.is_empty() {
            if self.row_is_header && self.table_body_rows.is_empty() {
                self.table_header_rows.push(row);
            } else {
                self.table_body_rows.push(row);
            }
        }
        self.row_is_header = false;
        Ok(())
    }

    fn push_table_cell(&mut self) -> Result<(), ConvertError> {
        self.total_cells_seen = self.total_cells_seen.saturating_add(1);
        if self.total_cells_seen > MAX_TOTAL_TABLE_CELLS {
            return Err(limit_exceeded_error(format!(
                "RTF table cell count exceeded limit ({MAX_TOTAL_TABLE_CELLS})"
            )));
        }
        let cell = collapsed(&self.para_buf);
        self.para_buf.clear();
        self.current_row.push(cell);
        Ok(())
    }

    fn emit_special_char(&mut self, ch: char) -> Result<(), ConvertError> {
        self.flush_raw_bytes()?;
        self.pending_high_surrogate = None;
        self.emit_char(ch);
        Ok(())
    }

    fn handle_unicode_escape(&mut self, raw_val: i64) -> Result<(), ConvertError> {
        if !(-32_768..=65_535).contains(&raw_val) {
            return Err(unreadable_document_error(format!(
                "RTF Unicode escape `\\u{raw_val}` is out of 16-bit range"
            )));
        }
        let unit = u16::try_from(raw_val.rem_euclid(65_536)).unwrap_or(0xFFFD);
        if (0xD800..=0xDBFF).contains(&unit) {
            self.pending_high_surrogate = Some(unit);
        } else if (0xDC00..=0xDFFF).contains(&unit)
            && let Some(hi) = self.pending_high_surrogate.take()
        {
            let scalar = 0x1_0000 + (((u32::from(hi) - 0xD800) << 10) | (u32::from(unit) - 0xDC00));
            let ch = char::from_u32(scalar).unwrap_or('\u{FFFD}');
            self.emit_char(ch);
        } else {
            self.pending_high_surrogate = None;
            let ch = char::from_u32(u32::from(unit)).unwrap_or('\u{FFFD}');
            self.emit_char(ch);
        }
        self.skip_fallback_chars = self.current_state().uc;
        Ok(())
    }

    fn push_encoded_byte(&mut self, byte: u8) {
        if matches!(
            self.current_dest(),
            RtfDest::Body | RtfDest::StyleEntry | RtfDest::InfoText(_)
        ) {
            self.raw_byte_run.push(byte);
        }
    }

    fn flush_raw_bytes(&mut self) -> Result<(), ConvertError> {
        if self.raw_byte_run.is_empty() {
            return Ok(());
        }
        let raw = std::mem::take(&mut self.raw_byte_run);
        let decoded = decode_text_bytes(&raw, Some(self.active_encoding), None)?;
        match self.current_dest() {
            RtfDest::Body => self.para_buf.push_str(&decoded.text),
            RtfDest::StyleEntry => self.style_scratch.name.push_str(&decoded.text),
            RtfDest::InfoText(_) => self.info_scratch.push_str(&decoded.text),
            RtfDest::Skip | RtfDest::Stylesheet | RtfDest::Info => {}
        }
        Ok(())
    }

    fn emit_char(&mut self, ch: char) {
        match self.current_dest() {
            RtfDest::Body => self.para_buf.push(ch),
            RtfDest::StyleEntry => self.style_scratch.name.push(ch),
            RtfDest::InfoText(_) => self.info_scratch.push(ch),
            RtfDest::Skip | RtfDest::Stylesheet | RtfDest::Info => {}
        }
    }

    fn handle_par(&mut self) -> Result<(), ConvertError> {
        if self.in_table_para {
            if !self.para_buf.is_empty() && !self.para_buf.ends_with(' ') {
                self.para_buf.push(' ');
            }
            return Ok(());
        }
        self.flush_active_table()?;
        let text = std::mem::take(&mut self.para_buf);
        if let Some(level) = self.para_heading {
            self.builder.push_heading(level, &text)
        } else {
            self.builder.push_paragraph(&text)
        }
    }

    fn flush_active_table(&mut self) -> Result<(), ConvertError> {
        if !self.current_row.is_empty() {
            let row = std::mem::take(&mut self.current_row);
            self.table_body_rows.push(row);
        }
        if !self.table_header_rows.is_empty() || !self.table_body_rows.is_empty() {
            let table = Table {
                caption: None,
                header_rows: std::mem::take(&mut self.table_header_rows),
                body_rows: std::mem::take(&mut self.table_body_rows),
            };
            self.builder.push_table(table)?;
        }
        Ok(())
    }

    fn flush_remaining_content(&mut self) -> Result<(), ConvertError> {
        if !self.para_buf.trim().is_empty() {
            if self.in_table_para {
                self.push_table_cell()?;
            } else {
                self.flush_active_table()?;
                let text = std::mem::take(&mut self.para_buf);
                if let Some(level) = self.para_heading {
                    self.builder.push_heading(level, &text)?;
                } else {
                    self.builder.push_paragraph(&text)?;
                }
            }
        }
        self.flush_active_table()
    }
}
