//! Shared stage-charging bounded PDF stream decompressor (spec #4755 / #4853).
//!
//! Every PDF stream decompressed by the offline reader (`ObjStm`, `/ToUnicode`,
//! page `/Contents`, and Form `XObject`) routes through
//! [`decompress_stream_bounded`] so multi-filter chains, zero-output EOD tricks,
//! and failing downstream stages or predictors cannot bypass the aggregate
//! decompression budget.

use goodfetch_protocol::convert::ConvertInvalidReason;
use lopdf::{Dictionary, Error as LopdfError, Object, Stream};

use crate::convert_error::ConvertError;

/// Maximum number of stacked filters allowed on a single PDF stream.
pub(super) const MAX_PDF_STREAM_FILTERS: usize = 4;

/// Byte budget charged during bounded PDF loading and stream decompression.
pub(super) trait ByteBudget {
    /// Remaining decompressed bytes available in this budget.
    fn remaining(&self) -> usize;

    /// Charges `bytes` against this budget, returning `LimitExceeded` when
    /// `bytes > self.remaining()`.
    fn charge(&mut self, bytes: usize) -> Result<(), ConvertError>;
}

/// Returns whether a `lopdf` error represents a decompression safety limit
/// (memory ceiling or excessive filter chain).
pub(super) fn is_limit_error(err: &LopdfError) -> bool {
    matches!(
        err,
        LopdfError::Decompress(
            lopdf::DecompressError::MemoryLimitExceeded { .. }
                | lopdf::DecompressError::TooManyFilters { .. }
        )
    )
}

/// Decompresses `stream` one filter stage at a time, charging every stage's
/// output (and any failed decode) against `budget` while honoring
/// `per_stream_cap`.
///
/// Returns:
/// - `Ok(Ok(bytes))` on successful bounded decompression.
/// - `Ok(Err(detail))` on non-limit stream corruption (already charged).
/// - `Err(ConvertError::Invalid { reason: LimitExceeded, .. })` when any stage,
///   filter count, or aggregate budget exceeds safety bounds.
pub(super) fn decompress_stream_bounded(
    stream: &Stream,
    budget: &mut dyn ByteBudget,
    per_stream_cap: usize,
) -> Result<Result<Vec<u8>, String>, ConvertError> {
    if !stream.is_compressed() {
        let len = stream.content.len();
        if len > per_stream_cap {
            return Err(limit_exceeded_error(format!(
                "PDF uncompressed stream size ({len} bytes) exceeded per-stream limit ({per_stream_cap} bytes)"
            )));
        }
        budget.charge(len)?;
        return Ok(Ok(stream.content.clone()));
    }

    let filters = match stream.filters() {
        Ok(filters) => filters,
        Err(err) => {
            budget.charge(stream.content.len().max(1))?;
            return Ok(Err(format!("invalid stream /Filter entry: {err}")));
        }
    };

    if filters.is_empty() {
        let len = stream.content.len();
        if len > per_stream_cap {
            return Err(limit_exceeded_error(format!(
                "PDF stream size ({len} bytes) exceeded per-stream limit ({per_stream_cap} bytes)"
            )));
        }
        budget.charge(len)?;
        return Ok(Ok(stream.content.clone()));
    }

    if filters.len() > MAX_PDF_STREAM_FILTERS {
        return Err(limit_exceeded_error(format!(
            "PDF stream has {} filters, exceeding the {MAX_PDF_STREAM_FILTERS}-filter limit",
            filters.len()
        )));
    }

    let decode_params = stream.dict.get(b"DecodeParms").ok();
    let total_stages = filters.len();
    let mut current = stream.content.clone();

    for (index, filter) in filters.into_iter().enumerate() {
        let stage_limit = budget.remaining().min(per_stream_cap);
        let stage_params = stage_decode_params(decode_params, index);
        let has_predictor = stage_has_predictor(stage_params);
        let input_len = current.len();

        let mut stage_dict = Dictionary::new();
        stage_dict.set("Filter", Object::Name(filter.to_vec()));
        if let Some(params) = stage_params {
            stage_dict.set("DecodeParms", Object::Dictionary(params.clone()));
        }
        let stage_stream = Stream::new(stage_dict, current);

        match stage_stream.decompressed_content_with_limit(stage_limit) {
            Ok(data) => {
                if data.len() > per_stream_cap {
                    return Err(limit_exceeded_error(format!(
                        "PDF stream stage output ({} bytes) exceeded per-stream limit ({per_stream_cap} bytes)",
                        data.len()
                    )));
                }
                if data.is_empty() && input_len > 0 {
                    let is_valid_empty = total_stages == 1
                        && is_valid_empty_single_stage(filter, &stage_stream.content);
                    if !is_valid_empty {
                        // Charge input work even when a stage yields zero bytes
                        // (for example corrupt Flate/LZW or multi-filter EOD
                        // truncation after an earlier expansion).
                        budget.charge(input_len.max(1))?;
                        if matches!(filter, b"FlateDecode" | b"Fl" | b"LZWDecode" | b"LZW") {
                            return Ok(Err(
                                "compressed content stream could not be decompressed".to_owned()
                            ));
                        }
                        current = data;
                        continue;
                    }
                }
                budget.charge(data.len())?;
                current = data;
            }
            Err(err) if is_limit_error(&err) => {
                return Err(limit_exceeded_error(format!(
                    "PDF stream exceeded decompression limit: {err}"
                )));
            }
            Err(err) => {
                // If a predictor or Brotli decoder failed after potentially
                // inflating up to `stage_limit` bytes, charge the stage limit
                // (or at least the input size) so repeated failing streams
                // cannot burn unbounded inflate CPU across pages.
                let penalty = if has_predictor || filter == b"BrotliDecode" {
                    stage_limit.max(input_len).max(1)
                } else {
                    input_len.max(1)
                };
                budget.charge(penalty)?;
                return Ok(Err(format!("content stream failed to decompress: {err}")));
            }
        }
    }

    Ok(Ok(current))
}

