//! Pure-Rust baseline JPEG rectangular box blanking for Live view and Run
//! trace frames (ADRs 0031 and 0092, issue #1044).
//!
//! Chromium's `Page.startScreencast` and `Page.captureScreenshot` produce
//! 8-bit baseline DCT JPEGs (`SOF0`). When one or more sensitive field boxes
//! (password inputs, Secret-filled fields, or typed-input fields in traces)
//! must be blanked, [`blank_jpeg_boxes`] parses the baseline scan, replaces
//! every overlapping 8x8 DCT block's coefficients with a uniform flat dark
//! charcoal fill (DC constant, all 63 AC coefficients zero, chroma neutral)
//! while preserving every non-overlapping block losslessly, and re-encodes the
//! entropy stream with ITU-T T.81 Annex K baseline Huffman tables.
//!
//! Failure is strictly closed: if `boxes` is non-empty and the frame is not a
//! valid baseline DCT JPEG (or a 0x0 empty stub frame), [`blank_jpeg_boxes`]
//! returns an error so unblanked pixels are never forwarded.

mod codec;
#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::fmt;

use self::codec::{
    Component, ParsedJpeg, clamp_u8, decode_scan_blocks, fdct_8x8_quant, idct_8x8,
    parse_baseline_jpeg, reencode_baseline_jpeg,
};

/// A CSS-pixel bounding box inside a page's viewport.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewportBox {
    /// Left edge in CSS pixels from the viewport origin.
    pub x: f64,
    /// Top edge in CSS pixels from the viewport origin.
    pub y: f64,
    /// Box width in CSS pixels.
    pub width: f64,
    /// Box height in CSS pixels.
    pub height: f64,
    /// Viewport width in CSS pixels when the box was observed.
    pub viewport_width: f64,
    /// Viewport height in CSS pixels when the box was observed.
    pub viewport_height: f64,
}

impl ViewportBox {
    /// Maps this CSS-pixel box into pixel coordinates on an image of size
    /// `(image_width, image_height)` with `margin_css` outward padding so
    /// focus rings and anti-aliased borders never leak.
    #[must_use]
    pub fn to_pixel_rect(
        self,
        image_width: u32,
        image_height: u32,
        margin_css: f64,
    ) -> Option<PixelRect> {
        if !self.x.is_finite()
            || !self.y.is_finite()
            || !self.width.is_finite()
            || !self.height.is_finite()
            || !self.viewport_width.is_finite()
            || !self.viewport_height.is_finite()
            || self.width <= 0.0
            || self.height <= 0.0
            || self.viewport_width <= 0.0
            || self.viewport_height <= 0.0
            || image_width == 0
            || image_height == 0
        {
            return None;
        }
        let scale_x = f64::from(image_width) / self.viewport_width;
        let scale_y = f64::from(image_height) / self.viewport_height;
        let left = ((self.x - margin_css) * scale_x).floor().max(0.0);
        let top = ((self.y - margin_css) * scale_y).floor().max(0.0);
        let right = ((self.x + self.width + margin_css) * scale_x)
            .ceil()
            .min(f64::from(image_width));
        let bottom = ((self.y + self.height + margin_css) * scale_y)
            .ceil()
            .min(f64::from(image_height));
        if right <= left || bottom <= top {
            return None;
        }
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to [0.0, u32::MAX] via image_width/image_height above"
        )]
        Some(PixelRect {
            left: left as u32,
            top: top as u32,
            right: right as u32,
            bottom: bottom as u32,
        })
    }
}

/// An axis-aligned rectangle in JPEG pixel coordinates (`left < right`,
/// `top < bottom`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelRect {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

impl PixelRect {
    const fn overlaps(self, left: u32, top: u32, right: u32, bottom: u32) -> bool {
        self.left < right && left < self.right && self.top < bottom && top < self.bottom
    }
}

/// Decoded RGB image (`width * height * 3` bytes, row-major R, G, B).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedRgb {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl DecodedRgb {
    /// Returns `(r, g, b)` at `(x, y)` or `None` if out of bounds.
    #[must_use]
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 3]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let idx = usize::try_from(y * self.width + x).ok()?.checked_mul(3)?;
        Some([self.pixels[idx], self.pixels[idx + 1], self.pixels[idx + 2]])
    }
}

