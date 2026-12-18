//! Bounded offline CSV/TSV and XML feed parsing (spec #4755, #4857; ADR 0119).
//!
//! Pure over caller-supplied bytes: zero network I/O, zero filesystem I/O,
//! zero external entity retrieval, zero DTD/ENTITY expansion, and zero
//! encoding guessing. Parses each document once (`Row::PageDocumentParses`,
//! zero `Row::PageParses`), producing typed [`FeedRowRecord`] entries with
//! strictly increasing `source_order` and 1-based `occurrence_index` so
//! adjacent identical rows or XML nodes never collapse during explicit
//! crawl Dataset staging, while offline `document.convert` produces values,
//! Markdown, text, and tables with zero Dataset created.

#![expect(
    unreachable_pub,
    reason = "feeds public API will be re-exported by the #4857 integration wiring"
)]
#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "feeds module will be wired into convert.rs and crawl staging by the #4857 integration worker"
    )
)]

mod csv_feed;
mod render;
mod xml_feed;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use encoding_rs::Encoding;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{
    ConvertEncodingSource, ConvertFormats, ConvertInvalidReason, ConvertResult,
    ConvertUnsupportedReason, DocumentOmission, DocumentTextStatus,
};
use goodfetch_protocol::page::{FormatsRequest, Metadata, PageFormats, Table};
use serde_json::{Map, Value};

use crate::bounded_io::{
    DEFAULT_MAX_MEMBER_BYTES, DEFAULT_MAX_PREALLOC_BYTES, DEFAULT_MAX_RATIO,
    DEFAULT_MAX_TOTAL_BYTES, DecodedText, ExpansionBudget, ExpansionLimits,
};
use crate::convert_error::ConvertError;

/// Canonical MIME type essence for CSV feeds.
pub const CSV_CONTENT_TYPE: &str = "text/csv";
/// Canonical MIME type essence for TSV feeds.
pub const TSV_CONTENT_TYPE: &str = "text/tab-separated-values";
/// Canonical MIME type essence for RSS XML feeds.
pub const RSS_CONTENT_TYPE: &str = "application/rss+xml";
/// Canonical MIME type essence for Atom XML feeds.
pub const ATOM_CONTENT_TYPE: &str = "application/atom+xml";
/// Canonical MIME type essence for generic XML documents/feeds.
pub const XML_CONTENT_TYPE: &str = "application/xml";

/// Default maximum logical rows or selected XML nodes accepted for a standalone feed.
pub const DEFAULT_FEED_MAX_ENTRIES: usize = 65_536;
/// Default maximum XML element nesting depth for standalone feed parsing.
pub const DEFAULT_FEED_MAX_DEPTH: usize = 32;
/// Hard safety ceiling on XML element nesting depth regardless of caller limits.
pub const MAX_XML_DEPTH: usize = 64;

/// Format family of a parsed delimited or XML feed document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FeedKind {
    /// Comma-separated values (`text/csv`).
    Csv,
    /// Tab-separated values (`text/tab-separated-values`).
    Tsv,
    /// RSS 0.9x / 1.0 / 2.0 syndication feed (`application/rss+xml`).
    XmlRss,
    /// Atom 1.0 syndication feed (`application/atom+xml`).
    XmlAtom,
    /// XML Sitemap or Sitemap Index (`<urlset>` / `<sitemapindex>`).
    XmlSitemap,
    /// Generic XML document with auto-detected or explicitly selected nodes.
    XmlGeneric,
}

impl FeedKind {
    /// Returns the canonical MIME type essence for this feed kind.
    pub const fn canonical_content_type(self) -> &'static str {
        match self {
            Self::Csv => CSV_CONTENT_TYPE,
            Self::Tsv => TSV_CONTENT_TYPE,
            Self::XmlRss => RSS_CONTENT_TYPE,
            Self::XmlAtom => ATOM_CONTENT_TYPE,
            Self::XmlSitemap | Self::XmlGeneric => XML_CONTENT_TYPE,
        }
    }

    /// Returns `true` for delimited tabular feeds (`Csv`, `Tsv`).
    pub const fn is_delimited(self) -> bool {
        matches!(self, Self::Csv | Self::Tsv)
    }

    /// Returns `true` for XML feeds and documents.
    pub const fn is_xml(self) -> bool {
        !self.is_delimited()
    }

    /// Maps a lowercase MIME type essence to a supported [`FeedKind`], if any.
    pub fn from_content_type(essence: &str) -> Option<Self> {
        match essence {
            "text/csv" | "application/csv" => Some(Self::Csv),
            "text/tab-separated-values" | "text/tsv" => Some(Self::Tsv),
            "application/rss+xml" | "text/rss+xml" => Some(Self::XmlRss),
            "application/atom+xml" => Some(Self::XmlAtom),
            "application/xml" | "text/xml" | "application/rdf+xml" => Some(Self::XmlGeneric),
            other if is_generic_xml_feed_mime(other) => Some(Self::XmlGeneric),
            _ => None,
        }
    }
}

