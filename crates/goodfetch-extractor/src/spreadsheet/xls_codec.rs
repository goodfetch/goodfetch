//! BIFF8 string, `SST`/`CONTINUE`, `RK`, error-code, codepage, and little-endian
//! binary decoders for [`super::xls`] (spec #4755, #4855).

use encoding_rs::{
    BIG5, EUC_KR, Encoding, GBK, SHIFT_JIS, UTF_8, WINDOWS_1250, WINDOWS_1251, WINDOWS_1252,
    WINDOWS_1253, WINDOWS_1254, WINDOWS_1255, WINDOWS_1256, WINDOWS_1257, WINDOWS_1258,
};

use super::table_render::SheetLimits;
use crate::bounded_io::{
    ExpansionBudget, checked_capacity, limit_exceeded_error, unreadable_document_error,
};
use crate::convert_error::ConvertError;

/// Reader over an initial BIFF8 record payload plus chained `CONTINUE` payloads.
pub(super) struct ContinueReader<'a> {
    slices: &'a [&'a [u8]],
    slice_idx: usize,
    pos: usize,
}

impl<'a> ContinueReader<'a> {
    pub(super) const fn new(slices: &'a [&'a [u8]], start_pos: usize) -> Self {
        Self {
            slices,
            slice_idx: 0,
            pos: start_pos,
        }
    }

    fn advance_empty_slices(&mut self) {
        while self.slice_idx < self.slices.len() && self.pos >= self.slices[self.slice_idx].len() {
            self.slice_idx += 1;
            self.pos = 0;
        }
    }

    fn read_u8(&mut self) -> Result<u8, ConvertError> {
        self.advance_empty_slices();
        let slice = self.slices.get(self.slice_idx).ok_or_else(|| {
            unreadable_document_error("unexpected end of BIFF8 SST/CONTINUE stream".to_owned())
        })?;
        let byte = slice[self.pos];
        self.pos += 1;
        Ok(byte)
    }

    fn read_u16(&mut self) -> Result<u16, ConvertError> {
        let lo = self.read_u8()?;
        let hi = self.read_u8()?;
        Ok(u16::from_le_bytes([lo, hi]))
    }

    fn read_u32(&mut self) -> Result<u32, ConvertError> {
        let b0 = self.read_u8()?;
        let b1 = self.read_u8()?;
        let b2 = self.read_u8()?;
        let b3 = self.read_u8()?;
        Ok(u32::from_le_bytes([b0, b1, b2, b3]))
    }

    fn skip_bytes(&mut self, mut remaining: usize) -> Result<(), ConvertError> {
        while remaining > 0 {
            self.advance_empty_slices();
            let slice = self.slices.get(self.slice_idx).ok_or_else(|| {
                unreadable_document_error(
                    "unexpected end of BIFF8 SST/CONTINUE stream while skipping rich/phonetic data"
                        .to_owned(),
                )
            })?;
            let avail = slice.len() - self.pos;
            let step = remaining.min(avail);
            self.pos += step;
            remaining -= step;
        }
        Ok(())
    }

    /// Reads one `XLUnicodeRichExtendedString` across `CONTINUE` boundaries,
    /// handling the BIFF8 continuation `grbit` compression-flag byte whenever
    /// character data spans into a `CONTINUE` record.
    pub(super) fn read_rich_string(
        &mut self,
        encoding: &'static Encoding,
        remaining_bytes: &mut usize,
    ) -> Result<String, ConvertError> {
        let cch = usize::from(self.read_u16()?);
        let flags = self.read_u8()?;
        let mut high_byte = (flags & 0x01) != 0;
        let has_ext = (flags & 0x04) != 0;
        let has_rich = (flags & 0x08) != 0;

        let crun = if has_rich {
            usize::from(self.read_u16()?)
        } else {
            0
        };
        let cb_ext = if has_ext {
            usize::try_from(self.read_u32()?).map_err(|_| {
                unreadable_document_error("BIFF8 SST extended string length overflow".to_owned())
            })?
        } else {
            0
        };

        let mut out = String::new();
        let mut chars_left = cch;
        while chars_left > 0 {
            if self.slice_idx >= self.slices.len() {
                return Err(unreadable_document_error(
                    "truncated BIFF8 string characters across CONTINUE records".to_owned(),
                ));
            }
            if self.pos >= self.slices[self.slice_idx].len() {
                self.slice_idx += 1;
                self.pos = 0;
                let next_slice = self.slices.get(self.slice_idx).ok_or_else(|| {
                    unreadable_document_error(
                        "truncated BIFF8 string at CONTINUE boundary".to_owned(),
                    )
                })?;
                let &cont_flags = next_slice.first().ok_or_else(|| {
                    unreadable_document_error(
                        "empty BIFF8 CONTINUE record inside string".to_owned(),
                    )
                })?;
                high_byte = (cont_flags & 0x01) != 0;
                self.pos = 1;
            }

            let slice = self.slices[self.slice_idx];
            let avail_bytes = slice.len() - self.pos;
            if avail_bytes == 0 {
                continue;
            }

            let bytes_per_char = if high_byte { 2 } else { 1 };
            let avail_chars = avail_bytes / bytes_per_char;
            if avail_chars == 0 {
                return Err(unreadable_document_error(
                    "misaligned UTF-16LE character at BIFF8 CONTINUE boundary".to_owned(),
                ));
            }
            let take_chars = chars_left.min(avail_chars);
            let take_bytes = take_chars * bytes_per_char;
            let chunk = &slice[self.pos..self.pos + take_bytes];
            let decoded = decode_biff_chars(chunk, take_chars, high_byte, encoding)?;
            if decoded.len() > *remaining_bytes {
                return Err(limit_exceeded_error(
                    "BIFF8 shared string table decoded bytes exceeded safety limit".to_owned(),
                ));
            }
            *remaining_bytes -= decoded.len();
            out.push_str(&decoded);
            self.pos += take_bytes;
            chars_left -= take_chars;
        }

        let rich_bytes = crun.checked_mul(4).ok_or_else(|| {
            unreadable_document_error("BIFF8 rich-text run byte count overflow".to_owned())
        })?;
        self.skip_bytes(rich_bytes)?;
        self.skip_bytes(cb_ext)?;
        Ok(out)
    }
}

