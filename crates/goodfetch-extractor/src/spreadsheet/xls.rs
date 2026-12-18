//! Clean-room bounded BIFF8 (`.xls`, Excel 97–2003) workbook parser over
//! `cfb 0.17.0` (spec #4755, #4855).
//!
//! Reads the `Workbook` (or `Book`) OLE2 stream under one shared
//! [`ExpansionBudget`], preserves declared `BOUNDSHEET` order and empty cells,
//! decodes `SST` (+ `CONTINUE` continuation flag transitions), `LABELSST`,
//! `LABEL`, `RSTRING`, `NUMBER`, `RK`, `MULRK`, `BOOLERR`, and cached
//! `FORMULA` (+ `STRING`) values without ever evaluating formulas or VBA
//! macros. Refuses encrypted (`FILEPASS`) workbooks, offset cycles, truncated
//! records, and sparse sheets exceeding implied-area bounds BEFORE dense
//! allocation.

use std::collections::BTreeSet;
use std::io::Cursor;

use cfb::CompoundFile;
use encoding_rs::{Encoding, WINDOWS_1252};
use goodfetch_protocol::convert::DocumentPageStatus;

use super::cfb_preflight::preflight_cfb;
use super::table_render::{
    OutputBudget, SectionItem, SheetLimits, SparseGrid, format_excel_number, render_section_items,
};
use super::xls_codec::{
    ContinueReader, biff_error_text, codepage_to_encoding, decode_biff_chars, decode_rk,
    parse_inline_xl_string, parse_sst, read_f64_le, read_u16_le, read_u32_le,
};
use super::zip_xml::empty_metadata;
use super::{RawDocument, RawSection};
use crate::bounded_io::{
    ExpansionBudget, limit_exceeded_error, read_bounded, unreadable_document_error,
};
use crate::convert_error::ConvertError;

// BIFF8 record identifiers (MS-XLS).
const REC_FORMULA: u16 = 0x0006;
const REC_EOF: u16 = 0x000A;
const REC_FILEPASS: u16 = 0x002F;
const REC_CONTINUE: u16 = 0x003C;
const REC_CODEPAGE: u16 = 0x0042;
const REC_BOUNDSHEET: u16 = 0x0085;
const REC_MULRK: u16 = 0x00BD;
const REC_RSTRING: u16 = 0x00D6;
const REC_SST: u16 = 0x00FC;
const REC_LABELSST: u16 = 0x00FD;
const REC_NUMBER: u16 = 0x0203;
const REC_LABEL: u16 = 0x0204;
const REC_BOOLERR: u16 = 0x0205;
const REC_STRING: u16 = 0x0207;
const REC_ARRAY: u16 = 0x0221;
const REC_TABLE: u16 = 0x0236;
const REC_RK: u16 = 0x027E;
const REC_SHRFMLA: u16 = 0x04BC;
const REC_BOF: u16 = 0x0809;

const BIFF8_VERSION: u16 = 0x0600;
const BOF_GLOBALS: u16 = 0x0005;
const BOF_WORKSHEET: u16 = 0x0010;
const SHEET_TYPE_WORKSHEET: u8 = 0x00;

struct BoundSheet {
    offset: usize,
    sheet_type: u8,
    name: String,
}

struct BiffRecord<'a> {
    id: u16,
    payload: &'a [u8],
}

struct RecordCursor<'a> {
    data: &'a [u8],
    pos: usize,
    records_seen: usize,
    max_records: usize,
}

impl<'a> RecordCursor<'a> {
    const fn new(data: &'a [u8], start: usize, max_records: usize) -> Self {
        Self {
            data,
            pos: start,
            records_seen: 0,
            max_records,
        }
    }

    fn next_record(&mut self) -> Result<Option<BiffRecord<'a>>, ConvertError> {
        if self.pos >= self.data.len() {
            return Ok(None);
        }
        self.records_seen = self.records_seen.saturating_add(1);
        if self.records_seen > self.max_records {
            return Err(limit_exceeded_error(format!(
                "BIFF8 record count exceeded safety limit ({})",
                self.max_records
            )));
        }

