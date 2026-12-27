//! Clean-room bounded legacy Word 97–2003 (`.doc`, MS-DOC over CFB) parser
//! (spec #4854).
//!
//! Performs an `O(N)` CFB FAT/MiniFAT cycle and bounds preflight before opening
//! the compound file with `cfb`, parses the FIB (`FibBase`, `FibRgW`, `FibRgLw`,
//! `FibRgFcLcb`), rejects encrypted/obfuscated documents explicitly, decodes
//! the `0Table`/`1Table` `Clx` (`Prc`/`Pcdt`/`PlcPcd`) piece table for both
//! compressed Windows-1252 and UTF-16LE runs, reads `PlcfBtePapx`/`PapxFkp`
//! paragraph styles (`istd` headings and `sprmPFTtp` table row markers),
//! suppresses field instruction codes (`0x13..0x14`), and extracts tables and
//! optional `\x05SummaryInformation` metadata within ONE [`ExpansionBudget`].

use std::io::Cursor;

use encoding_rs::{UTF_16LE, WINDOWS_1252};
use goodfetch_protocol::convert::{
    ConvertEncodingSource, ConvertInvalidReason, DocumentOmission, DocumentOmissionReason,
};
use goodfetch_protocol::page::Table;

use crate::bounded_io::cfb::{CfbPreflightPolicy, preflight_cfb};
use crate::bounded_io::{
    ExpansionBudget, checked_capacity, limit_exceeded_error, read_bounded,
    unreadable_document_error,
};
use crate::convert_error::ConvertError;
use crate::whitespace::collapsed;

use super::doc_cfb::{
    PapxRun, le_u16, le_u32, lookup_papx, parse_papx_runs, parse_summary_information,
};
use super::render::{MAX_TOTAL_TABLE_CELLS, WordDocumentBuilder};
use super::{DOC_CONTENT_TYPE, ParsedWordDocument};

const WORD97_IDENT: u16 = 0xA5EC;
const WORD6_IDENT: u16 = 0xA5DC;
const FIB_FLAG_ENCRYPTED: u16 = 0x0100;
const FIB_FLAG_WHICH_TBL_STM: u16 = 0x0200;
const FIB_FLAG_OBFUSCATED: u16 = 0x8000;
const PIECE_COMPRESSED_BIT: u32 = 0x4000_0000;
const PIECE_FC_MASK: u32 = 0x3FFF_FFFF;

const FIB_IDX_PLCF_BTE_PAPX: usize = 13;
const FIB_IDX_CLX: usize = 33;

const MAX_PRC_ENTRIES: usize = 4_096;
const MAX_DOC_PIECES: usize = 250_000;
const MAX_FIELD_DEPTH: usize = 64;

