//! Passage citations and resolution contracts (spec #4757, ticket #4864):
//! versioned references to exact occurrences inside a named extraction, with
//! observed source digest, extraction rules and version, heading hierarchy,
//! optional page identity, half-open UTF-8 byte ranges, and typed rejection
//! reasons.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::MarkdownContent;
use crate::catalog::{ErrorCodeDefinition, ErrorGroup, ProtocolVersion};

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// `passage_invalid`: a passage citation could not be resolved against the
/// observed document or extraction.
pub const PASSAGE_INVALID: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "passage_invalid",
    description: "The passage citation cannot be resolved against the observed document and extraction (changed source, mismatched extraction rules or version, invalid UTF-8 byte range, unavailable content, or excerpt mismatch).",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// Passage citation offset unit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RangeUnit {
    /// Half-open UTF-8 byte offsets.
    #[default]
    Utf8Bytes,
}

/// Which source produced the extracted Markdown content for an extraction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MainContentSource {
    /// The chosen built-in or plugin Extractor found Main content.
    Extractor,
    /// The Extractor found nothing, so the supported landmarks fallback
    /// supplied Main content.
    Fallback,
    /// Whole cleaned body (`content: "full"`).
    Full,
    /// The document has no Main content (`main_content: "none"`).
    None,
}

/// The extraction rules and version that produced a document's canonical
/// Markdown before link numbering, ranking, or context repetition.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExtractionIdentity {
    /// Canonical stable identifier encoding extractor, version, content mode,
    /// readability mode, rules version, and Clean-up rules version.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub id: String,
    /// Effective Extractor name (e.g. `dom_smoothie`, `trafilatura`, or plugin name).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub extractor: String,
    /// Extractor version string.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub extractor_version: String,
    /// Markdown content slice (`main`, `full`, or `fit`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub content: MarkdownContent,
    /// Effective readability attempt mode (`retry`, `single_attempt`, or `none`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub readability: String,
    /// Passage and Markdown extraction rules version.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub rules_version: String,
    /// Clean-up rules version digest when cosmetic removal ran; omitted when none ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String", extend("arrived_in" = "0.1"))]
    pub clean_up_version: Option<String>,
    /// Whether Main content came from the Extractor, supported fallback, full body, or none.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub main_content_source: MainContentSource,
}

/// Verifiable reference to one exact passage occurrence.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PassageRef {
    /// Source SHA-256 hex.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub source_sha256: String,
    /// Extraction id.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub extraction: String,
    /// Start UTF-8 byte.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub start: u64,
    /// End UTF-8 byte.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub end: u64,
    /// Offset unit.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub unit: RangeUnit,
    /// 1-based page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub page: Option<u32>,
    /// Expected excerpt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String", extend("arrived_in" = "0.1"))]
    pub excerpt: Option<String>,
}

/// A range in canonical extraction coordinates that represents unavailable
/// content (for example an unavailable page in a multi-page document).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnavailableRange {
    /// Inclusive start byte offset in UTF-8 bytes.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub start: u64,
    /// Exclusive end byte offset in UTF-8 bytes.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub end: u64,
    /// Explicit offset unit (`utf8_bytes`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub unit: RangeUnit,
    /// 1-based page number when the unavailable span belongs to a page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub page: Option<u32>,
    /// Human-readable reason the span is unavailable.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: String,
}

/// The structural kind of an extracted passage unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PassageKind {
    /// An ATX heading when a section has no body block.
    Heading,
    /// A prose paragraph.
    Paragraph,
    /// A fenced code block.
    CodeBlock,
    /// A GFM table.
    Table,
    /// A Markdown list.
    List,
    /// A Markdown blockquote.
    Blockquote,
}

/// One passage of the document's canonical extraction, carrying its verifiable
/// citation, heading hierarchy, optional page number, and exact excerpt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Passage {
    /// Verifiable citation reference for this exact occurrence.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub citation: PassageRef,
    /// Structural block kind.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kind: PassageKind,
    /// Enclosing heading hierarchy from outermost to innermost.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub heading_path: Vec<String>,
    /// 1-based page number when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub page: Option<u32>,
    /// Exact UTF-8 slice at `[citation.start, citation.end)`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub excerpt: String,
    /// Local relevance score in basis points (`0..=10000`) when ranked by a query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub score: Option<u32>,
}

/// Local passage ranking method (`#4866`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PassageRankMode {
    /// Keyword matching.
    #[default]
    Keyword,
    /// Local similarity.
    Similarity,
}

/// Token counting mode (`#4866`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TokenCountMode {
    /// Exact `o200k_base`.
    #[default]
    Exact,
    /// Labeled estimate.
    Estimate,
}

