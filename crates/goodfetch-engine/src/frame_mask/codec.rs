//! Pure-Rust 8-bit baseline DCT (`SOF0`) JPEG parser, block-level decoder and
//! Annex K re-encoder used by [`super::blank_jpeg_boxes`] and
//! [`super::decode_jpeg_rgb`].

use super::FrameMaskError;

#[derive(Clone, Debug)]
pub(super) struct Component {
    pub(super) id: u8,
    pub(super) h_samp: u8,
    pub(super) v_samp: u8,
    pub(super) qt_id: u8,
    pub(super) dc_table: u8,
    pub(super) ac_table: u8,
}

#[derive(Clone)]
pub(super) struct HuffmanDecodeTable {
    /// Canonical codes per bit length (1..=16): `(min_code, max_code, val_offset)`.
    levels: [(i32, i32, usize); 16],
    values: Vec<u8>,
}

impl HuffmanDecodeTable {
    fn from_dht(counts: &[u8; 16], values: Vec<u8>) -> Result<Self, FrameMaskError> {
        let mut levels = [(0i32, -1i32, 0usize); 16];
        let mut code = 0i32;
        let mut offset = 0usize;
        for (bits, &count) in counts.iter().enumerate() {
            let count_usize = usize::from(count);
            if offset + count_usize > values.len() {
                return Err(FrameMaskError::Malformed("DHT symbol count overflow"));
            }
            if count_usize > 0 {
                let max_code = code + i32::from(count) - 1;
                if max_code >= (1i32 << (bits + 1)) {
                    return Err(FrameMaskError::Malformed("invalid canonical Huffman table"));
                }
                levels[bits] = (code, max_code, offset);
                code += i32::from(count);
                offset += count_usize;
            }
            code <<= 1;
        }
        Ok(Self { levels, values })
    }
}

struct HuffmanEncodeTable {
    codes: [(u16, u8); 256],
}

impl HuffmanEncodeTable {
    fn from_spec(counts: &[u8; 16], values: &[u8]) -> Self {
        let mut codes = [(0u16, 0u8); 256];
        let mut code: u32 = 0;
        let mut idx = 0usize;
        for (bits, &count) in counts.iter().enumerate() {
            let len = u8::try_from(bits + 1).expect("invariant: 1..=16 fits in u8");
            for _ in 0..count {
                let sym = usize::from(values[idx]);
                codes[sym] = (
                    u16::try_from(code).expect("invariant: JPEG code fits in 16 bits"),
                    len,
                );
                code += 1;
                idx += 1;
            }
            code <<= 1;
        }
        Self { codes }
    }
}

pub(super) struct ParsedJpeg<'a> {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) components: Vec<Component>,
    pub(super) quant_tables: [Option<[u16; 64]>; 4],
    pub(super) dc_tables: [Option<HuffmanDecodeTable>; 4],
    pub(super) ac_tables: [Option<HuffmanDecodeTable>; 4],
    pub(super) restart_interval: u16,
    pub(super) preserved_headers: Vec<Vec<u8>>,
    pub(super) scan_data: &'a [u8],
}