/// Parses a legacy `.doc` byte slice into a [`ParsedWordDocument`] within ONE
/// [`ExpansionBudget`].
pub(super) fn parse_doc(
    bytes: &[u8],
    budget: &mut ExpansionBudget,
) -> Result<ParsedWordDocument, ConvertError> {
    preflight_cfb(
        bytes,
        CfbPreflightPolicy::cfb_permissive(budget.limits().max_entries),
    )?;

    let mut comp = cfb::OpenOptions::new()
        .max_buffer_size(64 * 1024)
        .open_with(Cursor::new(bytes))
        .map_err(|err| {
            unreadable_document_error(format!(
                "legacy Word (.doc) CFB container is invalid: {err}"
            ))
        })?;

    for entry in comp.walk() {
        let _ = entry;
        budget.reserve_entry()?;
    }

    if comp.is_stream("/EncryptionInfo") || comp.is_stream("/EncryptedPackage") {
        return Err(unreadable_document_error(
            "document is an encrypted Office package and cannot be read without a key".to_owned(),
        ));
    }

    if !comp.is_stream("/WordDocument") {
        return Err(unreadable_document_error(
            "CFB container is missing required `WordDocument` stream".to_owned(),
        ));
    }

    let word_doc = read_cfb_stream(&mut comp, "/WordDocument", budget)?;
    let fib = parse_fib(&word_doc)?;

    if !comp.is_stream(fib.table_stream_name) {
        return Err(unreadable_document_error(format!(
            "legacy Word (.doc) is missing required `{}` stream",
            fib.table_stream_name
        )));
    }
    let table_stream = read_cfb_stream(&mut comp, fib.table_stream_name, budget)?;

    let pieces = parse_clx_pieces(&table_stream, fib.fc_clx, fib.lcb_clx, budget)?;
    let papx_runs = parse_papx_runs(&word_doc, &table_stream, fib.fc_papx, fib.lcb_papx);

    let mut builder = WordDocumentBuilder::new(DOC_CONTENT_TYPE, budget);
    if comp.is_stream("/\x05SummaryInformation") {
        match read_cfb_stream(&mut comp, "/\x05SummaryInformation", budget) {
            Ok(summary_bytes) => parse_summary_information(&summary_bytes, &mut builder),
            Err(
                err @ (ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
                | ConvertError::LimitExceeded { .. }),
            ) => return Err(err),
            Err(err) => builder.push_omission(DocumentOmission {
                page: None,
                reason: DocumentOmissionReason::UnreadablePage,
                detail: Some(format!(
                    "SummaryInformation metadata stream unreadable: {err}"
                )),
            }),
        }
    }

    let encoding_kind = decode_pieces_into_builder(
        &word_doc,
        &pieces,
        fib.ccp_text,
        &papx_runs,
        budget,
        &mut builder,
    )?;

    match encoding_kind {
        DocEncodingKind::Cp1252Only => {
            builder.set_encoding("windows-1252", ConvertEncodingSource::Meta);
        }
        DocEncodingKind::Utf16Only => {
            builder.set_encoding("UTF-16LE", ConvertEncodingSource::Meta);
        }
        DocEncodingKind::MixedOrEmpty => {
            builder.set_encoding("UTF-8", ConvertEncodingSource::Meta);
        }
    }

    Ok(builder.finish())
}

fn read_cfb_stream(
    comp: &mut cfb::CompoundFile<Cursor<&[u8]>>,
    name: &str,
    budget: &mut ExpansionBudget,
) -> Result<Vec<u8>, ConvertError> {
    let stream = comp.open_stream(name).map_err(|err| {
        unreadable_document_error(format!("failed to open CFB stream `{name}`: {err}"))
    })?;
    read_bounded(stream, budget.limits().max_member_bytes, budget)
}

struct DocFib {
    table_stream_name: &'static str,
    ccp_text: u32,
    fc_clx: usize,
    lcb_clx: usize,
    fc_papx: usize,
    lcb_papx: usize,
}

