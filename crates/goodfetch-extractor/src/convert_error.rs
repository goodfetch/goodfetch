//! Typed offline conversion errors shared between `convert` and document
//! parsers such as `pdf` (spec #4755, #4852, #4853, #5152).

use goodfetch_protocol::convert::{
    CONVERT_ENCODING_UNRESOLVED, CONVERT_FORMAT_UNSUPPORTED, CONVERT_INPUT_INVALID,
    ConvertEncodingUnresolvedDetails, ConvertFormatUnsupportedDetails, ConvertInputInvalidDetails,
    ConvertInvalidReason, ConvertUnsupportedReason,
};
use goodfetch_protocol::jsonrpc::ErrorObject;
use goodfetch_protocol::page::{PASSAGE_INVALID, PassageInvalidDetails};
use goodfetch_protocol::response_limits::{
    LimitSetting, RESPONSE_LIMIT_EXCEEDED, ResponseLimitExceededDetails,
};
use serde_json::{Map, Value};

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

impl ConvertError {
    /// Maps this conversion error to its canonical `goodfetch-protocol`
    /// wire [`ErrorObject`] (code, retryability, message, and typed details),
    /// ready for `CallError::from_wire` at any engine or handler boundary.
    #[must_use]
    pub fn into_error_object(self, base_url: Option<&str>) -> ErrorObject {
        match self {
            Self::LimitExceeded { limit, .. } => ErrorObject::from_definition(
                &RESPONSE_LIMIT_EXCEEDED,
                format!("Supplied input exceeded the {limit}-byte conversion limit."),
                details_map(serde_json::to_value(ResponseLimitExceededDetails {
                    url: base_url.unwrap_or("").to_owned(),
                    setting: LimitSetting::MaxBodySize,
                    limit,
                })),
            ),
            Self::EncodingUnresolved { content_type } => ErrorObject::from_definition(
                &CONVERT_ENCODING_UNRESOLVED,
                format!(
                    "Could not determine character encoding for `{content_type}` offline without guessing."
                ),
                details_map(serde_json::to_value(ConvertEncodingUnresolvedDetails {
                    content_type,
                    fix: "Pass an explicit WHATWG `encoding` label (for example `windows-1252` or `shift_jis`)."
                        .to_owned(),
                })),
            ),
            Self::Unsupported {
                content_type,
                reason,
                fix,
            } => ErrorObject::from_definition(
                &CONVERT_FORMAT_UNSUPPORTED,
                fix.clone(),
                details_map(serde_json::to_value(ConvertFormatUnsupportedDetails {
                    content_type,
                    reason,
                    fix,
                })),
            ),
            Self::Invalid {
                reason,
                detail,
                fix,
            } => ErrorObject::from_definition(
                &CONVERT_INPUT_INVALID,
                detail.clone(),
                details_map(serde_json::to_value(ConvertInputInvalidDetails {
                    reason,
                    detail,
                    fix,
                })),
            ),
            Self::PassageInvalid(details) => ErrorObject::from_definition(
                &PASSAGE_INVALID,
                details.message.clone(),
                details_map(serde_json::to_value(details)),
            ),
        }
    }
}

fn details_map(value: serde_json::Result<Value>) -> Map<String, Value> {
    match value {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}
