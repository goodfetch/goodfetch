//! Single-threaded JPEG-to-VP8 encoder over bundled libvpx 1.15.2 (ADRs 0031,
//! 0060 and 0130).
//!
//! `libvpx` is compiled with `CONFIG_MULTITHREAD=0` and initialized with
//! `g_threads = 1` so it starts zero internal threads outside `tasks`. Each
//! [`Vp8Encoder`] is owned exclusively by one `tasks::TaskStarter::actor`
//! thread for the lifetime of one WebRTC viewer.

use std::ffi::{CStr, c_char, c_int, c_uchar, c_uint, c_ulong};
use std::ptr::NonNull;
use std::sync::Once;

use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

/// Maximum pixel side accepted by the Live view screencast and libvpx shim.
const MAX_DIMENSION: usize = 8192;

/// RTP video clock rate (90 kHz).
const TIMEBASE_NUM: c_uint = 1;
const TIMEBASE_DEN: c_uint = 90_000;

/// Default VP8 target bitrate in kbps, scaled gently by pixel area.
const MIN_BITRATE_KBPS: c_uint = 400;
const MAX_BITRATE_KBPS: c_uint = 4000;

/// Nominal per-frame duration in 90 kHz ticks (30 fps = 3000 ticks).
const NOMINAL_FRAME_DURATION: c_ulong = 3000;

/// Serializes libvpx's process-wide one-time initialization before any encoder
/// opens so `vpx_once.h` (`CONFIG_MULTITHREAD=0`) never races across threads.
static LIBVPX_INIT: Once = Once::new();

#[expect(
    unsafe_code,
    reason = "C ABI declarations for the bundled single-threaded libvpx VP8 shim (ADR 0130)"
)]
mod ffi {
    use super::{c_char, c_int, c_uchar, c_uint, c_ulong};

    /// Opaque C handle owned by [`super::Vp8Encoder`].
    #[repr(C)]
    pub(super) struct GfVp8Encoder {
        _private: [u8; 0],
    }

    unsafe extern "C" {
        pub(super) fn gf_vp8_init_once();

        pub(super) fn gf_vp8_open(
            out: *mut *mut GfVp8Encoder,
            width: c_uint,
            height: c_uint,
            target_kbps: c_uint,
            timebase_num: c_uint,
            timebase_den: c_uint,
        ) -> c_int;

        pub(super) fn gf_vp8_encode_i420(
            enc: *mut GfVp8Encoder,
            y_plane: *const c_uchar,
            u_plane: *const c_uchar,
            v_plane: *const c_uchar,
            pts: i64,
            duration: c_ulong,
            force_keyframe: c_int,
            out_data: *mut *const c_uchar,
            out_len: *mut usize,
            out_is_keyframe: *mut c_int,
        ) -> c_int;

        pub(super) fn gf_vp8_close(enc: *mut GfVp8Encoder);

        pub(super) fn gf_vp8_err_name(code: c_int) -> *const c_char;
    }
}

/// Errors produced while decoding a screencast JPEG or encoding VP8.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Vp8Error {
    /// The screencast JPEG payload could not be decoded.
    #[error("JPEG decode failed: {0}")]
    JpegDecode(String),
    /// The decoded frame dimensions were outside the encodable `2..=8192` range.
    #[error("unsupported frame dimensions {width}x{height}")]
    InvalidDimensions { width: usize, height: usize },
    /// Opening or running the libvpx VP8 encoder returned a non-zero status.
    #[error("libvpx {stage} failed ({code}): {message}")]
    Libvpx {
        stage: &'static str,
        code: i32,
        message: String,
    },
    /// libvpx produced an empty frame with zero compressed bytes.
    #[error("libvpx produced an empty VP8 frame")]
    EmptyFrame,
}

/// One encoded VP8 video frame ready for RTP packetization.
#[derive(Debug)]
pub(crate) struct EncodedVp8Frame {
    /// Raw VP8 bitstream payload (RFC 6386).
    pub(crate) data: Vec<u8>,
    /// Encoded frame width in pixels.
    #[cfg_attr(not(test), expect(dead_code, reason = "verified in unit tests"))]
    pub(crate) width: u32,
    /// Encoded frame height in pixels.
    #[cfg_attr(not(test), expect(dead_code, reason = "verified in unit tests"))]
    pub(crate) height: u32,
    /// Whether this frame is a VP8 keyframe (I-frame).
    #[cfg_attr(not(test), expect(dead_code, reason = "verified in unit tests"))]
    pub(crate) keyframe: bool,
}

