//! Shared paginated-document and positioned-layout contract types used by both
//! `page.formats` and `document.convert` (spec #4755, #4853).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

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