        let header = self
            .data
            .get(self.pos..self.pos.saturating_add(4))
            .ok_or_else(|| unreadable_document_error("truncated BIFF8 record header".to_owned()))?;
        let id = u16::from_le_bytes([header[0], header[1]]);
        let len = usize::from(u16::from_le_bytes([header[2], header[3]]));
        let payload_start = self
            .pos
            .checked_add(4)
            .ok_or_else(|| unreadable_document_error("BIFF8 record offset overflow".to_owned()))?;
        let payload_end = payload_start
            .checked_add(len)
            .ok_or_else(|| unreadable_document_error("BIFF8 record length overflow".to_owned()))?;
        let payload = self.data.get(payload_start..payload_end).ok_or_else(|| {
            unreadable_document_error(format!(
                "truncated BIFF8 record 0x{id:04X}: declared {len} bytes beyond stream end"
            ))
        })?;
        self.pos = payload_end;
        Ok(Some(BiffRecord { id, payload }))
    }

    fn collect_continues(&mut self, slices: &mut Vec<&'a [u8]>) -> Result<(), ConvertError> {
        while let Some(header) = self.data.get(self.pos..self.pos.saturating_add(4)) {
            let next_id = u16::from_le_bytes([header[0], header[1]]);
            if next_id != REC_CONTINUE {
                break;
            }
            let Some(rec) = self.next_record()? else {
                break;
            };
            slices.push(rec.payload);
        }
        Ok(())
    }
}

/// Parses a BIFF8 `.xls` workbook inside an OLE2/CFB container under one shared
/// [`ExpansionBudget`].
pub(super) fn parse_xls(
    bytes: &[u8],
    budget: &mut ExpansionBudget,
    limits: SheetLimits,
    output: &mut OutputBudget,
) -> Result<RawDocument, ConvertError> {
    preflight_cfb(bytes)?;
    let mut comp = CompoundFile::open(Cursor::new(bytes)).map_err(|err| {
        unreadable_document_error(format!("invalid or unreadable OLE2/CFB `.xls` file: {err}"))
    })?;

    let stream_path = find_workbook_stream_path(&comp)?;
    budget.reserve_entry()?;
    let stream = comp.open_stream(&stream_path).map_err(|err| {
        unreadable_document_error(format!("failed to open OLE2 `{stream_path}` stream: {err}"))
    })?;
    let data = read_bounded(stream, budget.limits().max_member_bytes, budget)?;

    let globals = parse_workbook_globals(&data, limits, budget)?;
    if globals.sheets.is_empty() {
        return Err(unreadable_document_error(
            "BIFF8 `.xls` workbook declares no sheets".to_owned(),
        ));
    }

    let mut visited_offsets = BTreeSet::new();
    let mut sections = Vec::with_capacity(globals.sheets.len());
    let mut remaining_records = limits.biff_records.saturating_sub(globals.records_consumed);

    for (idx, sheet) in globals.sheets.into_iter().enumerate() {
        let index = u32::try_from(idx + 1).unwrap_or(u32::MAX);
        if sheet.sheet_type != SHEET_TYPE_WORKSHEET {
            sections.push(RawSection::unreadable(
                index,
                sheet.name,
                "non-worksheet BIFF8 sheet (macro, chart, or VBA module) is unsupported and never executed"
                    .to_owned(),
            ));
            continue;
        }
        if sheet.offset == 0 || sheet.offset >= data.len() {
            return Err(unreadable_document_error(format!(
                "BIFF8 sheet `{}` has out-of-range offset {}",
                sheet.name, sheet.offset
            )));
        }
        if !visited_offsets.insert(sheet.offset) {
            return Err(unreadable_document_error(format!(
                "BIFF8 sheet `{}` references duplicate or cyclic stream offset {}",
                sheet.name, sheet.offset
            )));
        }

        let (section, consumed) = parse_worksheet_substream(
            index,
            &sheet.name,
            &data,
            sheet.offset,
            &globals.sst,
            globals.encoding,
            limits,
            remaining_records,
            output,
        )?;
        remaining_records = remaining_records.saturating_sub(consumed);
        sections.push(section);
    }

    Ok(RawDocument {
        sections,
        metadata: empty_metadata(),
    })
}

fn find_workbook_stream_path(comp: &CompoundFile<Cursor<&[u8]>>) -> Result<String, ConvertError> {
    let mut fallback_book: Option<String> = None;
    for entry in comp.read_root_storage() {
        if !entry.is_stream() {
            continue;
        }
        let name = entry.name();
        if name.eq_ignore_ascii_case("Workbook") {
            return Ok(format!("/{name}"));
        }
        if name.eq_ignore_ascii_case("Book") {
            fallback_book = Some(format!("/{name}"));
        }
    }
    fallback_book.ok_or_else(|| {
        unreadable_document_error(
            "OLE2 `.xls` container is missing required `Workbook` stream".to_owned(),
        )
    })
}