/// Safe wrapper over a single-threaded libvpx VP8 encoder instance.
struct RawEncoder {
    ptr: NonNull<ffi::GfVp8Encoder>,
    width: u32,
    height: u32,
}

#[expect(
    unsafe_code,
    reason = "GfVp8Encoder owns all libvpx state with CONFIG_MULTITHREAD=0 and no thread-local storage"
)]
// SAFETY: `GfVp8Encoder` holds its own `vpx_codec_ctx_t`, `vpx_image_t`, and
// heap output buffer with no thread-local state. Process-wide libvpx globals
// (RTCD dispatch and VP8 intra-predictor tables) are initialized exactly once
// under `LIBVPX_INIT` (`std::sync::Once`) before any `gf_vp8_open` runs, so
// all subsequent accesses across threads are read-only. Moving `RawEncoder`
// onto one VP8 actor thread transfers exclusive ownership; `RawEncoder` is
// deliberately `!Sync`.
unsafe impl Send for RawEncoder {}

fn ensure_libvpx_initialized() {
    LIBVPX_INIT.call_once(|| {
        #[expect(
            unsafe_code,
            reason = "serializes libvpx one-time init under std::sync::Once because CONFIG_MULTITHREAD=0 makes vpx_once.h unsynchronized"
        )]
        // SAFETY: `LIBVPX_INIT` guarantees `gf_vp8_init_once` executes on a
        // single thread and happens-before every subsequent `gf_vp8_open`,
        // eliminating C11 data races on `vpx_once.h`'s `static volatile int`
        // flags and global intra-predictor tables.
        unsafe {
            ffi::gf_vp8_init_once();
        }
    });
}

impl RawEncoder {
    fn open(width: u32, height: u32) -> Result<Self, Vp8Error> {
        ensure_libvpx_initialized();
        let target_kbps = target_bitrate_kbps(width, height);
        let mut raw: *mut ffi::GfVp8Encoder = std::ptr::null_mut();
        #[expect(
            unsafe_code,
            reason = "calls C shim gf_vp8_open with valid out-pointer and checked dimensions"
        )]
        // SAFETY: `raw` is a valid stack pointer to receive the newly allocated
        // `GfVp8Encoder` handle; `width` and `height` are validated by both Rust
        // and the C shim before libvpx initialization.
        let status = unsafe {
            ffi::gf_vp8_open(
                &raw mut raw,
                width,
                height,
                target_kbps,
                TIMEBASE_NUM,
                TIMEBASE_DEN,
            )
        };
        if status != 0 {
            return Err(Vp8Error::Libvpx {
                stage: "open",
                code: status,
                message: err_name(status),
            });
        }
        let ptr = NonNull::new(raw).ok_or_else(|| Vp8Error::Libvpx {
            stage: "open",
            code: -1,
            message: "null encoder handle".to_owned(),
        })?;
        Ok(Self { ptr, width, height })
    }

    fn encode_i420(
        &mut self,
        y_plane: &[u8],
        u_plane: &[u8],
        v_plane: &[u8],
        pts: i64,
        force_keyframe: bool,
    ) -> Result<(Vec<u8>, bool), Vp8Error> {
        let width = usize::try_from(self.width).map_err(|_| Vp8Error::InvalidDimensions {
            width: usize::MAX,
            height: usize::MAX,
        })?;
        let height = usize::try_from(self.height).map_err(|_| Vp8Error::InvalidDimensions {
            width,
            height: usize::MAX,
        })?;
        let expected_y = width.saturating_mul(height);
        let expected_uv = width.div_ceil(2).saturating_mul(height.div_ceil(2));
        if y_plane.len() < expected_y || u_plane.len() < expected_uv || v_plane.len() < expected_uv
        {
            return Err(Vp8Error::Libvpx {
                stage: "encode",
                code: -1,
                message: "I420 plane buffer shorter than configured frame dimensions".to_owned(),
            });
        }

        let mut out_data: *const c_uchar = std::ptr::null();
        let mut out_len: usize = 0;
        let mut out_keyframe: c_int = 0;
        #[expect(
            unsafe_code,
            reason = "calls C shim gf_vp8_encode_i420 with length-checked plane slices and copies output immediately"
        )]
        // SAFETY:
        // - `self.ptr` is an initialized `GfVp8Encoder` exclusively borrowed via `&mut self`.
        // - `y_plane`, `u_plane`, `v_plane` were verified above to contain at least
        //   `width*height` and `ceil(width/2)*ceil(height/2)` bytes.
        // - `out_data`, `out_len`, `out_keyframe` are valid stack out-pointers.
        // - On status == 0 and `out_len > 0`, `out_data` points to `out_len` initialized bytes
        //   owned by `self.ptr` valid until the next call on `self.ptr`; we copy them into an
        //   owned `Vec<u8>` before returning.
        let bytes = unsafe {
            let status = ffi::gf_vp8_encode_i420(
                self.ptr.as_ptr(),
                y_plane.as_ptr(),
                u_plane.as_ptr(),
                v_plane.as_ptr(),
                pts,
                NOMINAL_FRAME_DURATION,
                c_int::from(force_keyframe),
                &raw mut out_data,
                &raw mut out_len,
                &raw mut out_keyframe,
            );
            if status != 0 {
                return Err(Vp8Error::Libvpx {
                    stage: "encode",
                    code: status,
                    message: err_name(status),
                });
            }
            if out_len == 0 || out_data.is_null() {
                return Err(Vp8Error::EmptyFrame);
            }
            std::slice::from_raw_parts(out_data, out_len).to_vec()
        };
        Ok((bytes, out_keyframe != 0))
    }
}