/// Why a JPEG frame could not be blanked or decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrameMaskError {
    /// The byte stream is not a valid JPEG or is truncated.
    Malformed(&'static str),
    /// The JPEG uses a non-baseline SOF (such as progressive DCT) or
    /// unsupported precision/component count.
    Unsupported(&'static str),
}

impl fmt::Display for FrameMaskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(msg) => write!(f, "malformed JPEG frame: {msg}"),
            Self::Unsupported(msg) => write!(f, "unsupported JPEG frame: {msg}"),
        }
    }
}

impl std::error::Error for FrameMaskError {}

/// Default CSS-pixel padding added around each blanked box so anti-aliased
/// borders and focus rings are covered.
const BOX_MARGIN_CSS: f64 = 2.0;

/// Blanks every box in `boxes` inside baseline DCT JPEG `jpeg`, returning the
/// original bytes borrowed when `boxes` is empty or the frame is a 0x0 stub
/// (`FF D8 FF D9`).
///
/// # Errors
///
/// Returns [`FrameMaskError`] when `boxes` is non-empty and `jpeg` is malformed
/// or not an 8-bit baseline DCT JPEG (`SOF0`).
pub fn blank_jpeg_boxes<'a>(
    jpeg: &'a [u8],
    boxes: &[ViewportBox],
) -> Result<Cow<'a, [u8]>, FrameMaskError> {
    if boxes.is_empty() {
        return Ok(Cow::Borrowed(jpeg));
    }
    if jpeg == [0xFF, 0xD8, 0xFF, 0xD9] {
        return Ok(Cow::Borrowed(jpeg));
    }
    let parsed = parse_baseline_jpeg(jpeg)?;
    let rects: Vec<PixelRect> = boxes
        .iter()
        .filter_map(|b| b.to_pixel_rect(parsed.width, parsed.height, BOX_MARGIN_CSS))
        .collect();
    if rects.is_empty() {
        return Ok(Cow::Borrowed(jpeg));
    }

    let mut blocks = decode_scan_blocks(&parsed)?;
    let max_h = parsed.max_h();
    let max_v = parsed.max_v();
    let mcu_w = u32::from(max_h) * 8;
    let mcu_h = u32::from(max_v) * 8;
    let mcu_cols = parsed.width.div_ceil(mcu_w);
    let mcu_rows = parsed.height.div_ceil(mcu_h);

    // Target flat dark charcoal fill for luma (`Y ≈ 28`, level-shifted `-100`).
    // In 8x8 DCT, a flat block of value `v` has unquantized DC = `8 * v`.
    let q_y_dc = i32::from(
        parsed.quant_tables[usize::from(parsed.components[0].qt_id)]
            .as_ref()
            .ok_or(FrameMaskError::Malformed("missing luma quantization table"))?[0],
    )
    .max(1);
    let blank_y_dc = i16::try_from((-800_i32 / q_y_dc).clamp(-1023, 1023)).unwrap_or(-100);

    let mut block_idx = 0usize;
    for mcu_y in 0..mcu_rows {
        let mcu_top = mcu_y * mcu_h;
        let mcu_bottom = mcu_top + mcu_h;
        for mcu_x in 0..mcu_cols {
            let mcu_left = mcu_x * mcu_w;
            let mcu_right = mcu_left + mcu_w;
            let mcu_overlaps = rects
                .iter()
                .any(|r| r.overlaps(mcu_left, mcu_top, mcu_right, mcu_bottom));
            for (comp_pos, comp) in parsed.components.iter().enumerate() {
                for vy in 0..comp.v_samp {
                    for hx in 0..comp.h_samp {
                        if mcu_overlaps {
                            if comp_pos == 0 {
                                let bx_left = mcu_left + u32::from(hx) * 8;
                                let by_top = mcu_top + u32::from(vy) * 8;
                                let block_overlaps = rects
                                    .iter()
                                    .any(|r| r.overlaps(bx_left, by_top, bx_left + 8, by_top + 8));
                                if block_overlaps {
                                    blocks[block_idx] = [0i16; 64];
                                    blocks[block_idx][0] = blank_y_dc;
                                }
                            } else {
                                // Neutral chroma across the overlapping MCU so
                                // 4:2:0 subsampling never bleeds color from the
                                // blanked field.
                                blocks[block_idx] = [0i16; 64];
                            }
                        }
                        block_idx += 1;
                    }
                }
            }
        }
    }

    let encoded = reencode_baseline_jpeg(&parsed, &blocks)?;
    Ok(Cow::Owned(encoded))
}