struct WorkbookGlobals {
    encoding: &'static Encoding,
    sheets: Vec<BoundSheet>,
    sst: Vec<String>,
    records_consumed: usize,
}

fn parse_workbook_globals(
    data: &[u8],
    limits: SheetLimits,
    budget: &ExpansionBudget,
) -> Result<WorkbookGlobals, ConvertError> {
    let mut cursor = RecordCursor::new(data, 0, limits.biff_records);
    let first = cursor
        .next_record()?
        .ok_or_else(|| unreadable_document_error("BIFF8 workbook stream is empty".to_owned()))?;
    if first.id != REC_BOF || first.payload.len() < 4 {
        return Err(unreadable_document_error(
            "BIFF8 workbook stream does not start with a valid BOF record".to_owned(),
        ));
    }
    let version = read_u16_le(first.payload, 0)?;
    let substream_type = read_u16_le(first.payload, 2)?;
    if version != BIFF8_VERSION || substream_type != BOF_GLOBALS {
        return Err(unreadable_document_error(format!(
            "unsupported Excel BIFF version 0x{version:04X} (type 0x{substream_type:04X}); only BIFF8 workbooks are supported"
        )));
    }

    let mut encoding: &'static Encoding = WINDOWS_1252;
    let mut sheets = Vec::new();
    let mut sst = Vec::new();
    let mut saw_eof = false;

    while let Some(rec) = cursor.next_record()? {
        match rec.id {
            REC_FILEPASS => {
                return Err(unreadable_document_error(
                    "BIFF8 `.xls` workbook is encrypted (FILEPASS) and cannot be read without a password"
                        .to_owned(),
                ));
            }
            REC_CODEPAGE => {
                if rec.payload.len() >= 2 {
                    encoding = codepage_to_encoding(read_u16_le(rec.payload, 0)?);
                }
            }
            REC_BOUNDSHEET => {
                if sheets.len() >= limits.sheets_or_slides {
                    return Err(limit_exceeded_error(format!(
                        "BIFF8 workbook sheet count exceeded limit ({})",
                        limits.sheets_or_slides
                    )));
                }
                sheets.push(parse_boundsheet(rec.payload, encoding)?);
            }
            REC_SST => {
                let mut slices = vec![rec.payload];
                cursor.collect_continues(&mut slices)?;
                sst = parse_sst(&slices, encoding, limits, budget)?;
            }
            REC_EOF => {
                saw_eof = true;
                break;
            }
            _ => {}
        }
    }

    if !saw_eof {
        return Err(unreadable_document_error(
            "BIFF8 workbook globals substream ended without EOF record".to_owned(),
        ));
    }

    Ok(WorkbookGlobals {
        encoding,
        sheets,
        sst,
        records_consumed: cursor.records_seen,
    })
}

fn parse_boundsheet(
    payload: &[u8],
    encoding: &'static Encoding,
) -> Result<BoundSheet, ConvertError> {
    if payload.len() < 8 {
        return Err(unreadable_document_error(
            "truncated BIFF8 BOUNDSHEET record".to_owned(),
        ));
    }
    let offset = usize::try_from(read_u32_le(payload, 0)?).map_err(|_| {
        unreadable_document_error("BIFF8 BOUNDSHEET offset overflowed usize".to_owned())
    })?;
    let sheet_type = payload[5];
    let cch = usize::from(payload[6]);
    let high_byte = (payload[7] & 0x01) != 0;
    let name = decode_biff_chars(payload.get(8..).unwrap_or(&[]), cch, high_byte, encoding)?;
    Ok(BoundSheet {
        offset,
        sheet_type,
        name,
    })
}