impl Drop for RawEncoder {
    fn drop(&mut self) {
        #[expect(
            unsafe_code,
            reason = "symmetric C teardown for handle allocated by gf_vp8_open"
        )]
        // SAFETY: `self.ptr` was allocated by `gf_vp8_open`, is owned uniquely by
        // `self`, and is freed exactly once here in `Drop`.
        unsafe {
            ffi::gf_vp8_close(self.ptr.as_ptr());
        }
    }
}

fn err_name(code: c_int) -> String {
    #[expect(
        unsafe_code,
        reason = "reads static NUL-terminated error string from gf_vp8_err_name"
    )]
    // SAFETY: `gf_vp8_err_name` returns a static NUL-terminated C string (or null).
    let ptr = unsafe { ffi::gf_vp8_err_name(code) };
    if ptr.is_null() {
        return format!("error {code}");
    }
    #[expect(
        unsafe_code,
        reason = "ptr is non-null static NUL-terminated C string returned by gf_vp8_err_name"
    )]
    // SAFETY: Checked non-null above; static string lives for `'static`.
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

fn target_bitrate_kbps(width: u32, height: u32) -> c_uint {
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    // Roughly 1.5 Mbps at 1280x720, clamped to [400, 4000] kbps.
    let scaled = pixels.saturating_mul(1500) / (1280 * 720);
    let kbps = u32::try_from(scaled).unwrap_or(MAX_BITRATE_KBPS);
    kbps.clamp(MIN_BITRATE_KBPS, MAX_BITRATE_KBPS)
}

/// Stateful single-threaded JPEG-to-VP8 encoder that reuses planar I420
/// scratch buffers and reconfigures cleanly when screencast dimensions change.
#[derive(Default)]
pub(crate) struct Vp8Encoder {
    raw: Option<RawEncoder>,
    y_plane: Vec<u8>,
    u_plane: Vec<u8>,
    v_plane: Vec<u8>,
    next_pts: i64,
}