fn is_generic_xml_feed_mime(essence: &str) -> bool {
    if !essence.ends_with("+xml") {
        return false;
    }
    if !(essence.starts_with("application/") || essence.starts_with("text/")) {
        return false;
    }
    !matches!(essence, "application/xhtml+xml" | "application/mathml+xml")
        && !essence.starts_with("application/vnd.")
        && !essence.starts_with("text/vnd.")
}

/// Selects which XML elements become logical [`FeedRowRecord`] entries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum FeedNodeSelector {
    /// Auto-detect standard feed items (`<item>` for RSS, `<entry>` for Atom,
    /// `<url>` / `<sitemap>` for sitemaps, or direct children of the root
    /// element for generic XML).
    #[default]
    Auto,
    /// Select elements matching a single element name (local name when no `:`
    /// is present, or exact qualified name when a namespace prefix is given).
    ElementName(String),
    /// Select elements matching an explicit root-to-node path of element names
    /// (for example `["catalog", "products", "product"]`).
    Path(Vec<String>),
}

impl FeedNodeSelector {
    /// Parses a caller-supplied selector string (`"item"`, `"dc:item"`, or
    /// `"/catalog/products/product"`).
    ///
    /// # Errors
    ///
    /// Returns [`ConvertError::Invalid`] with [`ConvertInvalidReason::InvalidField`]
    /// if the selector is empty or contains empty/invalid XML name segments.
    pub fn parse(raw: &str) -> Result<Self, ConvertError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(invalid_selector_error(
                "XML feed node selector must not be empty".to_owned(),
            ));
        }

        let body = trimmed.strip_prefix('/').unwrap_or(trimmed);
        if body.is_empty() {
            return Err(invalid_selector_error(format!(
                "XML feed node selector `{raw}` contains no element name"
            )));
        }

        if body.contains('/') {
            let mut segments = Vec::new();
            for segment in body.split('/') {
                validate_xml_selector_segment(segment, raw)?;
                segments.push(segment.to_owned());
            }
            Ok(Self::Path(segments))
        } else {
            validate_xml_selector_segment(body, raw)?;
            if trimmed.starts_with('/') {
                Ok(Self::Path(vec![body.to_owned()]))
            } else {
                Ok(Self::ElementName(body.to_owned()))
            }
        }
    }
}

fn validate_xml_selector_segment(segment: &str, full: &str) -> Result<(), ConvertError> {
    if segment.is_empty() {
        return Err(invalid_selector_error(format!(
            "XML feed node selector `{full}` contains an empty path segment"
        )));
    }
    let valid = segment
        .chars()
        .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':'))
        && !segment.starts_with(':')
        && !segment.ends_with(':')
        && segment.chars().filter(|&ch| ch == ':').count() <= 1;
    if !valid {
        return Err(invalid_selector_error(format!(
            "XML feed node selector `{full}` contains invalid element name `{segment}`"
        )));
    }
    Ok(())
}

fn invalid_selector_error(detail: String) -> ConvertError {
    ConvertError::Invalid {
        reason: ConvertInvalidReason::InvalidField,
        detail,
        fix: "Supply an XML element name such as `item` or a slash-separated path such as `/catalog/product`.".to_owned(),
    }
}

/// How column names are assigned when parsing CSV or TSV rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CsvHeaderMode {
    /// Treat the first logical row as column headers, falling back to 1-based
    /// positional names (`col_1`, `col_2`, ...) for blank header cells or
    /// overflow cells beyond the header width.
    #[default]
    FirstRow,
    /// Treat every logical row as a data record with 1-based positional column
    /// names (`col_1`, `col_2`, ...).
    Positional,
}