impl ParsedJpeg<'_> {
    pub(super) fn max_h(&self) -> u8 {
        self.components.iter().map(|c| c.h_samp).max().unwrap_or(1)
    }

    pub(super) fn max_v(&self) -> u8 {
        self.components.iter().map(|c| c.v_samp).max().unwrap_or(1)
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "sequential JPEG marker parser keeps marker framing, SOF0, DQT, DHT, DRI, and SOS in one clear loop"
)]
pub(super) fn parse_baseline_jpeg(data: &[u8]) -> Result<ParsedJpeg<'_>, FrameMaskError> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return Err(FrameMaskError::Malformed("missing SOI marker"));
    }
    let mut pos = 2usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut components: Vec<Component> = Vec::new();
    let mut quant_tables: [Option<[u16; 64]>; 4] = [None, None, None, None];
    let mut dc_tables: [Option<HuffmanDecodeTable>; 4] = [None, None, None, None];
    let mut ac_tables: [Option<HuffmanDecodeTable>; 4] = [None, None, None, None];
    let mut restart_interval = 0u16;
    let mut preserved_headers: Vec<Vec<u8>> = Vec::new();
    let mut saw_sof0 = false;

    while pos < data.len() {
        while pos < data.len() && data[pos] != 0xFF {
            pos += 1;
        }
        while pos < data.len() && data[pos] == 0xFF {
            pos += 1;
        }
        if pos >= data.len() {
            break;
        }
        let marker = data[pos];
        pos += 1;
        if marker == 0xD9 {
            return Err(FrameMaskError::Malformed("EOI before SOS"));
        }
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        if pos + 2 > data.len() {
            return Err(FrameMaskError::Malformed("truncated segment length"));
        }
        let seg_len = usize::from(u16::from_be_bytes([data[pos], data[pos + 1]]));
        if seg_len < 2 || pos + seg_len > data.len() {
            return Err(FrameMaskError::Malformed("invalid segment length"));
        }
        let payload = &data[pos + 2..pos + seg_len];
        let raw_segment_start = pos - 2;
        let raw_segment_end = pos + seg_len;
        pos = raw_segment_end;

        match marker {
            0xC0 => {
                // Baseline DCT (SOF0).
                if payload.len() < 6 {
                    return Err(FrameMaskError::Malformed("truncated SOF0"));
                }
                if payload[0] != 8 {
                    return Err(FrameMaskError::Unsupported(
                        "only 8-bit baseline JPEG is supported",
                    ));
                }
                height = u32::from(u16::from_be_bytes([payload[1], payload[2]]));
                width = u32::from(u16::from_be_bytes([payload[3], payload[4]]));
                let num_comp = usize::from(payload[5]);
                if width == 0
                    || height == 0
                    || !(num_comp == 1 || num_comp == 3)
                    || payload.len() != 6 + num_comp * 3
                {
                    return Err(FrameMaskError::Unsupported(
                        "only 1- or 3-component baseline JPEG with positive dimensions is supported",
                    ));
                }
                components.clear();
                for i in 0..num_comp {
                    let id = payload[6 + i * 3];
                    let hv = payload[6 + i * 3 + 1];
                    let h_samp = hv >> 4;
                    let v_samp = hv & 0x0F;
                    let qt_id = payload[6 + i * 3 + 2];
                    if !(1..=4).contains(&h_samp) || !(1..=4).contains(&v_samp) || qt_id >= 4 {
                        return Err(FrameMaskError::Malformed("invalid SOF0 component sampling"));
                    }
                    components.push(Component {
                        id,
                        h_samp,
                        v_samp,
                        qt_id,
                        dc_table: 0,
                        ac_table: 0,
                    });
                }
                saw_sof0 = true;
                preserved_headers.push(data[raw_segment_start..raw_segment_end].to_vec());
            }
            0xC1..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => {
                return Err(FrameMaskError::Unsupported("non-baseline SOF marker"));
            }
            0xDB => {
                // DQT.
                let mut p = 0usize;
                while p < payload.len() {
                    let pq_tq = payload[p];
                    p += 1;
                    let pq = pq_tq >> 4;
                    let tq = usize::from(pq_tq & 0x0F);
                    if tq >= 4 {
                        return Err(FrameMaskError::Malformed("DQT table id out of range"));
                    }
                    let mut table = [0u16; 64];
                    if pq == 0 {
                        if p + 64 > payload.len() {
                            return Err(FrameMaskError::Malformed("truncated 8-bit DQT"));
                        }
                        for (i, &b) in payload[p..p + 64].iter().enumerate() {
                            table[i] = u16::from(b);
                        }
                        p += 64;
                    } else if pq == 1 {
                        if p + 128 > payload.len() {
                            return Err(FrameMaskError::Malformed("truncated 16-bit DQT"));
                        }
                        for i in 0..64 {
                            table[i] =
                                u16::from_be_bytes([payload[p + i * 2], payload[p + i * 2 + 1]]);
                        }
                        p += 128;
                    } else {
                        return Err(FrameMaskError::Malformed("invalid DQT precision"));
                    }
                    quant_tables[tq] = Some(table);
                }
                preserved_headers.push(data[raw_segment_start..raw_segment_end].to_vec());
            }
            0xC4 => {
                // DHT (not preserved verbatim; re-encoded with standard Annex K tables).
                let mut p = 0usize;
                while p < payload.len() {
                    if p + 17 > payload.len() {
                        return Err(FrameMaskError::Malformed("truncated DHT header"));
                    }
                    let tc_th = payload[p];
                    let tc = tc_th >> 4;
                    let th = usize::from(tc_th & 0x0F);
                    if tc > 1 || th >= 4 {
                        return Err(FrameMaskError::Malformed("invalid DHT class/id"));
                    }
                    let mut counts = [0u8; 16];
                    counts.copy_from_slice(&payload[p + 1..p + 17]);
                    p += 17;
                    let total: usize = counts.iter().map(|&c| usize::from(c)).sum();
                    if p + total > payload.len() {
                        return Err(FrameMaskError::Malformed("truncated DHT values"));
                    }
                    let values = payload[p..p + total].to_vec();
                    p += total;
                    let table = HuffmanDecodeTable::from_dht(&counts, values)?;
                    if tc == 0 {
                        dc_tables[th] = Some(table);
                    } else {
                        ac_tables[th] = Some(table);
                    }
                }
            }
            0xDD => {
                // DRI (consumed during decode; omitted on re-encode).
                if payload.len() != 2 {
                    return Err(FrameMaskError::Malformed("invalid DRI length"));
                }
                restart_interval = u16::from_be_bytes([payload[0], payload[1]]);
            }
            0xDA => {
                // SOS.
                if !saw_sof0 {
                    return Err(FrameMaskError::Malformed("SOS before SOF0"));
                }
                if payload.is_empty() {
                    return Err(FrameMaskError::Malformed("empty SOS"));
                }
                let ns = usize::from(payload[0]);
                if ns != components.len() || payload.len() != 1 + ns * 2 + 3 {
                    return Err(FrameMaskError::Unsupported(
                        "only single-scan interleaved baseline JPEG is supported",
                    ));
                }
                let mut ordered = Vec::with_capacity(ns);
                for i in 0..ns {
                    let cs = payload[1 + i * 2];
                    let td_ta = payload[1 + i * 2 + 1];
                    let td = td_ta >> 4;
                    let ta = td_ta & 0x0F;
                    if td >= 4 || ta >= 4 {
                        return Err(FrameMaskError::Malformed("invalid SOS Huffman table id"));
                    }
                    let mut comp = components.iter().find(|c| c.id == cs).cloned().ok_or(
                        FrameMaskError::Malformed("SOS references unknown component"),
                    )?;
                    comp.dc_table = td;
                    comp.ac_table = ta;
                    ordered.push(comp);
                }
                let ss = payload[1 + ns * 2];
                let se = payload[1 + ns * 2 + 1];
                let ah_al = payload[1 + ns * 2 + 2];
                if ss != 0 || se != 63 || ah_al != 0 {
                    return Err(FrameMaskError::Unsupported(
                        "non-baseline SOS spectral bounds",
                    ));
                }
                components = ordered;
                return Ok(ParsedJpeg {
                    width,
                    height,
                    components,
                    quant_tables,
                    dc_tables,
                    ac_tables,
                    restart_interval,
                    preserved_headers,
                    scan_data: &data[pos..],
                });
            }
            0xE0..=0xEF | 0xFE => {
                // APP0..APP15 / COM headers preserved verbatim.
                preserved_headers.push(data[raw_segment_start..raw_segment_end].to_vec());
            }
            _ => {}
        }
    }
    Err(FrameMaskError::Malformed("missing SOS marker"))
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u32,
    bits: u8,
}