/// Local passage ranking and token budget (`#4866`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PassageSelection {
    /// Ranking query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String", extend("arrived_in" = "0.1"))]
    pub query: Option<String>,
    /// Rank mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "PassageRankMode", extend("arrived_in" = "0.1"))]
    pub rank: Option<PassageRankMode>,
    /// Token budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub max_tokens: Option<u32>,
    /// Count mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "TokenCountMode", extend("arrived_in" = "0.1"))]
    pub token_count: Option<TokenCountMode>,
    /// Numbered links.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub numbered_links: bool,
}

/// Token count labeled as exact or estimate (`#4866`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TokenCount {
    /// Measured token count.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub tokens: u64,
    /// Whether the count is exact or a labeled estimate.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub mode: TokenCountMode,
    /// Tokenizer or estimator name (`o200k_base` or `utf8_chars_div_4`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub counter: String,
}

/// A required unit that could not fit even alone inside `max_tokens` (`#4866`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OversizedUnit {
    /// Citation of the unit that exceeded the budget.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub citation: PassageRef,
    /// Token count required for this unit with repeated labels and context.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub required: TokenCount,
    /// Declared token budget that was exceeded.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_tokens: u32,
}

/// One complete, self-contained passage chunk under a declared token budget (`#4866`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PassageChunk {
    /// Final serialized Markdown chunk including repeated headings, table headers, code fences, separators, and numbered link references.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub text: String,
    /// Verifiable canonical citations for every passage included in this chunk.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub citations: Vec<PassageRef>,
    /// Token count of `text` (exact or labeled estimate).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub token_count: TokenCount,
}

/// Budget accounting for budgeted passage selection (`#4866`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BudgetReport {
    /// Declared token budget.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_tokens: u32,
    /// Total tokens across all returned chunks.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub used: TokenCount,
    /// True when eligible passages were omitted after the budget filled up.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub truncated: bool,
    /// Eligible passages omitted because remaining budget was exhausted.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub omitted_passages: u32,
    /// Required units that could not fit even alone inside `max_tokens`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub oversized_units: Vec<OversizedUnit>,
}

/// The passages extracted from one observation of a page, returned when
/// `formats.passages` is requested.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Passages {
    /// Observed source document SHA-256 hex digest.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub source_sha256: String,
    /// Extraction rules and version that produced the canonical Markdown.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub extraction: ExtractionIdentity,
    /// Extracted passages in document order (or ranked order when a query is set).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub passages: Vec<Passage>,
    /// Unavailable spans in canonical coordinates (empty when all content is available).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub unavailable_ranges: Vec<UnavailableRange>,
    /// Complete budgeted chunks when `selection.max_tokens` was supplied.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub chunks: Vec<PassageChunk>,
    /// Budget accounting when `selection.max_tokens` was supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "BudgetReport", extend("arrived_in" = "0.1"))]
    pub budget: Option<BudgetReport>,
}

/// A passage citation resolved against an authorized original document and
/// matching extraction.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResolvedPassage {
    /// Verified observed source SHA-256 hex digest.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub source_sha256: String,
    /// Verified extraction rules and version.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub extraction: ExtractionIdentity,
    /// Enclosing heading hierarchy from outermost to innermost.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub heading_path: Vec<String>,
    /// 1-based page number when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u32", extend("arrived_in" = "0.1"))]
    pub page: Option<u32>,
    /// Explicit offset unit (`utf8_bytes`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub unit: RangeUnit,
    /// Inclusive start byte offset in UTF-8 bytes.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub start: u64,
    /// Exclusive end byte offset in UTF-8 bytes.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub end: u64,
    /// Exact resolved excerpt at `[start, end)`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub excerpt: String,
}

/// Why resolving a [`PassageRef`] was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PassageRejectionReason {
    /// The observed source digest differs from the citation's `source_sha256`.
    SourceChanged,
    /// The effective Extractor, its version, content mode, readability mode,
    /// rules version, or Clean-up rules version differs from the citation.
    ExtractionMismatch,
    /// The range is empty, out of bounds, bisects a UTF-8 character, or does
    /// not match the cited page.
    InvalidRange,
    /// The range overlaps or crosses unavailable content.
    UnavailableContent,
    /// The resolved slice does not match the citation's expected excerpt.
    ExcerptMismatch,
}

/// Typed details carried by [`PASSAGE_INVALID`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PassageInvalidDetails {
    /// Machine-readable rejection reason.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: PassageRejectionReason,
    /// Diagnostic explanation.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub message: String,
}