struct WorksheetDecodeCtx<'a> {
    sst: &'a [String],
    encoding: &'static Encoding,
    limits: SheetLimits,
    grid: SparseGrid,
    pending_formula_string: Option<(u64, u64)>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "BIFF8 worksheet substream decoder keeps typed inputs explicit without tuple packing"
)]
fn parse_worksheet_substream(
    index: u32,
    name: &str,
    data: &[u8],
    start_offset: usize,
    sst: &[String],
    encoding: &'static Encoding,
    limits: SheetLimits,
    max_records: usize,
    output: &mut OutputBudget,
) -> Result<(RawSection, usize), ConvertError> {
    let mut cursor = RecordCursor::new(data, start_offset, max_records);
    let first = cursor.next_record()?.ok_or_else(|| {
        unreadable_document_error(format!("BIFF8 sheet `{name}` substream is empty"))
    })?;
    if first.id != REC_BOF || first.payload.len() < 4 {
        return Err(unreadable_document_error(format!(
            "BIFF8 sheet `{name}` does not begin with a valid BOF record"
        )));
    }
    let substream_type = read_u16_le(first.payload, 2)?;
    if substream_type != BOF_WORKSHEET {
        return Ok((
            RawSection::unreadable(
                index,
                name.to_owned(),
                format!(
                    "BIFF8 substream type 0x{substream_type:04X} is not a worksheet and is unsupported"
                ),
            ),
            cursor.records_seen,
        ));
    }

    let mut ctx = WorksheetDecodeCtx {
        sst,
        encoding,
        limits,
        grid: SparseGrid::default(),
        pending_formula_string: None,
    };
    let mut saw_eof = false;

    while let Some(rec) = cursor.next_record()? {
        if rec.id == REC_EOF {
            saw_eof = true;
            break;
        }
        apply_worksheet_record(&mut ctx, &rec, &mut cursor)?;
    }

    if !saw_eof {
        return Err(unreadable_document_error(format!(
            "BIFF8 sheet `{name}` ended without EOF record"
        )));
    }

    let Some(table) = ctx
        .grid
        .materialize(Some(name.to_owned()), 0, limits, output)?
    else {
        return Ok((
            RawSection::blank(index, name.to_owned()),
            cursor.records_seen,
        ));
    };

    let items = vec![SectionItem::Table(table.clone())];
    let (plain_text, markdown) = render_section_items(Some(name), &items, output)?;
    let section = RawSection {
        index,
        title: name.to_owned(),
        headings: vec![name.to_owned()],
        paragraphs: Vec::new(),
        tables: vec![table],
        status: DocumentPageStatus::Text,
        omission_reason: None,
        omission_detail: None,
        text: Some(plain_text),
        markdown: Some(markdown),
    };
    Ok((section, cursor.records_seen))
}

fn apply_worksheet_record<'a>(
    ctx: &mut WorksheetDecodeCtx<'_>,
    rec: &BiffRecord<'a>,
    cursor: &mut RecordCursor<'a>,
) -> Result<(), ConvertError> {
    if !matches!(rec.id, REC_STRING | REC_SHRFMLA | REC_ARRAY | REC_TABLE) {
        ctx.pending_formula_string = None;
    }

    match rec.id {
        REC_LABELSST => decode_labelsst(ctx, rec.payload)?,
        REC_LABEL | REC_RSTRING => decode_inline_label(ctx, rec.payload)?,
        REC_NUMBER => {
            if rec.payload.len() < 14 {
                return Err(unreadable_document_error(
                    "truncated BIFF8 NUMBER record".to_owned(),
                ));
            }
            let row = u64::from(read_u16_le(rec.payload, 0)?);
            let col = u64::from(read_u16_le(rec.payload, 2)?);
            let num = read_f64_le(rec.payload, 6)?;
            ctx.grid
                .insert(row, col, format_excel_number(num), ctx.limits)?;
        }
        REC_RK => {
            if rec.payload.len() < 10 {
                return Err(unreadable_document_error(
                    "truncated BIFF8 RK record".to_owned(),
                ));
            }
            let row = u64::from(read_u16_le(rec.payload, 0)?);
            let col = u64::from(read_u16_le(rec.payload, 2)?);
            let rk = read_u32_le(rec.payload, 6)?;
            ctx.grid
                .insert(row, col, format_excel_number(decode_rk(rk)), ctx.limits)?;
        }
        REC_MULRK => parse_mulrk(rec.payload, &mut ctx.grid, ctx.limits)?,
        REC_BOOLERR => decode_boolerr(ctx, rec.payload)?,
        REC_FORMULA => decode_formula_cached(ctx, rec.payload)?,
        REC_STRING => {
            if let Some((row, col)) = ctx.pending_formula_string.take() {
                let mut slices = vec![rec.payload];
                cursor.collect_continues(&mut slices)?;
                let mut reader = ContinueReader::new(&slices, 0);
                let mut rem = ctx.limits.output_bytes;
                let text = reader.read_rich_string(ctx.encoding, &mut rem)?;
                ctx.grid.insert(row, col, text, ctx.limits)?;
            }
        }
        // Formatting placeholders (`BLANK`, `MULBLANK`) and non-cell records are skipped.
        _ => {}
    }
    Ok(())
}