impl<'a> BitReader<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            buf: 0,
            bits: 0,
        }
    }

    fn next_byte(&mut self) -> Result<u8, FrameMaskError> {
        if self.pos >= self.data.len() {
            return Err(FrameMaskError::Malformed("unexpected end of scan data"));
        }
        let byte = self.data[self.pos];
        self.pos += 1;
        if byte == 0xFF {
            if self.pos >= self.data.len() {
                return Err(FrameMaskError::Malformed("truncated marker in scan"));
            }
            let next = self.data[self.pos];
            if next == 0x00 {
                self.pos += 1;
                return Ok(0xFF);
            }
            // Marker encountered (e.g., EOI or RST): rewind before `0xFF` and pad zeros.
            self.pos -= 1;
            return Ok(0x00);
        }
        Ok(byte)
    }

    fn read_bit(&mut self) -> Result<u8, FrameMaskError> {
        if self.bits == 0 {
            let b = self.next_byte()?;
            self.buf = u32::from(b);
            self.bits = 8;
        }
        self.bits -= 1;
        Ok(((self.buf >> self.bits) & 1) as u8)
    }

    fn read_bits(&mut self, count: u8) -> Result<u16, FrameMaskError> {
        let mut val = 0u16;
        for _ in 0..count {
            val = (val << 1) | u16::from(self.read_bit()?);
        }
        Ok(val)
    }

    fn decode_huffman(&mut self, table: &HuffmanDecodeTable) -> Result<u8, FrameMaskError> {
        let mut code = 0i32;
        for &(min_code, max_code, offset) in &table.levels {
            code = (code << 1) | i32::from(self.read_bit()?);
            if code <= max_code && code >= min_code {
                let idx = offset + usize::try_from(code - min_code).unwrap_or(0);
                return table
                    .values
                    .get(idx)
                    .copied()
                    .ok_or(FrameMaskError::Malformed("Huffman symbol out of range"));
            }
        }
        Err(FrameMaskError::Malformed("invalid Huffman code in scan"))
    }

    fn consume_restart_marker(&mut self) -> Result<(), FrameMaskError> {
        self.buf = 0;
        self.bits = 0;
        while self.pos < self.data.len() && self.data[self.pos] == 0xFF {
            if self.pos + 1 < self.data.len() && (0xD0..=0xD7).contains(&self.data[self.pos + 1]) {
                self.pos += 2;
                return Ok(());
            }
            if self.pos + 1 < self.data.len() && self.data[self.pos + 1] == 0xFF {
                self.pos += 1;
                continue;
            }
            break;
        }
        Err(FrameMaskError::Malformed("expected JPEG restart marker"))
    }
}

