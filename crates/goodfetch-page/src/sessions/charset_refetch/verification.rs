//! A second GET can prove the intercepted document complete only if the
//! final URL, status and decoded bytes all agree (ADR 0118, #4914).

use std::time::SystemTime;

use goodfetch_engine::CallError;
use goodfetch_protocol::block::BlockCause;
use goodfetch_protocol::page::{NAVIGATION_FAILED, NavigationFailedDetails, PageResponse};

use crate::browser_fetch::{Body, Fetched};
use crate::errors;
use crate::interception::{CharsetExpected, CharsetVerification};
use crate::proxy::SessionProxy;

const URL_MISMATCH: &str = "charset_verification_url_mismatch";
const STATUS_MISMATCH: &str = "charset_verification_status_mismatch";
const BODY_MISMATCH: &str = "charset_verification_body_mismatch";

/// An unchanged 429 can be the document a handler asked to read. A new
/// 429 takes precedence even over a cut so the site keeps its requested wait.
pub(super) fn document(
    proxy: Option<&SessionProxy>,
    received: SystemTime,
    expected: CharsetExpected<'_>,
    fetched: Fetched,
) -> CharsetVerification {
    if let Some(error) = proxy.and_then(|proxy| proxy.page_error(expected.url, &fetched.response)) {
        return CharsetVerification::Failed(error);
    }
    if fetched.response.status == 429 && expected.status != 429 {
        return CharsetVerification::Failed(rate_limited(&fetched.response, received));
    }
    match fetched.body {
        Body::Cut { received, expected } => CharsetVerification::Cut { received, expected },
        Body::Whole(bytes) => {
            if fetched.response.url == expected.url
                && fetched.response.status == expected.status
                && bytes.as_slice() == expected.body
            {
                return CharsetVerification::Whole;
            }
            if fetched.response.status == 429 {
                return CharsetVerification::Failed(rate_limited(&fetched.response, received));
            }
            if fetched.response.url != expected.url {
                return CharsetVerification::Failed(mismatch_error(
                    expected.url,
                    URL_MISMATCH,
                    format!(
                        "charset verification for {} ended at final URL {} instead of {}",
                        expected.url, fetched.response.url, expected.url
                    ),
                ));
            }
            if fetched.response.status != expected.status {
                return CharsetVerification::Failed(mismatch_error(
                    expected.url,
                    STATUS_MISMATCH,
                    format!(
                        "charset verification for {} answered status {} instead of {}",
                        expected.url, fetched.response.status, expected.status
                    ),
                ));
            }
            CharsetVerification::Failed(mismatch_error(
                expected.url,
                BODY_MISMATCH,
                format!(
                    "charset verification for {} returned different decoded bytes ({} bytes vs original {} bytes)",
                    expected.url,
                    bytes.len(),
                    expected.body.len()
                ),
            ))
        }
    }
}

/// `blocked` (`rate_limit`) for a site 429 on the verification GET, carrying
/// any parsed `Retry-After` so `delivery/failure.rs` and `politeness.rs` keep
/// the refusal and wait.
fn rate_limited(response: &PageResponse, received: SystemTime) -> CallError {
    errors::blocked(response, received, BlockCause::RateLimit, |_, until| {
        format!(
            "charset verification for `{}` answered 429 (rate_limit){}",
            response.url,
            until.map_or_else(String::new, |at| format!("; retry after {at}")),
        )
    })
}

/// `navigation_failed` with a typed diagnostic code for a verification
/// mismatch, never `response_truncated`.
fn mismatch_error(url: &str, code: &str, message: String) -> CallError {
    CallError::new(
        &NAVIGATION_FAILED,
        message,
        &NavigationFailedDetails {
            url: Some(url.to_owned()),
            error: Some(code.to_owned()),
        },
    )
}
