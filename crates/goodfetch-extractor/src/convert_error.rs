//! Typed offline conversion errors shared between `convert` and document
//! parsers such as `pdf` (spec #4755, #4852, #4853).

use goodfetch_protocol::convert::{ConvertInvalidReason, ConvertUnsupportedReason};
use goodfetch_protocol::page::PassageInvalidDetails;

/// Typed offline conversion errors mapped to `goodfetch-protocol` error codes
/// at the engine boundary.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConvertError {
    /// Input bytes exceeded the effective byte limit.
    #[error("input size {actual} bytes exceeded the {limit}-byte conversion limit")]
    LimitExceeded {
        /// Actual byte count of the input.
        actual: u64,
        /// Effective limit in bytes.
        limit: u64,
    },
    /// Character encoding could not be determined offline without guessing.
    #[error("could not determine character encoding for `{content_type}` offline")]
    EncodingUnresolved {
        /// Resolved MIME type essence.
        content_type: String,
    },
    /// Content type, requested format combination, encoding label, base URL, or
    /// OCR asset requirement is unsupported.
    #[error("{fix}")]
    Unsupported {
        /// Resolved or declared MIME type when known.
        content_type: Option<String>,
        /// Typed refusal reason.
        reason: ConvertUnsupportedReason,
        /// Actionable fix message.
        fix: String,
    },
    /// Input document or field selector is malformed or exceeds safety limits.
    #[error("{detail}")]
    Invalid {
        /// Typed invalid reason.
        reason: ConvertInvalidReason,
        /// Diagnostic detail.
        detail: String,
        /// Actionable fix message.
        fix: String,
    },
    /// A passage citation could not be resolved or source evidence is unavailable.
    #[error("{}", .0.message)]
    PassageInvalid(PassageInvalidDetails),
}