pub(super) fn parse_sst(
    slices: &[&[u8]],
    encoding: &'static Encoding,
    limits: SheetLimits,
    budget: &ExpansionBudget,
) -> Result<Vec<String>, ConvertError> {
    let first = slices
        .first()
        .copied()
        .ok_or_else(|| unreadable_document_error("missing BIFF8 SST payload".to_owned()))?;
    if first.len() < 8 {
        return Err(unreadable_document_error(
            "truncated BIFF8 SST header".to_owned(),
        ));
    }
    let unique_count = usize::try_from(read_u32_le(first, 4)?)
        .map_err(|_| limit_exceeded_error("BIFF8 SST unique count overflowed bounds".to_owned()))?;
    if unique_count > limits.shared_strings {
        return Err(limit_exceeded_error(format!(
            "BIFF8 SST unique string count ({unique_count}) exceeded limit ({})",
            limits.shared_strings
        )));
    }

    let cap = checked_capacity(unique_count, budget.limits().max_prealloc_bytes / 16);
    let mut strings = Vec::with_capacity(cap);
    let mut reader = ContinueReader::new(slices, 8);
    let mut remaining_bytes = limits.output_bytes;

    for _ in 0..unique_count {
        strings.push(reader.read_rich_string(encoding, &mut remaining_bytes)?);
    }

    Ok(strings)
}

pub(super) fn parse_inline_xl_string(
    bytes: &[u8],
    encoding: &'static Encoding,
) -> Result<String, ConvertError> {
    if bytes.len() < 3 {
        return Err(unreadable_document_error(
            "truncated BIFF8 inline string".to_owned(),
        ));
    }
    let cch = usize::from(read_u16_le(bytes, 0)?);
    let flags = bytes[2];
    let high_byte = (flags & 0x01) != 0;
    decode_biff_chars(&bytes[3..], cch, high_byte, encoding)
}

pub(super) fn decode_biff_chars(
    bytes: &[u8],
    cch: usize,
    high_byte: bool,
    encoding: &'static Encoding,
) -> Result<String, ConvertError> {
    if cch == 0 {
        return Ok(String::new());
    }
    if high_byte {
        let needed = cch.checked_mul(2).ok_or_else(|| {
            unreadable_document_error("BIFF8 UTF-16 string length overflow".to_owned())
        })?;
        let raw = bytes.get(..needed).ok_or_else(|| {
            unreadable_document_error("truncated BIFF8 UTF-16LE string".to_owned())
        })?;
        let units: Vec<u16> = raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[lo, hi]| u16::from_le_bytes([lo, hi]))
            .collect();
        Ok(String::from_utf16_lossy(&units))
    } else {
        let raw = bytes.get(..cch).ok_or_else(|| {
            unreadable_document_error("truncated BIFF8 compressed 8-bit string".to_owned())
        })?;
        let (decoded, _, _) = encoding.decode(raw);
        Ok(decoded.into_owned())
    }
}

pub(super) fn decode_rk(rk: u32) -> f64 {
    let value = if (rk & 0x02) != 0 {
        let signed = i32::from_ne_bytes(rk.to_ne_bytes()) >> 2;
        f64::from(signed)
    } else {
        f64::from_bits(u64::from(rk & 0xFFFF_FFFC) << 32)
    };
    if (rk & 0x01) != 0 {
        value / 100.0
    } else {
        value
    }
}

pub(super) fn biff_error_text(code: u8) -> &'static str {
    match code {
        0x00 => "#NULL!",
        0x07 => "#DIV/0!",
        0x0F => "#VALUE!",
        0x17 => "#REF!",
        0x1D => "#NAME?",
        0x24 => "#NUM!",
        0x2A => "#N/A",
        _ => "#ERROR!",
    }
}

pub(super) fn codepage_to_encoding(codepage: u16) -> &'static Encoding {
    match codepage {
        932 => SHIFT_JIS,
        936 => GBK,
        949 => EUC_KR,
        950 => BIG5,
        1250 => WINDOWS_1250,
        1251 => WINDOWS_1251,
        1253 => WINDOWS_1253,
        1254 => WINDOWS_1254,
        1255 => WINDOWS_1255,
        1256 => WINDOWS_1256,
        1257 => WINDOWS_1257,
        1258 => WINDOWS_1258,
        65001 => UTF_8,
        _ => WINDOWS_1252,
    }
}

pub(super) fn read_u16_le(bytes: &[u8], offset: usize) -> Result<u16, ConvertError> {
    let slice = bytes.get(offset..offset + 2).ok_or_else(|| {
        unreadable_document_error("unexpected end of BIFF8 record reading u16".to_owned())
    })?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

pub(super) fn read_u32_le(bytes: &[u8], offset: usize) -> Result<u32, ConvertError> {
    let slice = bytes.get(offset..offset + 4).ok_or_else(|| {
        unreadable_document_error("unexpected end of BIFF8 record reading u32".to_owned())
    })?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

pub(super) fn read_f64_le(bytes: &[u8], offset: usize) -> Result<f64, ConvertError> {
    let slice = bytes.get(offset..offset + 8).ok_or_else(|| {
        unreadable_document_error("unexpected end of BIFF8 record reading f64".to_owned())
    })?;
    Ok(f64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}
