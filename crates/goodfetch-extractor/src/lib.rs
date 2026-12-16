//! The page formats (spec #580; ADR 0007): what a program reads from a
//! page's document, such as its main content as Markdown, through
//! [`formats`] over the document serialized with its URL and base URL. The
//! main content is the [`Extractor`] `content.extractor` chose, dom-smoothie
//! by default or rs-trafilatura, and the Markdown converter walks the parsed
//! DOM directly with ADR 0007's two fixes. Its own crate because it is the
//! Extractor Plugin kind's seam
//! (STYLE.md, reason 4; ADR 0033) and pulls heavy parsers nothing else
//! needs. Pure over its input: no I/O, no clock, and no Foxhound type, so a
//! Collie page and a Foxhound handler's page read alike (ADRs 0087, 0088).

mod blocks;
mod canonical;
mod character_references;
mod contacts;
mod extractor;
pub mod fields;
mod formats;
mod light;
mod main_content;
mod markdown;
#[cfg(test)]
mod metamorphic;
mod plan;
mod references;
mod shadow;
mod signature;
mod social;
mod stream;
mod structured_data;
mod sync;
mod tables;
mod whitespace;

pub use canonical::{canonical_url, is_canonical_link};
pub use character_references::{decode_attribute_value, decode_text};
pub use extractor::{Attempts, BuiltIn, Chosen, Extractor, Found, MainText};
pub use formats::{
    CleanUp, Context, Document, Measured, Serialization, formats, fuzz_formats,
    main_content_length, main_content_length_of, measured_formats, measured_formats_of,
};
pub use main_content::compile_selectors;
pub use plan::{Demand, Plan, Product, Reader};
pub use signature::{page_signature, page_signature_of};
pub use social::SOCIAL_NETWORKS_VERSION;
pub use stream::{
    Held, Pass, Query, StreamSelector, Streamed, Streaming, fuzz_stream_differential,
};