fn decode_labelsst(ctx: &mut WorksheetDecodeCtx<'_>, payload: &[u8]) -> Result<(), ConvertError> {
    if payload.len() < 10 {
        return Err(unreadable_document_error(
            "truncated BIFF8 LABELSST record".to_owned(),
        ));
    }
    let row = u64::from(read_u16_le(payload, 0)?);
    let col = u64::from(read_u16_le(payload, 2)?);
    let sst_idx = usize::try_from(read_u32_le(payload, 6)?)
        .map_err(|_| unreadable_document_error("BIFF8 LABELSST index overflow".to_owned()))?;
    let value = ctx.sst.get(sst_idx).cloned().ok_or_else(|| {
        unreadable_document_error(format!(
            "BIFF8 LABELSST index {sst_idx} is out of bounds (SST length {})",
            ctx.sst.len()
        ))
    })?;
    ctx.grid.insert(row, col, value, ctx.limits)
}

fn decode_inline_label(
    ctx: &mut WorksheetDecodeCtx<'_>,
    payload: &[u8],
) -> Result<(), ConvertError> {
    if payload.len() < 9 {
        return Err(unreadable_document_error(
            "truncated BIFF8 LABEL/RSTRING record".to_owned(),
        ));
    }
    let row = u64::from(read_u16_le(payload, 0)?);
    let col = u64::from(read_u16_le(payload, 2)?);
    let value = parse_inline_xl_string(&payload[6..], ctx.encoding)?;
    ctx.grid.insert(row, col, value, ctx.limits)
}

fn decode_boolerr(ctx: &mut WorksheetDecodeCtx<'_>, payload: &[u8]) -> Result<(), ConvertError> {
    if payload.len() < 8 {
        return Err(unreadable_document_error(
            "truncated BIFF8 BOOLERR record".to_owned(),
        ));
    }
    let row = u64::from(read_u16_le(payload, 0)?);
    let col = u64::from(read_u16_le(payload, 2)?);
    let text = if payload[7] == 0 {
        if payload[6] != 0 { "TRUE" } else { "FALSE" }.to_owned()
    } else {
        biff_error_text(payload[6]).to_owned()
    };
    ctx.grid.insert(row, col, text, ctx.limits)
}

fn decode_formula_cached(
    ctx: &mut WorksheetDecodeCtx<'_>,
    payload: &[u8],
) -> Result<(), ConvertError> {
    if payload.len() < 20 {
        return Err(unreadable_document_error(
            "truncated BIFF8 FORMULA record".to_owned(),
        ));
    }
    let row = u64::from(read_u16_le(payload, 0)?);
    let col = u64::from(read_u16_le(payload, 2)?);
    let res = &payload[6..14];
    if res[6] == 0xFF && res[7] == 0xFF {
        match res[0] {
            0x00 => ctx.pending_formula_string = Some((row, col)),
            0x01 => {
                let b = if res[2] != 0 { "TRUE" } else { "FALSE" };
                ctx.grid.insert(row, col, b.to_owned(), ctx.limits)?;
            }
            0x02 => {
                ctx.grid
                    .insert(row, col, biff_error_text(res[2]).to_owned(), ctx.limits)?;
            }
            _ => {}
        }
    } else {
        let num = read_f64_le(payload, 6)?;
        ctx.grid
            .insert(row, col, format_excel_number(num), ctx.limits)?;
    }
    Ok(())
}

fn parse_mulrk(
    payload: &[u8],
    grid: &mut SparseGrid,
    limits: SheetLimits,
) -> Result<(), ConvertError> {
    if payload.len() < 12 {
        return Err(unreadable_document_error(
            "truncated BIFF8 MULRK record".to_owned(),
        ));
    }
    let row = u64::from(read_u16_le(payload, 0)?);
    let col_first = read_u16_le(payload, 2)?;
    let col_last = read_u16_le(payload, payload.len() - 2)?;
    if col_last < col_first {
        return Err(unreadable_document_error(
            "invalid BIFF8 MULRK column range".to_owned(),
        ));
    }
    let count = usize::from(col_last - col_first) + 1;
    let expected_len = count
        .checked_mul(6)
        .and_then(|v| v.checked_add(6))
        .ok_or_else(|| unreadable_document_error("BIFF8 MULRK length overflow".to_owned()))?;
    if payload.len() != expected_len {
        return Err(unreadable_document_error(format!(
            "BIFF8 MULRK payload length {} does not match column range ({count} cells)",
            payload.len()
        )));
    }
    for i in 0..count {
        let rk = read_u32_le(payload, 4 + i * 6 + 2)?;
        let col = u64::from(col_first) + u64::try_from(i).unwrap_or(0);
        grid.insert(row, col, format_excel_number(decode_rk(rk)), limits)?;
    }
    Ok(())
}
