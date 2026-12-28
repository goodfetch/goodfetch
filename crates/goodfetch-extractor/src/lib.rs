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

mod archive;
mod blocks;
pub mod bounded_io;
mod canonical;
mod character_references;
mod contacts;
pub mod convert;
mod convert_error;
mod doc_formats;
mod ebook;
mod extractor;
pub mod feeds;
pub mod fields;
mod formats;
mod light;
mod mail;
mod main_content;
mod markdown;
#[cfg(test)]
mod metamorphic;
pub mod passages;
pub mod pdf;
mod plan;
mod references;
mod shadow;
mod signature;
mod social;
mod source;
mod spreadsheet;
mod stream;
mod structured_data;
mod sync;
mod tables;
#[cfg(test)]
mod test_fixtures;
mod whitespace;
mod word;

pub use canonical::{canonical_url, is_canonical_link};
pub use character_references::{decode_attribute_value, decode_text};
pub use convert::{
    ConvertError, ConvertInput, DocumentParseOptions, ParsedDocument,
    classify_convert_content_type, convert_bytes, document_convert_result, document_page_formats,
    is_builtin_document_content_type, parse_document, plugin_convert_result, plugin_page_formats,
    validate_document_convert_formats, validate_document_page_formats, validate_html_page_formats,
    validate_plugin_convert_formats, validate_plugin_convert_request, validate_plugin_page_formats,
};
pub use extractor::{
    Attempts, BuiltIn, Chosen, DOM_SMOOTHIE_EXTRACTOR_VERSION, Extractor, ExtractorIdentity, Found,
    MainText, TRAFILATURA_EXTRACTOR_VERSION,
};
pub use formats::{
    CleanUp, Context, Document, Measured, Serialization, formats, fuzz_formats,
    main_content_length, main_content_length_of, measured_formats, measured_formats_of,
    measured_formats_of_with_options, measured_formats_with_options, resolve_passage,
};
pub use main_content::compile_selectors;
pub use passages::{
    CanonicalExtraction, DocumentPage, PASSAGE_RULES_VERSION, PageByteSpan, canonical_from_pages,
    extract_passages, extract_passages_with_selection, extraction_identity,
    links::number_markdown_links,
    reader_extraction_identity, resolve_in_canonical,
    selection::{ESTIMATE_TOKEN_COUNTER, EXACT_TOKEN_COUNTER, count_tokens},
    source_sha256,
};
pub use pdf::{
    PDF_CONTENT_TYPE, PDF_EXTRACTOR_NAME, PDF_EXTRACTOR_VERSION, ParsedPdf, parse_pdf_document,
    pdf_convert_result, pdf_extraction_identity, pdf_page_formats, pdf_page_formats_with_options,
    resolve_pdf_passage, validate_pdf_convert_formats, validate_pdf_page_formats,
};
pub use plan::{Demand, Plan, Product, Reader};
pub use signature::{page_signature, page_signature_of};
pub use social::SOCIAL_NETWORKS_VERSION;
pub use stream::{
    Held, Pass, Query, StreamSelector, Streamed, Streaming, fuzz_stream_differential,
};