fn extend_sign(bits: u16, size: u8) -> i16 {
    if size == 0 {
        return 0;
    }
    let half = 1u16 << (size - 1);
    let val = i32::from(bits);
    let out = if bits < half {
        val - ((1i32 << size) - 1)
    } else {
        val
    };
    #[expect(
        clippy::cast_possible_truncation,
        reason = "JPEG coefficient categories are 0..=11 so values fit in [-2047, 2047]"
    )]
    {
        out as i16
    }
}

pub(super) fn decode_scan_blocks(
    parsed: &ParsedJpeg<'_>,
) -> Result<Vec<[i16; 64]>, FrameMaskError> {
    let max_h = parsed.max_h();
    let max_v = parsed.max_v();
    let mcu_w = u32::from(max_h) * 8;
    let mcu_h = u32::from(max_v) * 8;
    let mcu_cols = parsed.width.div_ceil(mcu_w);
    let mcu_rows = parsed.height.div_ceil(mcu_h);
    let blocks_per_mcu: usize = parsed
        .components
        .iter()
        .map(|c| usize::from(c.h_samp) * usize::from(c.v_samp))
        .sum();
    let total_mcus = usize::try_from(mcu_cols)
        .ok()
        .and_then(|c| {
            usize::try_from(mcu_rows)
                .ok()
                .and_then(|r| c.checked_mul(r))
        })
        .ok_or(FrameMaskError::Malformed("MCU count overflow"))?;
    let total_blocks = total_mcus
        .checked_mul(blocks_per_mcu)
        .ok_or(FrameMaskError::Malformed("block count overflow"))?;
    // Cap decoded block count to protect against hostile dimensions (up to ~64 megapixels).
    if total_blocks > 2_000_000 {
        return Err(FrameMaskError::Unsupported(
            "JPEG exceeds maximum supported dimensions",
        ));
    }

    let mut blocks = Vec::with_capacity(total_blocks);
    let mut reader = BitReader::new(parsed.scan_data);
    let mut dc_pred = [0i16; 4];
    let dri = usize::from(parsed.restart_interval);

    for mcu_idx in 0..total_mcus {
        if dri > 0 && mcu_idx > 0 && mcu_idx % dri == 0 {
            reader.consume_restart_marker()?;
            dc_pred = [0i16; 4];
        }
        for (c_idx, comp) in parsed.components.iter().enumerate() {
            let dc_table = parsed.dc_tables[usize::from(comp.dc_table)]
                .as_ref()
                .ok_or(FrameMaskError::Malformed("missing DC Huffman table"))?;
            let ac_table = parsed.ac_tables[usize::from(comp.ac_table)]
                .as_ref()
                .ok_or(FrameMaskError::Malformed("missing AC Huffman table"))?;
            let count = usize::from(comp.h_samp) * usize::from(comp.v_samp);
            for _ in 0..count {
                let mut block = [0i16; 64];
                let s = reader.decode_huffman(dc_table)?;
                if s > 11 {
                    return Err(FrameMaskError::Malformed("DC category out of range"));
                }
                let diff = if s == 0 {
                    0
                } else {
                    extend_sign(reader.read_bits(s)?, s)
                };
                dc_pred[c_idx] = dc_pred[c_idx].wrapping_add(diff);
                block[0] = dc_pred[c_idx];

                let mut k = 1usize;
                while k < 64 {
                    let rs = reader.decode_huffman(ac_table)?;
                    if rs == 0x00 {
                        break;
                    }
                    let run = usize::from(rs >> 4);
                    let size = rs & 0x0F;
                    if size == 0 {
                        if run == 15 {
                            k += 16;
                            continue;
                        }
                        break;
                    }
                    if size > 10 {
                        return Err(FrameMaskError::Malformed("AC category out of range"));
                    }
                    k += run;
                    if k >= 64 {
                        return Err(FrameMaskError::Malformed("AC run exceeds 64 coefficients"));
                    }
                    block[k] = extend_sign(reader.read_bits(size)?, size);
                    k += 1;
                }
                blocks.push(block);
            }
        }
    }

    Ok(blocks)
}

