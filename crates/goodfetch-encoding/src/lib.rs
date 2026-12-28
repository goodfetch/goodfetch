//! The Encoding a document's own bytes declare, read as Chrome reads it
//! (ADR 0119): the essence and charset of its `Content-Type` value,
//! Chrome's `<meta>` prescan for HTML and the XML declaration. Pure: no
//! I/O and no task, so a benchmark compiles it in (ADR 0071).
//!
//! Its own crate because the compiler must keep one reading on both sides
//! of a dependency direction (STYLE.md, reason 2): `goodfetch-engine` and
//! `goodfetch-extractor`, outside `crates/foxhound/`, and Foxhound's
//! `goodfetch-fetch-tier`, under `crates/foxhound/` (ADR 0087), each read
//! a body's Encoding with it.

mod declaration;
mod media_type;
mod offline;
mod response;
mod sniffing;

pub use declaration::{Prescanned, UNCONDITIONAL, declared, prescan, prescanned, xml_declaration};
pub use media_type::{Kind, content_type, declared_content_type};
pub use offline::{EncodingOrigin, ResolvedEncoding, decode_with, resolve_encoding};
pub use response::{canonical_label, response_encoding};
pub use sniffing::{MAX_BYTES_TO_SNIFF, sniff};