fn stage_decode_params(decode_params: Option<&Object>, index: usize) -> Option<&Dictionary> {
    match decode_params {
        Some(Object::Array(params)) => params.get(index).and_then(|param| param.as_dict().ok()),
        Some(Object::Dictionary(params)) => Some(params),
        _ => None,
    }
}

fn stage_has_predictor(params: Option<&Dictionary>) -> bool {
    params
        .and_then(|dict| dict.get(b"Predictor").ok())
        .and_then(|obj| obj.as_i64().ok())
        .is_some_and(|predictor| predictor > 1)
}

/// Detects when `lopdf`'s lenient single-stage Flate/LZW decoder swallowed a
/// stream error and yielded zero bytes from non-empty compressed input.
fn is_valid_empty_single_stage(filter: &[u8], bytes: &[u8]) -> bool {
    match filter {
        b"FlateDecode" | b"Fl" => {
            // Valid empty zlib stream (RFC 1950): valid CMF/FLG check + Adler-32(b"") == 1.
            let valid_zlib_empty = bytes.len() >= 8
                && (bytes[0] & 0x0F) == 8
                && (u16::from(bytes[0]) * 256 + u16::from(bytes[1])).is_multiple_of(31)
                && bytes.ends_with(&[0x00, 0x00, 0x00, 0x01]);
            // Valid empty raw deflate blocks.
            let valid_raw_empty = matches!(bytes, [0x03, 0x00] | [0x01, 0x00, 0x00, 0xFF, 0xFF]);
            valid_zlib_empty || valid_raw_empty
        }
        b"LZWDecode" | b"LZW" => bytes.len() <= 3,
        _ => false,
    }
}

fn limit_exceeded_error(detail: String) -> ConvertError {
    ConvertError::Invalid {
        reason: ConvertInvalidReason::LimitExceeded,
        detail,
        fix: "Supply a smaller or less deeply compressed PDF.".to_owned(),
    }
}
