//! A response body's text and JSON (ADR 0119). `text()` decodes with the
//! canonical WHATWG Encoding name the Engine resolved on `BodyHandle.encoding`
//! (falling back defensively to UTF-8 if an unrecognized name arrives),
//! leaving out a matching BOM and replacing invalid bytes with U+FFFD. JSON
//! is decoded as UTF-8 whatever the charset, a leading BOM ignored.

use encoding_rs::{Encoding, UTF_8};
use serde::de::DeserializeOwned;

use crate::error::Error;

/// `body` as text, decoded with `encoding`, the canonical WHATWG Encoding name
/// resolved by the Engine on `BodyHandle.encoding` (falling back defensively
/// to UTF-8 when unrecognized). A matching BOM is left out, and a byte that
/// does not decode becomes U+FFFD.
pub(super) fn decode(body: &[u8], encoding: &str) -> String {
    let encoding = Encoding::for_label(encoding.as_bytes()).unwrap_or(UTF_8);
    let (text, _) = encoding.decode_with_bom_removal(body);
    text.into_owned()
}

/// `body`, the body of the response from `url`, as JSON: decoded as UTF-8
/// whatever its charset, a leading BOM ignored, a byte that does not
/// decode read as U+FFFD; `response_not_json` naming `url` when it is not
/// JSON, or not the JSON `T` reads.
pub(super) fn json<T: DeserializeOwned>(body: &[u8], url: String) -> Result<T, Error> {
    let (text, _) = UTF_8.decode_with_bom_removal(body);
    serde_json::from_str(&text).map_err(|source| Error::response_not_json(url, source))
}