/// Decodes a baseline DCT JPEG (`SOF0`) into an RGB image (`DecodedRgb`).
///
/// # Errors
///
/// Returns [`FrameMaskError`] if `jpeg` is malformed or uses an unsupported
/// JPEG profile.
pub fn decode_jpeg_rgb(jpeg: &[u8]) -> Result<DecodedRgb, FrameMaskError> {
    let parsed = parse_baseline_jpeg(jpeg)?;
    let blocks = decode_scan_blocks(&parsed)?;
    let max_h = parsed.max_h();
    let max_v = parsed.max_v();
    let mcu_w = usize::from(max_h) * 8;
    let mcu_h = usize::from(max_v) * 8;
    let width = usize::try_from(parsed.width).map_err(|_| FrameMaskError::Malformed("width"))?;
    let height = usize::try_from(parsed.height).map_err(|_| FrameMaskError::Malformed("height"))?;
    let mcu_cols = width.div_ceil(mcu_w);
    let mcu_rows = height.div_ceil(mcu_h);

    let total_pixels = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(3))
        .ok_or(FrameMaskError::Malformed("image dimensions overflow"))?;
    let mut pixels = vec![0u8; total_pixels];

    // Pre-fetch quantization tables for each component.
    let mut comp_qt = Vec::with_capacity(parsed.components.len());
    for comp in &parsed.components {
        let qt = parsed.quant_tables[usize::from(comp.qt_id)]
            .as_ref()
            .ok_or(FrameMaskError::Malformed("missing quantization table"))?;
        comp_qt.push(qt);
    }

    let mut block_idx = 0usize;
    let mut mcu_planes: Vec<Vec<f32>> = parsed
        .components
        .iter()
        .map(|c| vec![0.0; usize::from(c.h_samp) * 8 * usize::from(c.v_samp) * 8])
        .collect();

    for mcu_y in 0..mcu_rows {
        for mcu_x in 0..mcu_cols {
            for (c_idx, comp) in parsed.components.iter().enumerate() {
                let plane_w = usize::from(comp.h_samp) * 8;
                let qt = comp_qt[c_idx];
                for vy in 0..usize::from(comp.v_samp) {
                    for hx in 0..usize::from(comp.h_samp) {
                        let spatial = idct_8x8(&blocks[block_idx], qt);
                        block_idx += 1;
                        for py in 0..8 {
                            let row_start = (vy * 8 + py) * plane_w + hx * 8;
                            mcu_planes[c_idx][row_start..row_start + 8]
                                .copy_from_slice(&spatial[py * 8..py * 8 + 8]);
                        }
                    }
                }
            }

            let y_base = mcu_y * mcu_h;
            let x_base = mcu_x * mcu_w;
            for py in 0..mcu_h {
                let img_y = y_base + py;
                if img_y >= height {
                    break;
                }
                for px in 0..mcu_w {
                    let img_x = x_base + px;
                    if img_x >= width {
                        break;
                    }
                    let (r, g, b) = if parsed.components.len() == 1 {
                        let c0 = &parsed.components[0];
                        let sy = py * usize::from(c0.v_samp) / usize::from(max_v);
                        let sx = px * usize::from(c0.h_samp) / usize::from(max_h);
                        let y_val = mcu_planes[0][sy * (usize::from(c0.h_samp) * 8) + sx] + 128.0;
                        let v = clamp_u8(y_val);
                        (v, v, v)
                    } else {
                        let sample = |comp_idx: usize| -> f32 {
                            let comp = &parsed.components[comp_idx];
                            let sy = py * usize::from(comp.v_samp) / usize::from(max_v);
                            let sx = px * usize::from(comp.h_samp) / usize::from(max_h);
                            mcu_planes[comp_idx][sy * (usize::from(comp.h_samp) * 8) + sx]
                        };
                        let y_val = sample(0) + 128.0;
                        let cb = sample(1);
                        let cr = sample(2);
                        let r = clamp_u8(y_val + 1.402 * cr);
                        let g = clamp_u8(y_val - 0.344_136 * cb - 0.714_136 * cr);
                        let b = clamp_u8(y_val + 1.772 * cb);
                        (r, g, b)
                    };
                    let out = (img_y * width + img_x) * 3;
                    pixels[out] = r;
                    pixels[out + 1] = g;
                    pixels[out + 2] = b;
                }
            }
        }
    }

    Ok(DecodedRgb {
        width: parsed.width,
        height: parsed.height,
        pixels,
    })
}