struct BitWriter {
    out: Vec<u8>,
    buf: u32,
    bits: u8,
}

impl BitWriter {
    fn with_capacity(cap: usize) -> Self {
        Self {
            out: Vec::with_capacity(cap),
            buf: 0,
            bits: 0,
        }
    }

    fn write_bits(&mut self, value: u16, count: u8) {
        if count == 0 {
            return;
        }
        self.buf = (self.buf << count) | u32::from(value);
        self.bits += count;
        while self.bits >= 8 {
            self.bits -= 8;
            let byte = ((self.buf >> self.bits) & 0xFF) as u8;
            self.out.push(byte);
            if byte == 0xFF {
                self.out.push(0x00);
            }
        }
        self.buf &= (1u32 << self.bits) - 1;
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            let pad = 8 - self.bits;
            let byte = (((self.buf << pad) | ((1u32 << pad) - 1)) & 0xFF) as u8;
            self.out.push(byte);
            if byte == 0xFF {
                self.out.push(0x00);
            }
        }
        self.out
    }
}

fn value_category_and_bits(val: i16) -> (u8, u16) {
    if val == 0 {
        return (0, 0);
    }
    let abs = val.unsigned_abs();
    let cat = u8::try_from(16 - abs.leading_zeros()).expect("invariant: 1..=16 fits in u8");
    let bits = if val > 0 {
        abs
    } else {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "val < 0 and (1 << cat) - 1 + val is in [0, (1 << (cat - 1)) - 1]"
        )]
        {
            (((1i32 << cat) - 1) + i32::from(val)) as u16
        }
    };
    (cat, bits)
}

fn write_dht(out: &mut Vec<u8>, tc_th: u8, counts: &[u8; 16], values: &[u8]) {
    let seg_len = u16::try_from(2 + 1 + 16 + values.len()).expect("invariant: DHT fits in u16");
    out.extend_from_slice(&[0xFF, 0xC4]);
    out.extend_from_slice(&seg_len.to_be_bytes());
    out.push(tc_th);
    out.extend_from_slice(counts);
    out.extend_from_slice(values);
}