/// Options governing CSV and TSV parsing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CsvOptions<'a> {
    /// Field delimiter byte (default `b','` for CSV, `b'\t'` for TSV).
    pub delimiter: u8,
    /// Header handling mode (first row headers vs positional columns).
    pub header_mode: CsvHeaderMode,
    /// Whether RFC 4180 double-quote quoting and escaping is active.
    pub quoting: bool,
    /// When `true`, rows whose field count differs from the first row fail as
    /// unreadable documents instead of using positional/null fallback.
    pub strict_columns: bool,
    /// Optional forced WHATWG encoding label (step 2 of ADR 0119).
    pub forced_encoding: Option<&'static Encoding>,
    /// Optional `Content-Type` `charset` parameter (step 3 of ADR 0119).
    pub declared_charset: Option<&'a str>,
}

impl Default for CsvOptions<'_> {
    fn default() -> Self {
        Self::csv()
    }
}

impl CsvOptions<'_> {
    /// Standard comma-separated CSV options.
    pub const fn csv() -> Self {
        Self {
            delimiter: b',',
            header_mode: CsvHeaderMode::FirstRow,
            quoting: true,
            strict_columns: false,
            forced_encoding: None,
            declared_charset: None,
        }
    }

    /// Standard tab-separated TSV options.
    pub const fn tsv() -> Self {
        Self {
            delimiter: b'\t',
            header_mode: CsvHeaderMode::FirstRow,
            quoting: true,
            strict_columns: false,
            forced_encoding: None,
            declared_charset: None,
        }
    }
}

/// Options governing XML feed and node parsing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct XmlOptions<'a> {
    /// Which XML nodes become logical [`FeedRowRecord`] entries.
    pub selector: FeedNodeSelector,
    /// Optional declared MIME essence (defaults to `"application/xml"`).
    pub content_type: Option<&'a str>,
    /// Optional forced WHATWG encoding label (step 2 of ADR 0119).
    pub forced_encoding: Option<&'static Encoding>,
    /// Optional `Content-Type` `charset` parameter (step 3 of ADR 0119).
    pub declared_charset: Option<&'a str>,
}

/// Unified options for [`parse_feed`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FeedParseOptions<'a> {
    /// CSV/TSV header handling mode (ignored for XML).
    pub csv_header_mode: CsvHeaderMode,
    /// Strict equal-column-count enforcement for CSV/TSV (ignored for XML).
    pub csv_strict_columns: bool,
    /// XML node selector (ignored for CSV/TSV).
    pub xml_selector: FeedNodeSelector,
    /// Optional forced WHATWG encoding label (step 2 of ADR 0119).
    pub forced_encoding: Option<&'static Encoding>,
    /// Optional `Content-Type` `charset` parameter (step 3 of ADR 0119).
    pub declared_charset: Option<&'a str>,
}

/// Resolved character encoding metadata for a parsed feed document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedEncoding {
    /// Canonical WHATWG encoding name (for example `"UTF-8"`, `"windows-1252"`, `"Shift_JIS"`).
    pub name: String,
    /// Step in ADR 0119's order that selected this encoding.
    pub source: ConvertEncodingSource,
}

impl FeedEncoding {
    pub(super) fn from_decoded(decoded: &DecodedText) -> Self {
        Self {
            name: decoded.resolved.encoding.name().to_owned(),
            source: decoded.encoding_source(),
        }
    }
}

/// One logical CSV row or selected XML node in committed source order.
///
/// Adjacent identical rows or XML nodes always receive strictly increasing
/// `source_order` and `occurrence_index` identities so Crawl Dataset staging
/// never deduplicates distinct occurrences (#4857).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedRowRecord {
    /// 1-based logical occurrence identity in source order (`1..=N`).
    pub occurrence_index: u64,
    /// 0-based committed source order position (`0..N`).
    pub source_order: u64,
    /// Slash-separated XML element path from root (for example `"rss/channel/item"`),
    /// or `None` for delimited CSV/TSV rows.
    pub node_path: Option<String>,
    /// Structured key-value payload with deterministic key order.
    pub fields: BTreeMap<String, Value>,
    /// Plain-text rendering of this single row or node.
    pub raw_text: String,
}

impl FeedRowRecord {
    /// Materializes this logical occurrence into a deterministic JSON object
    /// suitable for Crawl Dataset staging without losing `occurrence_index`,
    /// `source_order`, or `node_path`.
    pub fn to_dataset_object(&self) -> Map<String, Value> {
        let mut obj = Map::new();
        obj.insert(
            "occurrence_index".to_owned(),
            Value::from(self.occurrence_index),
        );
        obj.insert("source_order".to_owned(), Value::from(self.source_order));
        if let Some(path) = &self.node_path {
            obj.insert("node_path".to_owned(), Value::String(path.clone()));
        }
        let mut fields_map = Map::new();
        for (key, value) in &self.fields {
            fields_map.insert(key.clone(), value.clone());
        }
        obj.insert("fields".to_owned(), Value::Object(fields_map));
        obj
    }
}