fn parse_fib(word_doc: &[u8]) -> Result<DocFib, ConvertError> {
    if word_doc.len() < 34 {
        return Err(unreadable_document_error(
            "legacy Word (.doc) `WordDocument` stream is truncated before FIB header".to_owned(),
        ));
    }
    let w_ident = le_u16(word_doc, 0)?;
    if w_ident == WORD6_IDENT {
        return Err(unreadable_document_error(
            "legacy Word 6/95 format (wIdent 0xA5DC) is unsupported; Word 97-2003 (0xA5EC) is required"
                .to_owned(),
        ));
    }
    if w_ident != WORD97_IDENT {
        return Err(unreadable_document_error(format!(
            "legacy Word (.doc) has invalid FIB magic 0x{w_ident:04X}"
        )));
    }

    let flags = le_u16(word_doc, 0x0A)?;
    if (flags & FIB_FLAG_ENCRYPTED) != 0 || (flags & FIB_FLAG_OBFUSCATED) != 0 {
        return Err(unreadable_document_error(
            "legacy Word (.doc) document is encrypted and cannot be read without a key".to_owned(),
        ));
    }
    let table_stream_name = if (flags & FIB_FLAG_WHICH_TBL_STM) != 0 {
        "/1Table"
    } else {
        "/0Table"
    };

    let mut pos = 32usize;
    let word_count = usize::from(le_u16(word_doc, pos)?);
    pos = pos
        .checked_add(2)
        .and_then(|p| p.checked_add(word_count.checked_mul(2)?))
        .ok_or_else(|| unreadable_document_error("DOC FIB `FibRgW` length overflow".to_owned()))?;

    let long_word_count = usize::from(le_u16(word_doc, pos)?);
    if long_word_count < 4 {
        return Err(unreadable_document_error(
            "DOC FIB `FibRgLw` is too short to contain `ccpText`".to_owned(),
        ));
    }
    let rg_lw_start = pos
        .checked_add(2)
        .ok_or_else(|| unreadable_document_error("DOC FIB offset overflow".to_owned()))?;
    let ccp_text = le_u32(word_doc, rg_lw_start + 12)?;
    pos = rg_lw_start
        .checked_add(long_word_count.checked_mul(4).ok_or_else(|| {
            unreadable_document_error("DOC FIB `FibRgLw` size overflow".to_owned())
        })?)
        .ok_or_else(|| unreadable_document_error("DOC FIB offset overflow".to_owned()))?;

    let fc_lcb_pairs = usize::from(le_u16(word_doc, pos)?);
    if fc_lcb_pairs <= FIB_IDX_CLX {
        return Err(unreadable_document_error(
            "DOC FIB `FibRgFcLcb` does not contain `fcClx`/`lcbClx`".to_owned(),
        ));
    }
    let rg_fc_start = pos
        .checked_add(2)
        .ok_or_else(|| unreadable_document_error("DOC FIB offset overflow".to_owned()))?;
    let rg_fc_end = rg_fc_start
        .checked_add(fc_lcb_pairs.checked_mul(8).ok_or_else(|| {
            unreadable_document_error("DOC FIB `FibRgFcLcb` size overflow".to_owned())
        })?)
        .ok_or_else(|| unreadable_document_error("DOC FIB offset overflow".to_owned()))?;
    if rg_fc_end > word_doc.len() {
        return Err(unreadable_document_error(
            "DOC FIB `FibRgFcLcb` extends past end of `WordDocument` stream".to_owned(),
        ));
    }

    let clx_off = rg_fc_start + FIB_IDX_CLX * 8;
    let fc_clx = usize::try_from(le_u32(word_doc, clx_off)?).unwrap_or(usize::MAX);
    let lcb_clx = usize::try_from(le_u32(word_doc, clx_off + 4)?).unwrap_or(usize::MAX);

    let papx_off = rg_fc_start + FIB_IDX_PLCF_BTE_PAPX * 8;
    let fc_papx = usize::try_from(le_u32(word_doc, papx_off)?).unwrap_or(usize::MAX);
    let lcb_papx = usize::try_from(le_u32(word_doc, papx_off + 4)?).unwrap_or(usize::MAX);

    Ok(DocFib {
        table_stream_name,
        ccp_text,
        fc_clx,
        lcb_clx,
        fc_papx,
        lcb_papx,
    })
}

#[derive(Clone, Copy)]
struct DocPiece {
    cp_start: u32,
    cp_end: u32,
    fc_compressed: u32,
}