impl Vp8Encoder {
    /// Decodes `jpeg` and encodes one VP8 frame. Forces a keyframe on the
    /// first frame, after any resolution change, or when `force_keyframe` is
    /// set (such as on an RTCP PLI request).
    pub(crate) fn encode_jpeg(
        &mut self,
        jpeg: &[u8],
        force_keyframe: bool,
    ) -> Result<EncodedVp8Frame, Vp8Error> {
        let options = DecoderOptions::default()
            .jpeg_set_out_colorspace(ColorSpace::RGB)
            .set_max_width(MAX_DIMENSION)
            .set_max_height(MAX_DIMENSION);
        let mut decoder = JpegDecoder::new_with_options(ZCursor::new(jpeg), options);
        let rgb = decoder
            .decode()
            .map_err(|error| Vp8Error::JpegDecode(error.to_string()))?;
        let Some((width, height)) = decoder.dimensions() else {
            return Err(Vp8Error::JpegDecode("missing JPEG frame header".to_owned()));
        };
        if !(2..=MAX_DIMENSION).contains(&width) || !(2..=MAX_DIMENSION).contains(&height) {
            return Err(Vp8Error::InvalidDimensions { width, height });
        }
        let expected_rgb = width.saturating_mul(height).saturating_mul(3);
        if rgb.len() < expected_rgb {
            return Err(Vp8Error::JpegDecode(
                "decoded RGB buffer shorter than JPEG dimensions".to_owned(),
            ));
        }

        let width_u32 =
            u32::try_from(width).map_err(|_| Vp8Error::InvalidDimensions { width, height })?;
        let height_u32 =
            u32::try_from(height).map_err(|_| Vp8Error::InvalidDimensions { width, height })?;

        rgb_to_i420(
            &rgb[..expected_rgb],
            width,
            height,
            &mut self.y_plane,
            &mut self.u_plane,
            &mut self.v_plane,
        );

        let needs_reopen = self
            .raw
            .as_ref()
            .is_none_or(|enc| enc.width != width_u32 || enc.height != height_u32);
        if needs_reopen {
            self.raw = Some(RawEncoder::open(width_u32, height_u32)?);
        }
        let encoder = self.raw.as_mut().ok_or_else(|| Vp8Error::Libvpx {
            stage: "open",
            code: -1,
            message: "encoder missing after open".to_owned(),
        })?;

        let pts = self.next_pts;
        self.next_pts = self.next_pts.saturating_add(3000);
        let (data, keyframe) = encoder.encode_i420(
            &self.y_plane,
            &self.u_plane,
            &self.v_plane,
            pts,
            force_keyframe || needs_reopen,
        )?;

        Ok(EncodedVp8Frame {
            data,
            width: width_u32,
            height: height_u32,
            keyframe,
        })
    }
}

/// Converts packed 8-bit RGB24 into BT.601 studio-range planar I420 (4:2:0)
/// using 2x2 box averaging for chroma planes.
fn rgb_to_i420(
    rgb: &[u8],
    width: usize,
    height: usize,
    y_out: &mut Vec<u8>,
    u_out: &mut Vec<u8>,
    v_out: &mut Vec<u8>,
) {
    let chroma_w = width.div_ceil(2);
    let chroma_h = height.div_ceil(2);
    y_out.clear();
    y_out.resize(width * height, 16);
    u_out.clear();
    u_out.resize(chroma_w * chroma_h, 128);
    v_out.clear();
    v_out.resize(chroma_w * chroma_h, 128);

    for row in 0..height {
        let rgb_row = &rgb[row * width * 3..(row + 1) * width * 3];
        let y_row = &mut y_out[row * width..(row + 1) * width];
        for col in 0..width {
            let r = i32::from(rgb_row[col * 3]);
            let g = i32::from(rgb_row[col * 3 + 1]);
            let b = i32::from(rgb_row[col * 3 + 2]);
            let y = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            y_row[col] = clamp_u8(y);
        }
    }

    for cy in 0..chroma_h {
        let y0 = cy * 2;
        let y1 = (y0 + 1).min(height - 1);
        for cx in 0..chroma_w {
            let x0 = cx * 2;
            let x1 = (x0 + 1).min(width - 1);
            let mut r_sum = 0_i32;
            let mut g_sum = 0_i32;
            let mut b_sum = 0_i32;
            for (py, px) in [(y0, x0), (y0, x1), (y1, x0), (y1, x1)] {
                let idx = (py * width + px) * 3;
                r_sum += i32::from(rgb[idx]);
                g_sum += i32::from(rgb[idx + 1]);
                b_sum += i32::from(rgb[idx + 2]);
            }
            let red = (r_sum + 2) >> 2;
            let green = (g_sum + 2) >> 2;
            let blue = (b_sum + 2) >> 2;
            let chroma_u = ((-38 * red - 74 * green + 112 * blue + 128) >> 8) + 128;
            let chroma_v = ((112 * red - 94 * green - 18 * blue + 128) >> 8) + 128;
            let idx = cy * chroma_w + cx;
            u_out[idx] = clamp_u8(chroma_u);
            v_out[idx] = clamp_u8(chroma_v);
        }
    }
}

fn clamp_u8(value: i32) -> u8 {
    u8::try_from(value.clamp(0, 255)).unwrap_or(0)
}