/// Parsed, bounded CSV/TSV or XML feed document ready for offline
/// `document.convert` rendering (zero Dataset created) and explicit crawl
/// Dataset staging (one Dataset Record per logical occurrence).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedDocument {
    /// Detected or declared feed format family.
    pub kind: FeedKind,
    /// Canonical MIME type essence for this feed.
    pub content_type: String,
    /// Optional feed-level title (for example RSS `<channel><title>` or Atom `<feed><title>`).
    pub title: Option<String>,
    /// Optional feed-level description or subtitle.
    pub description: Option<String>,
    /// Optional feed-level language tag.
    pub lang: Option<String>,
    /// Declared or normalized column names in source order (populated for CSV/TSV).
    pub columns: Vec<String>,
    /// Extracted logical rows or selected XML nodes in exact source order.
    pub records: Vec<FeedRowRecord>,
    /// Plain-text representation of the feed.
    pub text: String,
    /// Markdown representation of the feed (GFM table for CSV/TSV, structured Markdown for XML).
    pub markdown: String,
    /// Structured tables (populated for CSV/TSV; empty for XML feeds).
    pub tables: Vec<Table>,
    /// Resolved ADR 0119 character encoding metadata.
    pub encoding: FeedEncoding,
    /// Explicit omissions recorded during parsing, if any.
    pub omissions: Vec<DocumentOmission>,
}

impl FeedDocument {
    /// Builds protocol [`Metadata`] for this feed when requested by
    /// `document.convert` or `page.formats`.
    pub fn metadata(&self) -> Metadata {
        Metadata {
            title: self.title.clone(),
            description: self.description.clone(),
            canonical: None,
            lang: self.lang.clone(),
            open_graph: Vec::new(),
            twitter: Vec::new(),
            json_ld: Vec::new(),
            microdata: Vec::new(),
            meta: BTreeMap::new(),
        }
    }
}

/// Returns default bounded [`ExpansionLimits`] tailored for standalone CSV/TSV
/// and XML feed parsing.
pub const fn default_feed_limits() -> ExpansionLimits {
    ExpansionLimits {
        max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        max_member_bytes: DEFAULT_MAX_MEMBER_BYTES,
        max_entries: DEFAULT_FEED_MAX_ENTRIES,
        max_ratio: DEFAULT_MAX_RATIO,
        max_depth: DEFAULT_FEED_MAX_DEPTH,
        max_prealloc_bytes: DEFAULT_MAX_PREALLOC_BYTES,
    }
}

/// Parses raw CSV or TSV bytes once (`Row::PageDocumentParses`, zero
/// `Row::PageParses`), enforcing all limits against `budget`.
///
/// # Errors
///
/// Returns [`ConvertError::EncodingUnresolved`] if character decoding cannot be
/// resolved without guessing, or [`ConvertError::Invalid`] with
/// [`ConvertInvalidReason::UnreadableDocument`] on malformed quoting/columns or
/// [`ConvertInvalidReason::LimitExceeded`] when row, column, cell, or byte
/// bounds are exceeded.
pub fn parse_csv_feed(
    bytes: &[u8],
    options: &CsvOptions<'_>,
    budget: &mut ExpansionBudget,
    work: &CountedWork,
) -> Result<FeedDocument, ConvertError> {
    work.count(Row::PageDocumentParses);
    csv_feed::parse_csv_bytes(bytes, options, budget)
}

/// Parses raw XML feed/document bytes once (`Row::PageDocumentParses`, zero
/// `Row::PageParses`), refusing DTD/ENTITY/XXE and enforcing depth, node, and
/// byte limits against `budget`.
///
/// # Errors
///
/// Returns [`ConvertError::EncodingUnresolved`] if character decoding cannot be
/// resolved without guessing, or [`ConvertError::Invalid`] with
/// [`ConvertInvalidReason::UnreadableDocument`] on DTD/ENTITY/XXE, disallowed
/// entity references, or malformed XML, or [`ConvertInvalidReason::LimitExceeded`]
/// when depth, element, attribute, entry, or byte bounds are exceeded.
pub fn parse_xml_feed(
    bytes: &[u8],
    options: &XmlOptions<'_>,
    budget: &mut ExpansionBudget,
    work: &CountedWork,
) -> Result<FeedDocument, ConvertError> {
    work.count(Row::PageDocumentParses);
    xml_feed::parse_xml_bytes(bytes, options, budget)
}