fn parse_clx_pieces(
    table_stream: &[u8],
    fc_clx: usize,
    lcb_clx: usize,
    budget: &ExpansionBudget,
) -> Result<Vec<DocPiece>, ConvertError> {
    let clx_end = fc_clx
        .checked_add(lcb_clx)
        .ok_or_else(|| unreadable_document_error("DOC `Clx` offset overflow".to_owned()))?;
    let clx = table_stream.get(fc_clx..clx_end).ok_or_else(|| {
        unreadable_document_error(
            "DOC `Clx` piece table range extends past end of Table stream".to_owned(),
        )
    })?;

    let mut pos = 0usize;
    let mut prc_count = 0usize;
    let mut pcdt_slice: Option<&[u8]> = None;

    while pos < clx.len() {
        match clx[pos] {
            0x01 => {
                prc_count += 1;
                if prc_count > MAX_PRC_ENTRIES {
                    return Err(limit_exceeded_error(format!(
                        "DOC `Clx` `Prc` count exceeded limit ({MAX_PRC_ENTRIES})"
                    )));
                }
                let cb_grpprl = usize::from(le_u16(clx, pos + 1)?);
                let next = pos
                    .checked_add(3)
                    .and_then(|p| p.checked_add(cb_grpprl))
                    .ok_or_else(|| {
                        unreadable_document_error("DOC `Prc` length overflow".to_owned())
                    })?;
                if next > clx.len() {
                    return Err(unreadable_document_error(
                        "DOC `Prc` entry extends past end of `Clx`".to_owned(),
                    ));
                }
                pos = next;
            }
            0x02 => {
                let lcb = usize::try_from(le_u32(clx, pos + 1)?).unwrap_or(usize::MAX);
                let start = pos
                    .checked_add(5)
                    .ok_or_else(|| unreadable_document_error("DOC `Pcdt` overflow".to_owned()))?;
                let end = start.checked_add(lcb).ok_or_else(|| {
                    unreadable_document_error("DOC `Pcdt` length overflow".to_owned())
                })?;
                let plc = clx.get(start..end).ok_or_else(|| {
                    unreadable_document_error("DOC `PlcPcd` extends past end of `Clx`".to_owned())
                })?;
                pcdt_slice = Some(plc);
                break;
            }
            other => {
                return Err(unreadable_document_error(format!(
                    "DOC `Clx` contains unknown record tag 0x{other:02X}"
                )));
            }
        }
    }

    let plc_pcd = pcdt_slice.ok_or_else(|| {
        unreadable_document_error("DOC `Clx` is missing required `Pcdt` piece table".to_owned())
    })?;
    if plc_pcd.len() < 4 || !(plc_pcd.len() - 4).is_multiple_of(12) {
        return Err(unreadable_document_error(format!(
            "DOC `PlcPcd` has invalid byte length {}",
            plc_pcd.len()
        )));
    }
    let piece_count = (plc_pcd.len() - 4) / 12;
    if piece_count > MAX_DOC_PIECES {
        return Err(limit_exceeded_error(format!(
            "DOC piece table count ({piece_count}) exceeded limit ({MAX_DOC_PIECES})"
        )));
    }

    let pcd_base = (piece_count + 1) * 4;
    let mut pieces = Vec::with_capacity(checked_capacity(
        piece_count,
        budget.limits().max_prealloc_bytes / std::mem::size_of::<DocPiece>(),
    ));
    let mut prev_cp = 0u32;
    for idx in 0..piece_count {
        let cp_start = le_u32(plc_pcd, idx * 4)?;
        let cp_end = le_u32(plc_pcd, (idx + 1) * 4)?;
        if cp_end < cp_start || (idx > 0 && cp_start < prev_cp) {
            return Err(unreadable_document_error(
                "DOC `PlcPcd` has non-monotonic character positions".to_owned(),
            ));
        }
        prev_cp = cp_end;
        let fc_compressed = le_u32(plc_pcd, pcd_base + idx * 8 + 2)?;
        pieces.push(DocPiece {
            cp_start,
            cp_end,
            fc_compressed,
        });
    }
    Ok(pieces)
}

#[derive(Clone, Copy)]
enum DocEncodingKind {
    Cp1252Only,
    Utf16Only,
    MixedOrEmpty,
}

