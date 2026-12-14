//! Benchmark helpers for `benches/scenarios.rs` (ADR 0071), exposed behind
//! `#[doc(hidden)]` so benchmark targets link against the library crate
//! instead of compiling internal source files via `#[path]`.

use encoding_rs::Encoding;
use goodfetch_encoding::Kind;

/// Finds `body`'s encoding and decodes it as a non-browser fetch tier does,
/// returning `None` when only a guess could read it.
#[inline]
#[must_use]
pub fn decode_document(
    body: &[u8],
    kind: Kind,
    charset: Option<&str>,
    forced: Option<&'static Encoding>,
) -> Option<String> {
    crate::charset::read(body, kind, charset, forced)
        .map(|found| crate::charset::decode(body, found))
}