/// Dispatches raw bytes to the appropriate bounded CSV/TSV or XML feed parser
/// based on the resolved MIME `content_type` essence.
///
/// # Errors
///
/// Returns [`ConvertError::Unsupported`] with
/// [`ConvertUnsupportedReason::UnsupportedContentType`] if `content_type` is
/// not a supported feed MIME essence, or propagates any encoding, syntax,
/// security, or limit error from [`parse_csv_feed`] or [`parse_xml_feed`].
pub fn parse_feed(
    bytes: &[u8],
    content_type: &str,
    options: &FeedParseOptions<'_>,
    budget: &mut ExpansionBudget,
    work: &CountedWork,
) -> Result<FeedDocument, ConvertError> {
    let Some(kind) = FeedKind::from_content_type(content_type) else {
        return Err(ConvertError::Unsupported {
            content_type: Some(content_type.to_owned()),
            reason: ConvertUnsupportedReason::UnsupportedContentType,
            fix: format!("`{content_type}` is not a supported CSV, TSV, or XML feed content type."),
        });
    };

    match kind {
        FeedKind::Csv => {
            let csv_opts = CsvOptions {
                delimiter: b',',
                header_mode: options.csv_header_mode,
                quoting: true,
                strict_columns: options.csv_strict_columns,
                forced_encoding: options.forced_encoding,
                declared_charset: options.declared_charset,
            };
            parse_csv_feed(bytes, &csv_opts, budget, work)
        }
        FeedKind::Tsv => {
            let tsv_opts = CsvOptions {
                delimiter: b'\t',
                header_mode: options.csv_header_mode,
                quoting: true,
                strict_columns: options.csv_strict_columns,
                forced_encoding: options.forced_encoding,
                declared_charset: options.declared_charset,
            };
            parse_csv_feed(bytes, &tsv_opts, budget, work)
        }
        FeedKind::XmlRss | FeedKind::XmlAtom | FeedKind::XmlSitemap | FeedKind::XmlGeneric => {
            let xml_opts = XmlOptions {
                selector: options.xml_selector.clone(),
                content_type: Some(content_type),
                forced_encoding: options.forced_encoding,
                declared_charset: options.declared_charset,
            };
            parse_xml_feed(bytes, &xml_opts, budget, work)
        }
    }
}

/// Validates `document.convert` format compatibility for CSV/TSV and XML feeds
/// BEFORE parsing so incompatible HTML/DOM or paginated representations fail
/// at the earliest point (spec #4755).
///
/// # Errors
///
/// Returns [`ConvertError::Unsupported`] with
/// [`ConvertUnsupportedReason::OcrAssetsUnavailable`] when `ocr` is requested
/// or [`ConvertUnsupportedReason::IncompatibleFormats`] when HTML-only,
/// CSS `fields`, or paginated formats are requested.
pub fn validate_feed_convert_formats(
    content_type: &str,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
) -> Result<(), ConvertError> {
    if formats.ocr == Some(true) {
        return Err(ConvertError::Unsupported {
            content_type: Some(content_type.to_owned()),
            reason: ConvertUnsupportedReason::OcrAssetsUnavailable,
            fix: "Local OCR is not available in this build; omit `ocr` for text feeds.".to_owned(),
        });
    }
    if formats.html.is_some()
        || formats.links == Some(true)
        || formats.images == Some(true)
        || formats.contacts == Some(true)
        || !fields.is_empty()
    {
        return Err(ConvertError::Unsupported {
            content_type: Some(content_type.to_owned()),
            reason: ConvertUnsupportedReason::IncompatibleFormats,
            fix: "CSV and XML feeds are not HTML DOM pages; request `markdown`, `text`, `tables`, or `metadata` without HTML-only formats or CSS `fields`.".to_owned(),
        });
    }
    if formats.per_page_markdown == Some(true) || formats.layout == Some(true) {
        return Err(ConvertError::Unsupported {
            content_type: Some(content_type.to_owned()),
            reason: ConvertUnsupportedReason::IncompatibleFormats,
            fix: "`per_page_markdown` and `layout` apply only to paginated documents; use `markdown`, `text`, `tables`, or `metadata` for feeds.".to_owned(),
        });
    }
    Ok(())
}

