//! Typed offline conversion errors shared between `convert` and document
//! parsers such as `pdf` (spec #4755, #4852, #4853).

use goodfetch_protocol::convert::{ConvertInvalidReason, ConvertUnsupportedReason};

/// Typed offline conversion errors mapped to `goodfetch-protocol` error codes
/// at the engine boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConvertError {
    /// Input bytes exceeded the effective byte limit.
    LimitExceeded {
        /// Actual byte count of the input.
        actual: u64,
        /// Effective limit in bytes.
        limit: u64,
    },
    /// Character encoding could not be determined offline without guessing.
    EncodingUnresolved {
        /// Resolved MIME type essence.
        content_type: String,
    },
    /// Content type, requested format combination, encoding label, base URL, or
    /// OCR asset requirement is unsupported.
    Unsupported {
        /// Resolved or declared MIME type when known.
        content_type: Option<String>,
        /// Typed refusal reason.
        reason: ConvertUnsupportedReason,
        /// Actionable fix message.
        fix: String,
    },
    /// Input document or field selector is malformed or exceeds safety limits.
    Invalid {
        /// Typed invalid reason.
        reason: ConvertInvalidReason,
        /// Diagnostic detail.
        detail: String,
        /// Actionable fix message.
        fix: String,
    },
}