/// Generates a valid 8-bit baseline 4:4:4 JPEG from an RGB buffer (dimensions
/// must be positive; primarily for tests and synthetic fixtures).
///
/// # Errors
///
/// Returns [`FrameMaskError`] if dimensions are zero or `rgb.len()` does not
/// match `width * height * 3`.
pub fn encode_baseline_rgb_jpeg(
    width: u16,
    height: u16,
    rgb: &[u8],
) -> Result<Vec<u8>, FrameMaskError> {
    let width_px = usize::from(width);
    let height_px = usize::from(height);
    if width_px == 0 || height_px == 0 || rgb.len() != width_px * height_px * 3 {
        return Err(FrameMaskError::Malformed("invalid RGB dimensions"));
    }
    let mcu_cols = width_px.div_ceil(8);
    let mcu_rows = height_px.div_ceil(8);
    let mut blocks = Vec::with_capacity(mcu_cols * mcu_rows * 3);

    // Simple uniform quantization tables (all 1s -> near-lossless 8x8 DCT for crisp tests).
    let qt_bytes = [1u8; 64];
    for mcu_row in 0..mcu_rows {
        for mcu_col in 0..mcu_cols {
            let mut luma_block = [0.0f32; 64];
            let mut blue_chroma = [0.0f32; 64];
            let mut red_chroma = [0.0f32; 64];
            for row in 0..8 {
                let src_y = (mcu_row * 8 + row).min(height_px - 1);
                for col in 0..8 {
                    let src_x = (mcu_col * 8 + col).min(width_px - 1);
                    let off = (src_y * width_px + src_x) * 3;
                    let red = f32::from(rgb[off]);
                    let green = f32::from(rgb[off + 1]);
                    let blue = f32::from(rgb[off + 2]);
                    let idx = row * 8 + col;
                    luma_block[idx] = (0.299 * red + 0.587 * green + 0.114 * blue) - 128.0;
                    blue_chroma[idx] = -0.168_736 * red - 0.331_264 * green + 0.5 * blue;
                    red_chroma[idx] = 0.5 * red - 0.418_688 * green - 0.081_312 * blue;
                }
            }
            blocks.push(fdct_8x8_quant(&luma_block, &qt_bytes));
            blocks.push(fdct_8x8_quant(&blue_chroma, &qt_bytes));
            blocks.push(fdct_8x8_quant(&red_chroma, &qt_bytes));
        }
    }

    let mut dqt_seg = Vec::with_capacity(2 + 2 + 65);
    dqt_seg.extend_from_slice(&[0xFF, 0xDB, 0x00, 67, 0x00]);
    dqt_seg.extend_from_slice(&qt_bytes);

    let mut sof_seg = Vec::with_capacity(2 + 17);
    sof_seg.extend_from_slice(&[0xFF, 0xC0, 0x00, 17, 8]);
    sof_seg.extend_from_slice(&height.to_be_bytes());
    sof_seg.extend_from_slice(&width.to_be_bytes());
    sof_seg.extend_from_slice(&[3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0]);

    let parsed = ParsedJpeg {
        width: u32::from(width),
        height: u32::from(height),
        components: vec![
            Component {
                id: 1,
                h_samp: 1,
                v_samp: 1,
                qt_id: 0,
                dc_table: 0,
                ac_table: 0,
            },
            Component {
                id: 2,
                h_samp: 1,
                v_samp: 1,
                qt_id: 0,
                dc_table: 1,
                ac_table: 1,
            },
            Component {
                id: 3,
                h_samp: 1,
                v_samp: 1,
                qt_id: 0,
                dc_table: 1,
                ac_table: 1,
            },
        ],
        quant_tables: [Some([1u16; 64]), None, None, None],
        dc_tables: [None, None, None, None],
        ac_tables: [None, None, None, None],
        restart_interval: 0,
        preserved_headers: vec![dqt_seg, sof_seg],
        scan_data: &[],
    };
    reencode_baseline_jpeg(&parsed, &blocks)
}