/// Projects a [`FeedDocument`] into an offline [`ConvertResult`] (zero Dataset
/// created).
///
/// # Errors
///
/// Propagates [`ConvertError::Unsupported`] from
/// [`validate_feed_convert_formats`] if incompatible or unavailable formats are
/// requested.
pub fn feed_convert_result(
    parsed: &FeedDocument,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
    base_url: Option<String>,
    raw_bytes_length: u64,
) -> Result<ConvertResult, ConvertError> {
    validate_feed_convert_formats(&parsed.content_type, formats, fields)?;

    let text_status = if parsed.text.is_empty() && parsed.records.is_empty() {
        DocumentTextStatus::InsufficientText
    } else {
        DocumentTextStatus::Present
    };

    Ok(ConvertResult {
        content_type: parsed.content_type.clone(),
        encoding: Some(parsed.encoding.name.clone()),
        encoding_source: Some(parsed.encoding.source),
        base_url,
        main_content: None,
        markdown: (formats.markdown == Some(true)).then(|| parsed.markdown.clone()),
        text: (formats.text == Some(true)).then(|| parsed.text.clone()),
        html: None,
        links: None,
        images: None,
        tables: (formats.tables == Some(true)).then(|| parsed.tables.clone()),
        metadata: (formats.metadata == Some(true)).then(|| parsed.metadata()),
        contacts: None,
        fields: Map::new(),
        text_status: Some(text_status),
        pages: None,
        omissions: parsed.omissions.clone(),
        raw_bytes_length,
    })
}

/// Validates `page.formats` compatibility for an explicitly selected CSV/TSV
/// or XML feed crawl response BEFORE parsing.
///
/// # Errors
///
/// Returns [`ConvertError::Unsupported`] with
/// [`ConvertUnsupportedReason::OcrAssetsUnavailable`] when `ocr` is requested
/// or [`ConvertUnsupportedReason::IncompatibleFormats`] when HTML-only or
/// paginated formats are requested.
pub fn validate_feed_page_formats(
    content_type: &str,
    request: &FormatsRequest,
) -> Result<(), ConvertError> {
    if request.ocr.is_some() {
        return Err(ConvertError::Unsupported {
            content_type: Some(content_type.to_owned()),
            reason: ConvertUnsupportedReason::OcrAssetsUnavailable,
            fix: "Local OCR is not available in this build; omit `ocr` for text feeds.".to_owned(),
        });
    }
    if request.html.is_some()
        || request.links.is_some()
        || request.images.is_some()
        || request.media.is_some()
        || request.contacts.is_some()
        || request.passages.is_some()
        || request.per_page_markdown.is_some()
        || request.layout.is_some()
    {
        return Err(ConvertError::Unsupported {
            content_type: Some(content_type.to_owned()),
            reason: ConvertUnsupportedReason::IncompatibleFormats,
            fix: "Feed `page.formats` supports `markdown`, `text`, `tables`, and `metadata`; omit HTML-only or paginated formats.".to_owned(),
        });
    }
    Ok(())
}

/// Projects a [`FeedDocument`] into a [`PageFormats`] answer for `page.formats`.
///
/// # Errors
///
/// Propagates [`ConvertError::Unsupported`] from [`validate_feed_page_formats`]
/// if incompatible or unavailable formats are requested.
pub fn feed_page_formats(
    parsed: &FeedDocument,
    request: &FormatsRequest,
    url: &str,
) -> Result<PageFormats, ConvertError> {
    validate_feed_page_formats(&parsed.content_type, request)?;

    let text_status = if parsed.text.is_empty() && parsed.records.is_empty() {
        DocumentTextStatus::InsufficientText
    } else {
        DocumentTextStatus::Present
    };

    Ok(PageFormats {
        url: url.to_owned(),
        base_url: url.to_owned(),
        main_content: None,
        markdown: request.markdown.map(|_| parsed.markdown.clone()),
        html: None,
        text: request.text.map(|_| parsed.text.clone()),
        links: None,
        images: None,
        media: None,
        tables: request.tables.map(|_| parsed.tables.clone()),
        metadata: request.metadata.map(|_| parsed.metadata()),
        contacts: None,
        passages: None,
        resolved: None,
        text_status: Some(text_status),
        pages: None,
        omissions: (!parsed.omissions.is_empty()).then(|| parsed.omissions.clone()),
    })
}