pub(super) fn reencode_baseline_jpeg(
    parsed: &ParsedJpeg<'_>,
    blocks: &[[i16; 64]],
) -> Result<Vec<u8>, FrameMaskError> {
    let dc_luma = HuffmanEncodeTable::from_spec(&DC_LUMA_BITS, &DC_LUMA_VALS);
    let ac_luma = HuffmanEncodeTable::from_spec(&AC_LUMA_BITS, &AC_LUMA_VALS);
    let dc_chroma = HuffmanEncodeTable::from_spec(&DC_CHROMA_BITS, &DC_CHROMA_VALS);
    let ac_chroma = HuffmanEncodeTable::from_spec(&AC_CHROMA_BITS, &AC_CHROMA_VALS);

    let mut out = Vec::with_capacity(parsed.scan_data.len() + 1024);
    out.extend_from_slice(&[0xFF, 0xD8]);
    for seg in &parsed.preserved_headers {
        out.extend_from_slice(seg);
    }
    write_dht(&mut out, 0x00, &DC_LUMA_BITS, &DC_LUMA_VALS);
    write_dht(&mut out, 0x10, &AC_LUMA_BITS, &AC_LUMA_VALS);
    if parsed.components.len() > 1 {
        write_dht(&mut out, 0x01, &DC_CHROMA_BITS, &DC_CHROMA_VALS);
        write_dht(&mut out, 0x11, &AC_CHROMA_BITS, &AC_CHROMA_VALS);
    }

    // Write SOS header.
    let ns = u8::try_from(parsed.components.len())
        .map_err(|_| FrameMaskError::Malformed("component count overflow"))?;
    let sos_len = u16::from(6 + 2 * ns);
    out.extend_from_slice(&[0xFF, 0xDA]);
    out.extend_from_slice(&sos_len.to_be_bytes());
    out.push(ns);
    for (idx, comp) in parsed.components.iter().enumerate() {
        out.push(comp.id);
        out.push(if idx == 0 { 0x00 } else { 0x11 });
    }
    out.extend_from_slice(&[0, 63, 0]);

    let max_h = parsed.max_h();
    let max_v = parsed.max_v();
    let mcu_cols = parsed.width.div_ceil(u32::from(max_h) * 8);
    let mcu_rows = parsed.height.div_ceil(u32::from(max_v) * 8);
    let total_mcus = usize::try_from(mcu_cols * mcu_rows).unwrap_or(0);

    let mut writer = BitWriter::with_capacity(parsed.scan_data.len().max(256));
    let mut dc_pred = [0i16; 4];
    let mut block_idx = 0usize;

    for _ in 0..total_mcus {
        for (c_idx, comp) in parsed.components.iter().enumerate() {
            let (dc_tbl, ac_tbl) = if c_idx == 0 {
                (&dc_luma, &ac_luma)
            } else {
                (&dc_chroma, &ac_chroma)
            };
            let count = usize::from(comp.h_samp) * usize::from(comp.v_samp);
            for _ in 0..count {
                let block = &blocks[block_idx];
                block_idx += 1;

                let diff = block[0].wrapping_sub(dc_pred[c_idx]);
                dc_pred[c_idx] = block[0];
                let (cat, bits) = value_category_and_bits(diff);
                if cat > 11 {
                    return Err(FrameMaskError::Malformed("encoded DC diff out of range"));
                }
                let (h_code, h_len) = dc_tbl.codes[usize::from(cat)];
                writer.write_bits(h_code, h_len);
                writer.write_bits(bits, cat);

                let mut run = 0u8;
                for &coeff in &block[1..64] {
                    if coeff == 0 {
                        run += 1;
                    } else {
                        while run >= 16 {
                            let (z_code, z_len) = ac_tbl.codes[0xF0];
                            writer.write_bits(z_code, z_len);
                            run -= 16;
                        }
                        let (ac_cat, ac_bits) = value_category_and_bits(coeff);
                        if ac_cat > 10 {
                            return Err(FrameMaskError::Malformed("encoded AC coeff out of range"));
                        }
                        let sym = (run << 4) | ac_cat;
                        let (a_code, a_len) = ac_tbl.codes[usize::from(sym)];
                        writer.write_bits(a_code, a_len);
                        writer.write_bits(ac_bits, ac_cat);
                        run = 0;
                    }
                }
                if run > 0 {
                    let (eob_code, eob_len) = ac_tbl.codes[0x00];
                    writer.write_bits(eob_code, eob_len);
                }
            }
        }
    }

    out.extend_from_slice(&writer.finish());
    out.extend_from_slice(&[0xFF, 0xD9]);
    Ok(out)
}

/// Zigzag index table: `ZIGZAG[zz] = natural_index` (`row * 8 + col`).
const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

