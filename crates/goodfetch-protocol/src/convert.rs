//! Offline byte conversion (`document.convert`, spec #4755, #4852, #4853;
//! ADR 0119): converts caller-supplied bytes into requested text, Markdown,
//! HTML, tables, metadata, links, images, contacts, named fields, or paginated
//! document views without initiating any network request, browser, Run, index,
//! history, or implicit persistence. Shared by Collie and Foxhound.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::catalog::{
    Entries, ErrorCodeDefinition, ErrorGroup, Operation, OperationClass, OperationKind,
    ProtocolVersion, Reach, Stability, schema_of,
};
use crate::page::{Contacts, HtmlKind, Image, Link, MainContent, Metadata, Table};

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// Where the character encoding of converted text/HTML bytes came from
/// (ADR 0119 decoding order).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConvertEncodingSource {
    /// Byte order mark at the start of the input.
    Bom,
    /// Caller-forced `encoding` parameter.
    Forced,
    /// Recognized `charset` parameter on `content_type`.
    Header,
    /// HTML `<meta>` prescan or leading XML declaration in the bytes.
    Meta,
    /// Undeclared bytes that are valid UTF-8.
    Utf8,
}

/// Overall selectable-text status of a non-HTML document such as a PDF.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DocumentTextStatus {
    /// At least one page yielded selectable text.
    Present,
    /// No page yielded selectable text (for example all pages are blank or scanned).
    InsufficientText,
}

/// Classification of one page in a paginated document (such as a PDF).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DocumentPageStatus {
    /// Selectable text was extracted from this page.
    Text,
    /// Page contains no selectable text and no image/drawing content.
    Blank,
    /// Page contains image or graphic content without selectable text.
    Scanned,
    /// Page content stream or objects could not be read cleanly.
    Unreadable,
}

/// Why a document page or position omitted selectable text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DocumentOmissionReason {
    /// The page is blank.
    BlankPage,
    /// The page appears scanned with no selectable text layer.
    ScannedNoSelectableText,
    /// Local OCR was requested but required local OCR assets are not available.
    OcrAssetsUnavailable,
    /// The page stream or object structure could not be parsed.
    UnreadablePage,
}

/// Structural role of a positioned layout block on a document page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LayoutBlockKind {
    /// A heading-sized text block.
    Heading,
    /// A body text paragraph or line block.
    Paragraph,
}

/// One positioned text block on a document page in reading order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LayoutBlock {
    /// 1-based page number.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page: u32,
    /// 0-based reading-order index on the page.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub index: u32,
    /// Left coordinate in hundredths of a PDF point (1 pt = 100 units).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub x_centipt: i32,
    /// Top-origin vertical coordinate in hundredths of a PDF point.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub y_centipt: i32,
    /// Estimated block width in hundredths of a PDF point.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub width_centipt: u32,
    /// Estimated block height in hundredths of a PDF point.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub height_centipt: u32,
    /// Font size in hundredths of a PDF point when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub font_size_centipt: Option<u32>,
    /// Structural role of the block.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kind: LayoutBlockKind,
    /// Block text content.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub text: String,
}

/// One page of a paginated document in original `1..=N` page order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DocumentPage {
    /// Original 1-based page number, never shifted by preceding omissions.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page: u32,
    /// Outcome classification for this page.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub status: DocumentPageStatus,
    /// Extracted text for this page when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub text: Option<String>,
    /// Per-page Markdown when `per_page_markdown` was requested and text exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub markdown: Option<String>,
    /// Positioned layout blocks in reading order when `layout` was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub layout: Option<Vec<LayoutBlock>>,
    /// Explicit omission reason when this page has no selectable text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub omission_reason: Option<DocumentOmissionReason>,
}

/// One recorded omission in a converted or read document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DocumentOmission {
    /// Original 1-based page number when tied to a page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page: Option<u32>,
    /// Typed reason for the omission.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: DocumentOmissionReason,
    /// Optional human-readable detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub detail: Option<String>,
}

/// Compact requested output formats for `document.convert`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConvertFormats {
    /// Document content as Markdown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub markdown: Option<bool>,
    /// Plain text content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub text: Option<bool>,
    /// HTML slice (`main`, `cleaned`, or `raw`); refused for non-HTML files such as PDFs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub html: Option<HtmlKind>,
    /// Resolved links (HTML).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub links: Option<bool>,
    /// Resolved images (HTML).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub images: Option<bool>,
    /// Extracted tables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub tables: Option<bool>,
    /// Document metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub metadata: Option<bool>,
    /// Contacts (HTML).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub contacts: Option<bool>,
    /// Opt-in per-page Markdown for paginated documents (PDF).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub per_page_markdown: Option<bool>,
    /// Opt-in positioned layout blocks in reading order for paginated documents (PDF).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub layout: Option<bool>,
    /// Opt-in local OCR; fails explicitly when local OCR assets are unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub ocr: Option<bool>,
}

impl ConvertFormats {
    /// Whether no format flag was enabled.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.markdown != Some(true)
            && self.text != Some(true)
            && self.html.is_none()
            && self.links != Some(true)
            && self.images != Some(true)
            && self.tables != Some(true)
            && self.metadata != Some(true)
            && self.contacts != Some(true)
            && self.per_page_markdown != Some(true)
            && self.layout != Some(true)
            && self.ocr != Some(true)
    }
}