/// Parses RFC 6386 §9.1 VP8 uncompressed keyframe header bytes, returning
/// `(width, height)` when `frame` is a valid VP8 keyframe carrying the start
/// code `[0x9d, 0x01, 0x2a]`.
#[must_use]
pub fn parse_vp8_keyframe_dimensions(frame: &[u8]) -> Option<(u16, u16)> {
    if frame.len() < 10 {
        return None;
    }
    // Bit 0 of the 3-byte uncompressed data chunk is 0 for keyframes.
    if (frame[0] & 0x01) != 0 {
        return None;
    }
    if frame[3..6] != [0x9d, 0x01, 0x2a] {
        return None;
    }
    let raw_w = u16::from_le_bytes([frame[6], frame[7]]);
    let raw_h = u16::from_le_bytes([frame[8], frame[9]]);
    Some((raw_w & 0x3fff, raw_h & 0x3fff))
}

#[cfg(test)]
pub(crate) mod test_helpers {
    const DC_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
    const DC_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
    /// Minimal valid baseline grayscale/YCbCr JPEG generator? Rather than
    /// hand-crafting Huffman tables, we embed a tiny valid baseline JFIF
    /// fixture or build one cleanly via a minimal valid JPEG encoder for tests.
    /// Encodes a solid-color baseline JPEG of size `width x height` (multiples
    /// of 8) with standard Annex K DC-only Huffman tables.
    pub(crate) fn solid_jpeg(width: u16, height: u16, luma: u8) -> Vec<u8> {
        let mut out = Vec::with_capacity(512);
        // SOI
        out.extend_from_slice(&[0xff, 0xd8]);
        // DQT (table 0, all 1s)
        out.extend_from_slice(&[0xff, 0xdb, 0x00, 0x43, 0x00]);
        out.extend_from_slice(&[1_u8; 64]);
        // SOF0 (8-bit, 1 component grayscale, 1x1 sampling)
        out.extend_from_slice(&[
            0xff,
            0xc0,
            0x00,
            0x0b,
            0x08,
            (height >> 8) as u8,
            (height & 0xff) as u8,
            (width >> 8) as u8,
            (width & 0xff) as u8,
            0x01,
            0x01,
            0x11,
            0x00,
        ]);
        // DHT DC table 0: standard Annex K DC luminance table.
        out.extend_from_slice(&[0xff, 0xc4, 0x00, 0x1f, 0x00]);
        out.extend_from_slice(&DC_BITS);
        out.extend_from_slice(&DC_VALS);
        // DHT AC table 0: only EOB (0x00) at 1-bit code "0"
        let mut ac_bits = [0_u8; 16];
        ac_bits[0] = 1;
        out.extend_from_slice(&[0xff, 0xc4, 0x00, 0x14, 0x10]);
        out.extend_from_slice(&ac_bits);
        out.push(0x00);
        // SOS (1 component)
        out.extend_from_slice(&[0xff, 0xda, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3f, 0x00]);
        // Entropy-coded data: every 8x8 block has DC diff (only first block
        // shifts from 0 to dc_val, subsequent blocks have diff=0) + AC EOB.
        let blocks = usize::from(width).div_ceil(8) * usize::from(height).div_ceil(8);
        let dc_val = (i32::from(luma) - 128) * 8;
        let mut bits: u64 = 0;
        let mut nbits: u32 = 0;
        let push_bits =
            |code: u32, len: u32, bits: &mut u64, nbits: &mut u32, out: &mut Vec<u8>| {
                *bits = (*bits << len) | u64::from(code);
                *nbits += len;
                while *nbits >= 8 {
                    *nbits -= 8;
                    let byte = ((*bits >> *nbits) & 0xff) as u8;
                    out.push(byte);
                    if byte == 0xff {
                        out.push(0x00);
                    }
                }
            };
        // First block DC diff
        let (cat, mag) = encode_dc(dc_val);
        let (huff_code, huff_len) = annex_k_dc(cat);
        push_bits(huff_code, huff_len, &mut bits, &mut nbits, &mut out);
        if cat > 0 {
            push_bits(mag, u32::from(cat), &mut bits, &mut nbits, &mut out);
        }
        // AC EOB ("0", 1 bit)
        push_bits(0, 1, &mut bits, &mut nbits, &mut out);
        // Remaining blocks: DC diff = 0 (code "00", 2 bits) + AC EOB ("0", 1 bit)
        for _ in 1..blocks {
            push_bits(0, 2, &mut bits, &mut nbits, &mut out);
            push_bits(0, 1, &mut bits, &mut nbits, &mut out);
        }
        if nbits > 0 {
            let pad = 8 - nbits;
            push_bits((1 << pad) - 1, pad, &mut bits, &mut nbits, &mut out);
        }
        // EOI
        out.extend_from_slice(&[0xff, 0xd9]);
        out
    }