fn decode_pieces_into_builder(
    word_doc: &[u8],
    pieces: &[DocPiece],
    ccp_text: u32,
    papx_runs: &[PapxRun],
    budget: &mut ExpansionBudget,
    builder: &mut WordDocumentBuilder,
) -> Result<DocEncodingKind, ConvertError> {
    let mut used_cp1252 = false;
    let mut used_utf16 = false;
    let mut assembler = DocTextAssembler::new(papx_runs, builder);

    for piece in pieces {
        if ccp_text > 0 && piece.cp_start >= ccp_text {
            break;
        }
        let effective_end = if ccp_text > 0 {
            piece.cp_end.min(ccp_text)
        } else {
            piece.cp_end
        };
        if effective_end <= piece.cp_start {
            continue;
        }
        let char_count = usize::try_from(effective_end - piece.cp_start).unwrap_or(usize::MAX);
        let is_compressed = (piece.fc_compressed & PIECE_COMPRESSED_BIT) != 0;
        let fc_raw = piece.fc_compressed & PIECE_FC_MASK;

        if is_compressed {
            used_cp1252 = true;
            let byte_start = usize::try_from(fc_raw / 2).unwrap_or(usize::MAX);
            let byte_end = byte_start.checked_add(char_count).ok_or_else(|| {
                unreadable_document_error("DOC compressed piece overflow".to_owned())
            })?;
            let raw = word_doc.get(byte_start..byte_end).ok_or_else(|| {
                unreadable_document_error(
                    "DOC compressed piece extends past `WordDocument` stream".to_owned(),
                )
            })?;
            budget.reserve_bytes(raw.len())?;
            let (decoded, _) = WINDOWS_1252.decode_without_bom_handling(raw);
            for (idx, ch) in decoded.chars().enumerate() {
                let fc = u32::try_from(byte_start + idx).unwrap_or(u32::MAX);
                assembler.push_char(ch, fc)?;
            }
        } else {
            used_utf16 = true;
            let byte_start = usize::try_from(fc_raw).unwrap_or(usize::MAX);
            let byte_len = char_count
                .checked_mul(2)
                .ok_or_else(|| unreadable_document_error("DOC UTF-16 piece overflow".to_owned()))?;
            let byte_end = byte_start
                .checked_add(byte_len)
                .ok_or_else(|| unreadable_document_error("DOC UTF-16 piece overflow".to_owned()))?;
            let raw = word_doc.get(byte_start..byte_end).ok_or_else(|| {
                unreadable_document_error(
                    "DOC UTF-16LE piece extends past `WordDocument` stream".to_owned(),
                )
            })?;
            budget.reserve_bytes(raw.len())?;
            let (decoded, _) = UTF_16LE.decode_without_bom_handling(raw);
            let mut unit_offset = 0usize;
            for ch in decoded.chars() {
                let fc = u32::try_from(byte_start + unit_offset * 2).unwrap_or(u32::MAX);
                unit_offset += ch.len_utf16();
                assembler.push_char(ch, fc)?;
            }
        }
    }

    assembler.finish()?;

    let kind = match (used_cp1252, used_utf16) {
        (true, false) => DocEncodingKind::Cp1252Only,
        (false, true) => DocEncodingKind::Utf16Only,
        _ => DocEncodingKind::MixedOrEmpty,
    };
    Ok(kind)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldPhase {
    Code,
    Display,
}

struct DocTextAssembler<'a> {
    papx_runs: &'a [PapxRun],
    builder: &'a mut WordDocumentBuilder,
    field_stack: Vec<FieldPhase>,
    para_buf: String,
    current_row: Vec<String>,
    active_table_rows: Vec<Vec<String>>,
    total_cells_seen: usize,
    pending_table_bytes: usize,
}

impl<'a> DocTextAssembler<'a> {
    fn new(papx_runs: &'a [PapxRun], builder: &'a mut WordDocumentBuilder) -> Self {
        Self {
            papx_runs,
            builder,
            field_stack: Vec::new(),
            para_buf: String::new(),
            current_row: Vec::new(),
            active_table_rows: Vec::new(),
            total_cells_seen: 0,
            pending_table_bytes: 0,
        }
    }

    fn in_field_code(&self) -> bool {
        self.field_stack.contains(&FieldPhase::Code)
    }