/// Input parameters for `document.convert`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConvertParams {
    /// Base64-encoded input bytes to convert offline.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub bytes: String,
    /// Optional declared `Content-Type` header (for example `text/html; charset=shift_jis` or `application/pdf`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub content_type: Option<String>,
    /// Optional filename hint used only for sniffing when `content_type` is absent; never opened on disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub filename: Option<String>,
    /// Optional forced WHATWG encoding label applied after BOM and before header/meta declarations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub encoding: Option<String>,
    /// Optional base URL used only to resolve relative references offline; never fetched or invented.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub base_url: Option<String>,
    /// Requested output formats; defaults to `markdown: true` when omitted and `fields` is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub formats: Option<ConvertFormats>,
    /// Named fields read from HTML (`name -> CSS selector or xpath:<expr>`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fields: BTreeMap<String, String>,
    /// Optional caller-lowered decoded input byte limit (capped by `network.max_body_size`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_bytes: Option<u64>,
}

/// Output of `document.convert`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConvertResult {
    /// Resolved MIME type essence (for example `text/html` or `application/pdf`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub content_type: String,
    /// Canonical WHATWG encoding name used to decode text/HTML bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub encoding: Option<String>,
    /// Where the character encoding came from in ADR 0119 order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub encoding_source: Option<ConvertEncodingSource>,
    /// Resolved base URL when supplied; `null`/omitted when none was given (never invented for stdin).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub base_url: Option<String>,
    /// Whether main content was found for HTML main-content formats; absent for non-HTML files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "MainContent", extend("arrived_in" = "0.1"))]
    pub main_content: Option<MainContent>,
    /// Converted Markdown when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub markdown: Option<String>,
    /// Extracted plain text when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub text: Option<String>,
    /// Extracted HTML slice when requested (HTML inputs only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub html: Option<String>,
    /// Extracted links when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub links: Option<Vec<Link>>,
    /// Extracted images when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub images: Option<Vec<Image>>,
    /// Extracted tables when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub tables: Option<Vec<Table>>,
    /// Extracted metadata when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub metadata: Option<Metadata>,
    /// Extracted contacts when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub contacts: Option<Contacts>,
    /// Evaluated named fields for HTML inputs, `null` where absent.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fields: Map<String, Value>,
    /// Selectable-text outcome for paginated/non-HTML documents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub text_status: Option<DocumentTextStatus>,
    /// Per-page outcomes in `1..=N` page order for paginated documents (PDF).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub pages: Option<Vec<DocumentPage>>,
    /// Omitted pages or positions with explicit reasons.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub omissions: Vec<DocumentOmission>,
    /// Decoded input size in bytes.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub raw_bytes_length: u64,
}

/// Why a conversion format or option combination was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConvertUnsupportedReason {
    /// The input content type has no built-in converter.
    UnsupportedContentType,
    /// Two or more requested representations cannot be produced for this content type.
    IncompatibleFormats,
    /// Local OCR was requested but local OCR assets are not available.
    OcrAssetsUnavailable,
    /// The supplied `encoding` label is not a recognized WHATWG encoding.
    InvalidEncoding,
    /// The supplied `base_url` is not a valid absolute URL.
    InvalidBaseUrl,
}

/// Details of `convert_format_unsupported`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConvertFormatUnsupportedDetails {
    /// Resolved or declared content type when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub content_type: Option<String>,
    /// Typed reason for the refusal.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: ConvertUnsupportedReason,
    /// Actionable fix.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fix: String,
}

/// Details of `convert_encoding_unresolved`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConvertEncodingUnresolvedDetails {
    /// Resolved content type whose encoding could not be determined offline.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub content_type: String,
    /// Actionable fix naming `encoding`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fix: String,
}

/// Why supplied conversion bytes could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConvertInvalidReason {
    /// `bytes` is not valid Base64.
    InvalidBase64,
    /// Document structure is corrupt, encrypted without key, or unreadable.
    UnreadableDocument,
    /// Document exceeded bounded parse, expansion, or page safety limits.
    LimitExceeded,
    /// A named field selector or XPath expression is invalid.
    InvalidField,
}

/// Details of `convert_input_invalid`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConvertInputInvalidDetails {
    /// Typed reason the input could not be converted.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: ConvertInvalidReason,
    /// Diagnostic detail.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub detail: String,
    /// Actionable fix.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fix: String,
}

/// `convert_encoding_unresolved` (ADR 0119, spec #4755).
pub const CONVERT_ENCODING_UNRESOLVED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "convert_encoding_unresolved",
    description: "Offline conversion bytes had no BOM, forced `encoding`, recognized `Content-Type` charset, or in-body declaration, and are not valid UTF-8. Conversion never guesses or launches a browser. Supply `encoding` explicitly.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// `convert_format_unsupported` (ADR 0119, spec #4755).
pub const CONVERT_FORMAT_UNSUPPORTED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "convert_format_unsupported",
    description: "The supplied content type is unsupported, the requested output formats are incompatible (such as PDF Markdown combined with HTML), requested local OCR assets are unavailable, or `encoding`/`base_url` is invalid.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// `convert_input_invalid` (ADR 0119, spec #4755).
pub const CONVERT_INPUT_INVALID: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "convert_input_invalid",
    description: "Supplied conversion input could not be decoded or parsed: invalid Base64, unreadable/corrupt document, safety limit exceeded, or invalid field selector.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// `document.convert`.
pub const DOCUMENT_CONVERT: Operation = Operation {
    name: "document.convert",
    description: "Converts caller-supplied Base64 bytes (HTML or PDF) offline into text, Markdown, fields, or per-page/layout views with zero network, browser, Run, or persistence.",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<ConvertParams>,
    result: schema_of::<ConvertResult>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// Every entry this module defines.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[DOCUMENT_CONVERT],
    events: &[],
    handler_requests: &[],
    error_codes: &[
        CONVERT_ENCODING_UNRESOLVED,
        CONVERT_FORMAT_UNSUPPORTED,
        CONVERT_INPUT_INVALID,
    ],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[],
    hook_stages: &[],
    shared_type_values: &[],
};