pub(super) fn idct_8x8(zigzag: &[i16; 64], quant: &[u16; 64]) -> [f32; 64] {
    let mut coeff = [0.0f32; 64];
    for i in 0..64 {
        coeff[ZIGZAG[i]] = f32::from(zigzag[i]) * f32::from(quant[i]);
    }
    let mut temp = [0.0f32; 64];
    for y in 0..8 {
        for x in 0..8 {
            let mut sum = 0.0f32;
            for u in 0..8 {
                let cu = if u == 0 {
                    std::f32::consts::FRAC_1_SQRT_2
                } else {
                    1.0
                };
                #[expect(clippy::cast_precision_loss, reason = "u and x are in 0..8")]
                let angle = ((2 * x + 1) * u) as f32 * std::f32::consts::PI / 16.0;
                sum += cu * coeff[y * 8 + u] * angle.cos();
            }
            temp[y * 8 + x] = 0.5 * sum;
        }
    }
    let mut out = [0.0f32; 64];
    for x in 0..8 {
        for y in 0..8 {
            let mut sum = 0.0f32;
            for v in 0..8 {
                let cv = if v == 0 {
                    std::f32::consts::FRAC_1_SQRT_2
                } else {
                    1.0
                };
                #[expect(clippy::cast_precision_loss, reason = "v and y are in 0..8")]
                let angle = ((2 * y + 1) * v) as f32 * std::f32::consts::PI / 16.0;
                sum += cv * temp[v * 8 + x] * angle.cos();
            }
            out[y * 8 + x] = 0.5 * sum;
        }
    }
    out
}

pub(super) fn fdct_8x8_quant(spatial: &[f32; 64], quant: &[u8; 64]) -> [i16; 64] {
    let mut temp = [0.0f32; 64];
    for y in 0..8 {
        for u in 0..8 {
            let cu = if u == 0 {
                std::f32::consts::FRAC_1_SQRT_2
            } else {
                1.0
            };
            let mut sum = 0.0f32;
            for x in 0..8 {
                #[expect(clippy::cast_precision_loss, reason = "u and x are in 0..8")]
                let angle = ((2 * x + 1) * u) as f32 * std::f32::consts::PI / 16.0;
                sum += spatial[y * 8 + x] * angle.cos();
            }
            temp[y * 8 + u] = 0.5 * cu * sum;
        }
    }
    let mut natural = [0.0f32; 64];
    for u in 0..8 {
        for v in 0..8 {
            let cv = if v == 0 {
                std::f32::consts::FRAC_1_SQRT_2
            } else {
                1.0
            };
            let mut sum = 0.0f32;
            for y in 0..8 {
                #[expect(clippy::cast_precision_loss, reason = "v and y are in 0..8")]
                let angle = ((2 * y + 1) * v) as f32 * std::f32::consts::PI / 16.0;
                sum += temp[y * 8 + u] * angle.cos();
            }
            natural[v * 8 + u] = 0.5 * cv * sum;
        }
    }
    let mut zigzag = [0i16; 64];
    for i in 0..64 {
        let q = f32::from(quant[i].max(1));
        let limit = if i == 0 { 2047.0 } else { 1023.0 };
        #[expect(
            clippy::cast_possible_truncation,
            reason = "clamped to [-2047, 2047] before cast"
        )]
        {
            zigzag[i] = (natural[ZIGZAG[i]] / q).round().clamp(-limit, limit) as i16;
        }
    }
    zigzag
}

pub(super) fn clamp_u8(v: f32) -> u8 {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to [0.0, 255.0]"
    )]
    {
        v.round().clamp(0.0, 255.0) as u8
    }
}

// ITU-T T.81 Annex K.3.3 standard baseline Huffman tables.
const DC_LUMA_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const DC_LUMA_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

const DC_CHROMA_BITS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const DC_CHROMA_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

const AC_LUMA_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7D];
const AC_LUMA_VALS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08, 0x23, 0x42, 0xB1, 0xC1, 0x15, 0x52, 0xD1, 0xF0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7,
    0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4, 0xC5,
    0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE1, 0xE2,
    0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
    0xF9, 0xFA,
];

const AC_CHROMA_BITS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77];
const AC_CHROMA_VALS: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xA1, 0xB1, 0xC1, 0x09, 0x23, 0x33, 0x52, 0xF0,
    0x15, 0x62, 0x72, 0xD1, 0x0A, 0x16, 0x24, 0x34, 0xE1, 0x25, 0xF1, 0x17, 0x18, 0x19, 0x1A, 0x26,
    0x27, 0x28, 0x29, 0x2A, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5,
    0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3,
    0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA,
    0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
    0xF9, 0xFA,
];