    fn encode_dc(diff: i32) -> (u8, u32) {
        if diff == 0 {
            return (0, 0);
        }
        let abs = diff.unsigned_abs();
        let cat = u8::try_from(32 - abs.leading_zeros()).unwrap();
        let mag = if diff > 0 {
            abs
        } else {
            ((1_u32 << cat) - 1) - abs
        };
        (cat, mag)
    }

    fn annex_k_dc(cat: u8) -> (u32, u32) {
        match cat {
            1 => (0b010, 3),
            2 => (0b011, 3),
            3 => (0b100, 3),
            4 => (0b101, 3),
            5 => (0b110, 3),
            6 => (0b1110, 4),
            7 => (0b1_1110, 5),
            8 => (0b11_1110, 6),
            9 => (0b111_1110, 7),
            10 => (0b1111_1110, 8),
            11 => (0b1_1111_1110, 9),
            _ => (0b00, 2),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_helpers::solid_jpeg;
    use super::{Vp8Encoder, Vp8Error, parse_vp8_keyframe_dimensions};

    #[test]
    fn encodes_valid_vp8_keyframe_and_handles_resolution_change() {
        let mut encoder = Vp8Encoder::default();

        let jpeg_320 = solid_jpeg(320, 240, 180);
        let first = encoder.encode_jpeg(&jpeg_320, false).unwrap();
        assert!(first.keyframe, "first frame must be a VP8 keyframe");
        assert_eq!((first.width, first.height), (320, 240));
        assert_eq!(
            parse_vp8_keyframe_dimensions(&first.data),
            Some((320, 240)),
            "VP8 bitstream must carry RFC 6386 sync code and exact dimensions"
        );

        let second = encoder.encode_jpeg(&jpeg_320, false).unwrap();
        assert_ne!(second.data.len(), 0);

        let forced = encoder.encode_jpeg(&jpeg_320, true).unwrap();
        assert!(forced.keyframe, "forced keyframe flag must emit a keyframe");
        assert_eq!(
            parse_vp8_keyframe_dimensions(&forced.data),
            Some((320, 240))
        );

        let jpeg_640 = solid_jpeg(640, 360, 64);
        let resized = encoder.encode_jpeg(&jpeg_640, false).unwrap();
        assert!(resized.keyframe, "resolution change must emit a keyframe");
        assert_eq!(
            parse_vp8_keyframe_dimensions(&resized.data),
            Some((640, 360))
        );
    }

    #[test]
    fn rejects_invalid_jpeg_bytes_cleanly() {
        let mut encoder = Vp8Encoder::default();
        let err = encoder.encode_jpeg(b"not a jpeg", false).unwrap_err();
        assert!(matches!(err, Vp8Error::JpegDecode(_)));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "unit test spawns concurrent OS threads behind a Barrier to verify race-free libvpx initialization and encoding"
    )]
    fn encodes_vp8_concurrently_across_multiple_threads() {
        const THREADS: usize = 8;

        let barrier = std::sync::Barrier::new(THREADS);
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..THREADS)
                .map(|idx| {
                    let barrier = &barrier;
                    scope.spawn(move || {
                        let luma = u8::try_from((idx * 29 + 32) % 256).unwrap();
                        let jpeg_small = solid_jpeg(160, 120, luma);
                        let jpeg_large = solid_jpeg(320, 240, luma.wrapping_add(40));

                        barrier.wait();
                        let mut encoder = Vp8Encoder::default();
                        let first = encoder.encode_jpeg(&jpeg_small, false).unwrap();
                        assert!(first.keyframe);
                        assert_eq!(parse_vp8_keyframe_dimensions(&first.data), Some((160, 120)));

                        let inter = encoder.encode_jpeg(&jpeg_small, false).unwrap();
                        assert_ne!(inter.data.len(), 0);

                        let resized = encoder.encode_jpeg(&jpeg_large, false).unwrap();
                        assert!(resized.keyframe);
                        assert_eq!(
                            parse_vp8_keyframe_dimensions(&resized.data),
                            Some((320, 240))
                        );
                    })
                })
                .collect();

            for handle in handles {
                handle.join().unwrap();
            }
        });
    }
}
