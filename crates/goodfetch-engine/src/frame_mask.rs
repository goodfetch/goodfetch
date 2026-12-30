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
//! Failure is strictly closed: if `boxes` is non-empty and any box has
//! degenerate/non-finite geometry or the frame is not a valid baseline DCT
//! JPEG (or a 0x0 empty stub frame), [`blank_jpeg_boxes`] returns an error so
//! unblanked pixels are never forwarded.

mod codec;
#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::fmt;

use self::codec::{decode_scan_blocks, parse_baseline_jpeg, reencode_baseline_jpeg};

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
    /// Whether this box has finite coordinates/extents and strictly positive
    /// box and viewport dimensions.
    #[must_use]
    pub fn is_valid(self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.viewport_width.is_finite()
            && self.viewport_height.is_finite()
            && (self.x + self.width).is_finite()
            && (self.y + self.height).is_finite()
            && self.width > 0.0
            && self.height > 0.0
            && self.viewport_width > 0.0
            && self.viewport_height > 0.0
    }

    /// Maps this CSS-pixel box into pixel coordinates on an image of size
    /// `(image_width, image_height)` with `margin_css` outward padding so
    /// focus rings and anti-aliased borders never leak. Returns `None` if the
    /// box is invalid or lies completely outside the image frame.
    #[must_use]
    pub fn to_pixel_rect(
        self,
        image_width: u32,
        image_height: u32,
        margin_css: f64,
    ) -> Option<PixelRect> {
        if !self.is_valid() || !margin_css.is_finite() || image_width == 0 || image_height == 0 {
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

/// Why a JPEG frame could not be blanked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrameMaskError {
    /// The byte stream is not a valid JPEG, is truncated, or a mask box has
    /// invalid/degenerate geometry.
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
/// original bytes borrowed when `boxes` is empty, all valid boxes lie outside
/// the frame, or the frame is a 0x0 stub (`FF D8 FF D9`).
///
/// # Errors
///
/// Returns [`FrameMaskError`] when `boxes` is non-empty and any box has
/// invalid/degenerate geometry (`NaN`, non-finite, or `<= 0` dimensions or
/// viewport), or `jpeg` is malformed/truncated or not an 8-bit baseline DCT
/// JPEG (`SOF0`).
pub fn blank_jpeg_boxes<'a>(
    jpeg: &'a [u8],
    boxes: &[ViewportBox],
) -> Result<Cow<'a, [u8]>, FrameMaskError> {
    if boxes.is_empty() {
        return Ok(Cow::Borrowed(jpeg));
    }
    if boxes.iter().any(|b| !b.is_valid()) {
        return Err(FrameMaskError::Malformed("invalid mask box geometry"));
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
    let luma_comp = parsed
        .components
        .iter()
        .find(|c| c.id == parsed.luma_comp_id)
        .ok_or(FrameMaskError::Malformed("missing luma component"))?;
    let q_y_dc = i32::from(
        parsed.quant_tables[usize::from(luma_comp.qt_id)]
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
            for comp in &parsed.components {
                let is_luma = comp.id == parsed.luma_comp_id;
                let h_samp = u32::from(comp.h_samp);
                let v_samp = u32::from(comp.v_samp);
                for vy in 0..v_samp {
                    for hx in 0..h_samp {
                        if mcu_overlaps {
                            if is_luma {
                                let bx_left = mcu_left + (hx * mcu_w) / h_samp;
                                let bx_right = mcu_left + ((hx + 1) * mcu_w).div_ceil(h_samp);
                                let by_top = mcu_top + (vy * mcu_h) / v_samp;
                                let by_bottom = mcu_top + ((vy + 1) * mcu_h).div_ceil(v_samp);
                                let block_overlaps = rects
                                    .iter()
                                    .any(|r| r.overlaps(bx_left, by_top, bx_right, by_bottom));
                                if block_overlaps {
                                    blocks[block_idx] = [0i16; 64];
                                    blocks[block_idx][0] = blank_y_dc;
                                }
                            } else {
                                // Neutral chroma across the overlapping MCU so
                                // subsampling never bleeds color from the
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