    fn push_char(&mut self, ch: char, fc: u32) -> Result<(), ConvertError> {
        match ch {
            '\u{0013}' => {
                if self.field_stack.len() < MAX_FIELD_DEPTH {
                    self.field_stack.push(FieldPhase::Code);
                }
            }
            '\u{0014}' => {
                if let Some(top) = self.field_stack.last_mut() {
                    *top = FieldPhase::Display;
                }
            }
            '\u{0015}' => {
                self.field_stack.pop();
            }
            _ if self.in_field_code() => {}
            '\u{0007}' => self.handle_cell_or_row_mark(fc)?,
            '\r' | '\u{000C}' => self.handle_paragraph_end(fc)?,
            '\u{000B}' => self.para_buf.push('\n'),
            '\t' => self.para_buf.push('\t'),
            c if c < ' ' => {}
            other => self.para_buf.push(other),
        }
        Ok(())
    }

    fn handle_cell_or_row_mark(&mut self, fc: u32) -> Result<(), ConvertError> {
        let papx = lookup_papx(self.papx_runs, fc);
        let explicit_ttp = papx.is_some_and(|run| run.is_ttp);
        let cell_text = collapsed(&self.para_buf);
        self.para_buf.clear();

        if explicit_ttp || (papx.is_none() && cell_text.is_empty() && !self.current_row.is_empty())
        {
            let row = std::mem::take(&mut self.current_row);
            if !row.is_empty() {
                self.active_table_rows.push(row);
            }
        } else {
            self.push_table_cell(cell_text)?;
        }
        Ok(())
    }

    fn push_table_cell(&mut self, cell_text: String) -> Result<(), ConvertError> {
        self.total_cells_seen = self.total_cells_seen.saturating_add(1);
        if self.total_cells_seen > MAX_TOTAL_TABLE_CELLS {
            return Err(limit_exceeded_error(format!(
                "DOC table cell count exceeded limit ({MAX_TOTAL_TABLE_CELLS})"
            )));
        }
        let cell_bytes = cell_text.len().saturating_add(4).saturating_mul(2);
        self.pending_table_bytes = self.pending_table_bytes.saturating_add(cell_bytes);
        self.builder
            .check_pending_output_bytes(self.pending_table_bytes)?;
        self.current_row.push(cell_text);
        Ok(())
    }

    fn handle_paragraph_end(&mut self, fc: u32) -> Result<(), ConvertError> {
        if !self.current_row.is_empty() {
            if !self.para_buf.ends_with(' ') && !self.para_buf.is_empty() {
                self.para_buf.push(' ');
            }
            return Ok(());
        }

        self.flush_active_table()?;

        let text = std::mem::take(&mut self.para_buf);
        let istd = lookup_papx(self.papx_runs, fc).map_or(0, |run| run.istd);
        let heading = (1..=9)
            .contains(&istd)
            .then(|| u8::try_from(istd).unwrap_or(6));
        self.builder.push_paragraph(&text, heading)
    }

    fn flush_active_table(&mut self) -> Result<(), ConvertError> {
        if !self.current_row.is_empty() {
            let row = std::mem::take(&mut self.current_row);
            self.active_table_rows.push(row);
        }
        if !self.active_table_rows.is_empty() {
            let rows = std::mem::take(&mut self.active_table_rows);
            self.builder.push_table(Table {
                caption: None,
                header_rows: Vec::new(),
                body_rows: rows,
            })?;
        }
        self.pending_table_bytes = 0;
        Ok(())
    }

    fn finish(mut self) -> Result<(), ConvertError> {
        if !self.para_buf.trim().is_empty() {
            if self.current_row.is_empty() {
                self.flush_active_table()?;
                let text = std::mem::take(&mut self.para_buf);
                self.builder.push_paragraph(&text, None)?;
            } else {
                let cell = collapsed(&self.para_buf);
                self.para_buf.clear();
                self.push_table_cell(cell)?;
            }
        }
        self.flush_active_table()
    }
}
