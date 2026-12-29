//! Shared format-compatibility validation and `ConvertResult` / `PageFormats`
//! projection helpers for all eight built-in non-HTML document families
//! (`pdf`, `word`, `spreadsheet`, `ebook`, `feeds`, `archive`, `mail`,
//! `source`) and confined process Extractor Plugins (specs #4755, #5152).

pub(crate) mod code;

use std::collections::BTreeMap;

use goodfetch_protocol::convert::{
    ConvertEncodingSource, ConvertFormats, ConvertResult, ConvertUnsupportedReason,
    DocumentOmission, DocumentOmissionReason, DocumentPage, DocumentTextStatus,
};
use goodfetch_protocol::page::passages::{PassageRef, PassageSelection, Passages, ResolvedPassage};
use goodfetch_protocol::page::{FormatsRequest, Metadata, PageFormats, Table, TablesFormat};
use goodfetch_protocol::plugin::extractor::ExtractContentResult;
use serde_json::Map;
use url::Url;

use crate::convert_error::ConvertError;
use crate::passages::links::number_markdown_links;
use crate::whitespace::collapsed;

/// Whether [`render_table_markdown`] and [`render_table_text`] prepend
/// [`Table::caption`] ahead of the rendered rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TableCaption {
    /// Emit a non-empty collapsed caption before the table rows.
    Include,
    /// Omit the caption (used when the surrounding section already emits it).
    Omit,
}

/// Renders one [`Table`] as a GFM Markdown pipe table, escaping pipes and
/// keeping empty cells intact.
pub(crate) fn render_table_markdown(table: &Table, caption: TableCaption) -> String {
    let col_count = table
        .header_rows
        .iter()
        .chain(&table.body_rows)
        .map(Vec::len)
        .max()
        .unwrap_or(0);
    if col_count == 0 {
        return String::new();
    }

    let mut all_rows: Vec<&[String]> =
        Vec::with_capacity(table.header_rows.len() + table.body_rows.len());
    for row in &table.header_rows {
        all_rows.push(row.as_slice());
    }
    for row in &table.body_rows {
        all_rows.push(row.as_slice());
    }
    let Some((first_row, rest_rows)) = all_rows.split_first() else {
        return String::new();
    };

    let mut out = String::new();
    if caption == TableCaption::Include
        && let Some(raw_caption) = &table.caption
    {
        let clean = collapsed(raw_caption);
        if !clean.is_empty() {
            out.push_str(&clean);
            out.push_str("\n\n");
        }
    }
    write_markdown_row(&mut out, first_row, col_count);
    out.push('\n');
    out.push('|');
    for _ in 0..col_count {
        out.push_str(" --- |");
    }
    for row in rest_rows {
        out.push('\n');
        write_markdown_row(&mut out, row, col_count);
    }
    out
}

fn write_markdown_row(out: &mut String, row: &[String], col_count: usize) {
    out.push('|');
    for col in 0..col_count {
        out.push(' ');
        if let Some(cell) = row.get(col) {
            write_escaped_md_cell(out, cell);
        }
        out.push_str(" |");
    }
}

fn write_escaped_md_cell(out: &mut String, cell: &str) {
    let mut prev_space = false;
    let trimmed = cell.trim();
    for ch in trimmed.chars() {
        match ch {
            '|' => {
                out.push_str("\\|");
                prev_space = false;
            }
            '\r' | '\n' | '\t' => {
                if !prev_space {
                    out.push(' ');
                    prev_space = true;
                }
            }
            c => {
                out.push(c);
                prev_space = c == ' ';
            }
        }
    }
}

/// Renders one [`Table`] as plain text with `\t`-separated cells so empty
/// cells remain distinguishable from adjacent populated values.
pub(crate) fn render_table_text(table: &Table, caption: TableCaption) -> String {
    let mut lines = Vec::with_capacity(
        table.header_rows.len()
            + table.body_rows.len()
            + usize::from(caption == TableCaption::Include && table.caption.is_some()),
    );
    if caption == TableCaption::Include
        && let Some(raw_caption) = &table.caption
    {
        let clean = collapsed(raw_caption);
        if !clean.is_empty() {
            lines.push(clean);
        }
    }
    for row in table.header_rows.iter().chain(&table.body_rows) {
        let formatted: Vec<String> = row
            .iter()
            .map(|cell| cell.replace(['\r', '\n', '\t'], " ").trim().to_owned())
            .collect();
        lines.push(formatted.join("\t"));
    }
    lines.join("\n")
}

/// Extracted content produced by dispatching one admitted archive member or
/// email attachment through Goodfetch's offline document parsers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DispatchedContent {
    /// Resolved MIME type essence of the nested document.
    pub(crate) content_type: String,
    /// Extracted plain text from the nested document.
    pub(crate) text: String,
    /// Extracted Markdown from the nested document.
    pub(crate) markdown: String,
    /// Extracted structured tables from the nested document.
    pub(crate) tables: Vec<Table>,
    /// Explicit omissions reported while parsing the nested document.
    pub(crate) omissions: Vec<DocumentOmission>,
}

/// Outcome of dispatching one archive member or email attachment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NestedDispatchOutcome {
    /// Member or attachment was already refused during container extraction.
    Refused,
    /// Extracted payload was parsed cleanly by a built-in document parser.
    Parsed(DispatchedContent),
    /// Extracted payload had no built-in converter or failed per-member parsing
    /// without violating container safety/expansion budgets.
    Skipped {
        /// Diagnostic reason recorded as an explicit omission.
        detail: String,
    },
}

/// Collects structured tables across dispatched nested outcomes in order.
pub(crate) fn collect_nested_tables(outcomes: &[NestedDispatchOutcome]) -> Vec<Table> {
    outcomes
        .iter()
        .filter_map(|outcome| match outcome {
            NestedDispatchOutcome::Parsed(content) => Some(content.tables.as_slice()),
            NestedDispatchOutcome::Refused | NestedDispatchOutcome::Skipped { .. } => None,
        })
        .flatten()
        .cloned()
        .collect()
}

/// Appends nested document omissions and skipped-member diagnostics with parent
/// provenance onto `omissions`.
pub(crate) fn append_nested_omissions<'a>(
    omissions: &mut Vec<DocumentOmission>,
    items: impl Iterator<Item = (usize, &'a str, &'a NestedDispatchOutcome)>,
) {
    for (position, origin, outcome) in items {
        let pos = Some(u32::try_from(position).unwrap_or(u32::MAX));
        match outcome {
            NestedDispatchOutcome::Refused => {}
            NestedDispatchOutcome::Parsed(content) => {
                for nested in &content.omissions {
                    let detail = match &nested.detail {
                        Some(d) => format!("{origin}: {d}"),
                        None => origin.to_owned(),
                    };
                    omissions.push(DocumentOmission {
                        page: pos,
                        reason: nested.reason,
                        detail: Some(detail),
                    });
                }
            }
            NestedDispatchOutcome::Skipped { detail } => {
                omissions.push(DocumentOmission {
                    page: pos,
                    reason: DocumentOmissionReason::UnreadablePage,
                    detail: Some(format!("{origin}: {detail}")),
                });
            }
        }
    }
}

/// Returns whether any dispatched nested outcome produced non-empty text.
pub(crate) fn any_nested_text(outcomes: &[NestedDispatchOutcome]) -> bool {
    outcomes.iter().any(|outcome| match outcome {
        NestedDispatchOutcome::Parsed(content) => !content.text.trim().is_empty(),
        NestedDispatchOutcome::Refused | NestedDispatchOutcome::Skipped { .. } => false,
    })
}

/// Declared `document.convert` and `page.formats` capabilities for one
/// non-HTML document family or confined process Extractor Plugin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "four orthogonal format-capability flags shared across all non-HTML families and Plugins"
)]
pub(crate) struct FamilyFormatPolicy {
    /// Human-readable family label used in actionable fix messages.
    pub(crate) family: &'static str,
    /// Whether structured `tables` are supported.
    pub(crate) tables: bool,
    /// Whether `per_page_markdown` is supported.
    pub(crate) per_page_markdown: bool,
    /// Whether positioned reading-order `layout` blocks are supported.
    pub(crate) layout: bool,
    /// Whether `passages`, citation `resolve`, and `selection` are supported.
    pub(crate) passages: bool,
}

impl FamilyFormatPolicy {
    fn supported_list(self, include_passages: bool) -> String {
        let mut names = vec!["`markdown`", "`text`"];
        if self.tables {
            names.push("`tables`");
        }
        if self.per_page_markdown {
            names.push("`per_page_markdown`");
        }
        if self.layout {
            names.push("`layout`");
        }
        names.push("`metadata`");
        if include_passages && self.passages {
            names.push("`passages`");
        }
        match names.as_slice() {
            [only] => (*only).to_owned(),
            [init @ .., last] => format!("{}, and {last}", init.join(", ")),
            [] => String::new(),
        }
    }
}

pub(crate) const PDF_FORMAT_POLICY: FamilyFormatPolicy = FamilyFormatPolicy {
    family: "PDF",
    tables: false,
    per_page_markdown: true,
    layout: true,
    passages: true,
};

pub(crate) const WORD_FORMAT_POLICY: FamilyFormatPolicy = FamilyFormatPolicy {
    family: "Word-processing",
    tables: true,
    per_page_markdown: false,
    layout: false,
    passages: false,
};

pub(crate) const SPREADSHEET_FORMAT_POLICY: FamilyFormatPolicy = FamilyFormatPolicy {
    family: "Workbooks and presentations",
    tables: true,
    per_page_markdown: true,
    layout: false,
    passages: false,
};

pub(crate) const EBOOK_FORMAT_POLICY: FamilyFormatPolicy = FamilyFormatPolicy {
    family: "E-book",
    tables: false,
    per_page_markdown: true,
    layout: false,
    passages: false,
};

pub(crate) const FEED_FORMAT_POLICY: FamilyFormatPolicy = FamilyFormatPolicy {
    family: "CSV and XML feed",
    tables: true,
    per_page_markdown: false,
    layout: false,
    passages: false,
};

pub(crate) const ARCHIVE_FORMAT_POLICY: FamilyFormatPolicy = FamilyFormatPolicy {
    family: "Archive",
    tables: true,
    per_page_markdown: false,
    layout: false,
    passages: false,
};

pub(crate) const MAIL_FORMAT_POLICY: FamilyFormatPolicy = FamilyFormatPolicy {
    family: "Email",
    tables: true,
    per_page_markdown: false,
    layout: false,
    passages: false,
};

pub(crate) const SOURCE_FORMAT_POLICY: FamilyFormatPolicy = FamilyFormatPolicy {
    family: "Source and Markdown",
    tables: false,
    per_page_markdown: false,
    layout: false,
    passages: false,
};

pub(crate) const PLUGIN_FORMAT_POLICY: FamilyFormatPolicy = FamilyFormatPolicy {
    family: "Extractor Plugin",
    tables: false,
    per_page_markdown: false,
    layout: false,
    passages: false,
};

/// Optional passage extraction and citation resolution outputs attached to
/// [`PageFormats`] for passage-capable families (PDF).
#[derive(Default)]
pub(crate) struct PagePassageProjection {
    pub(crate) passages: Option<Passages>,
    pub(crate) resolved: Option<ResolvedPassage>,
}

/// Extracted document fields projected into [`ConvertResult`] or [`PageFormats`].
pub(crate) struct DocumentOutput<'a> {
    /// Canonical MIME type essence.
    pub(crate) content_type: &'a str,
    /// Canonical WHATWG encoding name when decoded from text bytes.
    pub(crate) encoding: Option<String>,
    /// ADR 0119 encoding origin when decoded from text bytes.
    pub(crate) encoding_source: Option<ConvertEncodingSource>,
    /// Combined Markdown rendering.
    pub(crate) markdown: &'a str,
    /// Combined plain-text rendering.
    pub(crate) text: &'a str,
    /// Extracted structured tables when supported by the family.
    pub(crate) tables: Option<&'a [Table]>,
    /// Overall selectable-text status (`None` only for HTML/XHTML Extractor Plugins).
    pub(crate) text_status: Option<DocumentTextStatus>,
    /// Explicit omissions recorded during parsing.
    pub(crate) omissions: &'a [DocumentOmission],
}

/// Resolves the effective `document.convert` formats: explicit non-empty
/// formats win, non-empty CSS `fields` keeps empty formats, otherwise defaults
/// to `markdown: true`.
pub(crate) fn effective_convert_formats(
    requested: Option<ConvertFormats>,
    fields: &BTreeMap<String, String>,
) -> ConvertFormats {
    match requested {
        Some(formats) if !formats.is_empty() => formats,
        _ if !fields.is_empty() => ConvertFormats::default(),
        _ => ConvertFormats {
            markdown: Some(true),
            ..ConvertFormats::default()
        },
    }
}

/// Validates requested `document.convert` formats and CSS `fields` against
/// `policy` BEFORE parsing or Plugin launch so incompatible requests fail
/// immediately.
pub(crate) fn validate_family_convert_formats(
    content_type: &str,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
    policy: &FamilyFormatPolicy,
) -> Result<(), ConvertError> {
    if formats.ocr == Some(true) {
        return Err(ocr_unavailable(content_type, policy.family));
    }
    if formats.html.is_some()
        || !fields.is_empty()
        || formats.links == Some(true)
        || formats.images == Some(true)
        || formats.contacts == Some(true)
        || (!policy.tables && formats.tables == Some(true))
        || (!policy.per_page_markdown && formats.per_page_markdown == Some(true))
        || (!policy.layout && formats.layout == Some(true))
    {
        return Err(ConvertError::Unsupported {
            content_type: Some(content_type.to_owned()),
            reason: ConvertUnsupportedReason::IncompatibleFormats,
            fix: format!(
                "{} conversion supports {}; omit unsupported HTML, CSS `fields`, or paginated/layout formats.",
                policy.family,
                policy.supported_list(false)
            ),
        });
    }
    Ok(())
}

/// Validates requested `page.formats` options, `resolve`, and `selection`
/// against `policy` BEFORE parsing or Plugin launch.
pub(crate) fn validate_family_page_formats(
    content_type: &str,
    request: &FormatsRequest,
    resolve: Option<&PassageRef>,
    selection: Option<&PassageSelection>,
    policy: &FamilyFormatPolicy,
) -> Result<(), ConvertError> {
    if request.ocr.is_some() {
        return Err(ocr_unavailable(content_type, policy.family));
    }
    if request.tables.is_some_and(TablesFormat::expand_grid) {
        return Err(ConvertError::Unsupported {
            content_type: Some(content_type.to_owned()),
            reason: ConvertUnsupportedReason::IncompatibleFormats,
            fix: format!(
                "Expanded table grids (`tables.expand_grid`) apply only to HTML documents; omit `expand_grid` when reading {} with `page.formats`.",
                policy.family
            ),
        });
    }
    if request.html.is_some()
        || request.links.is_some()
        || request.images.is_some()
        || request.media.is_some()
        || request.contacts.is_some()
        || (!policy.tables && request.tables.is_some())
        || (!policy.per_page_markdown && request.per_page_markdown.is_some())
        || (!policy.layout && request.layout.is_some())
        || (!policy.passages
            && (request.passages.is_some() || resolve.is_some() || selection.is_some()))
    {
        return Err(ConvertError::Unsupported {
            content_type: Some(content_type.to_owned()),
            reason: ConvertUnsupportedReason::IncompatibleFormats,
            fix: format!(
                "{} `page.formats` supports {}; omit unsupported HTML, passage, or paginated/layout formats.",
                policy.family,
                policy.supported_list(true)
            ),
        });
    }
    Ok(())
}

/// Projects extracted document data into a [`ConvertResult`].
pub(crate) fn project_convert_result(
    output: DocumentOutput<'_>,
    formats: ConvertFormats,
    base_url: Option<String>,
    raw_bytes_length: u64,
    metadata: impl FnOnce() -> Metadata,
    pages: impl FnOnce(bool, bool) -> Option<Vec<DocumentPage>>,
) -> ConvertResult {
    ConvertResult {
        content_type: output.content_type.to_owned(),
        encoding: output.encoding,
        encoding_source: output.encoding_source,
        base_url,
        main_content: None,
        markdown: (formats.markdown == Some(true)).then(|| output.markdown.to_owned()),
        text: (formats.text == Some(true)).then(|| output.text.to_owned()),
        html: None,
        links: None,
        images: None,
        tables: (formats.tables == Some(true))
            .then(|| output.tables.map(<[Table]>::to_vec))
            .flatten(),
        metadata: (formats.metadata == Some(true)).then(metadata),
        contacts: None,
        fields: Map::new(),
        text_status: output.text_status,
        pages: pages(
            formats.per_page_markdown == Some(true),
            formats.layout == Some(true),
        ),
        omissions: output.omissions.to_vec(),
        raw_bytes_length,
    }
}

/// Projects extracted document data into a [`PageFormats`] answer, applying
/// [`number_markdown_links`] uniformly whenever `request.markdown` enables
/// `numbered_links: true` and skipping it completely otherwise.
pub(crate) fn project_page_formats(
    output: &DocumentOutput<'_>,
    request: &FormatsRequest,
    url: &str,
    passages: PagePassageProjection,
    metadata: impl FnOnce() -> Metadata,
    pages: impl FnOnce(bool, bool) -> Option<Vec<DocumentPage>>,
) -> PageFormats {
    let markdown = request.markdown.map(|format| {
        if format.numbered_links() {
            number_markdown_links(output.markdown)
        } else {
            output.markdown.to_owned()
        }
    });
    PageFormats {
        url: url.to_owned(),
        base_url: url.to_owned(),
        main_content: None,
        markdown,
        html: None,
        text: request.text.map(|_| output.text.to_owned()),
        links: None,
        images: None,
        media: None,
        tables: request
            .tables
            .and_then(|_| output.tables.map(<[Table]>::to_vec)),
        metadata: request.metadata.map(|_| metadata()),
        contacts: None,
        passages: passages.passages,
        resolved: passages.resolved,
        text_status: output.text_status,
        pages: pages(
            request.per_page_markdown.is_some(),
            request.layout.is_some(),
        ),
        omissions: (!output.omissions.is_empty()).then(|| output.omissions.to_vec()),
    }
}

/// Projection interface implemented by dispatched containers (`archive`, `mail`).
pub(crate) trait DispatchedContainer {
    fn content_type(&self) -> &'static str;
    fn policy(&self) -> &'static FamilyFormatPolicy;
    fn text_status(&self) -> DocumentTextStatus;
    fn render_markdown(&self) -> String;
    fn render_text(&self) -> String;
    fn tables(&self) -> Vec<Table>;
    fn omissions(&self) -> Vec<DocumentOmission>;
    fn metadata(&self) -> Metadata;
}

/// Projects a dispatched container (`archive` or `mail`) into [`ConvertResult`].
pub(crate) fn project_dispatched_convert(
    parsed: &impl DispatchedContainer,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
    base_url: Option<String>,
    raw_bytes_length: u64,
) -> Result<ConvertResult, ConvertError> {
    let content_type = parsed.content_type();
    validate_family_convert_formats(content_type, formats, fields, parsed.policy())?;
    let md = (formats.markdown == Some(true)).then(|| parsed.render_markdown());
    let txt = (formats.text == Some(true)).then(|| parsed.render_text());
    let tbls = (formats.tables == Some(true)).then(|| parsed.tables());
    let omissions = parsed.omissions();
    Ok(project_convert_result(
        DocumentOutput {
            content_type,
            encoding: None,
            encoding_source: None,
            markdown: md.as_deref().unwrap_or(""),
            text: txt.as_deref().unwrap_or(""),
            tables: tbls.as_deref(),
            text_status: Some(parsed.text_status()),
            omissions: &omissions,
        },
        formats,
        base_url,
        raw_bytes_length,
        || parsed.metadata(),
        |_, _| None,
    ))
}

/// Projects a dispatched container (`archive` or `mail`) into [`PageFormats`].
pub(crate) fn project_dispatched_page(
    parsed: &impl DispatchedContainer,
    request: &FormatsRequest,
    resolve: Option<&PassageRef>,
    selection: Option<&PassageSelection>,
    url: &str,
) -> Result<PageFormats, ConvertError> {
    let content_type = parsed.content_type();
    validate_family_page_formats(content_type, request, resolve, selection, parsed.policy())?;
    let md = request.markdown.map(|_| parsed.render_markdown());
    let txt = request.text.map(|_| parsed.render_text());
    let tbls = request.tables.map(|_| parsed.tables());
    let omissions = parsed.omissions();
    Ok(project_page_formats(
        &DocumentOutput {
            content_type,
            encoding: None,
            encoding_source: None,
            markdown: md.as_deref().unwrap_or(""),
            text: txt.as_deref().unwrap_or(""),
            tables: tbls.as_deref(),
            text_status: Some(parsed.text_status()),
            omissions: &omissions,
        },
        request,
        url,
        PagePassageProjection::default(),
        || parsed.metadata(),
        |_, _| None,
    ))
}

/// Validates HTML `page.formats` options (`ocr`, `per_page_markdown`,
/// `layout`) that apply only to non-HTML or paginated documents.
///
/// Preserves `content_type: None` for
/// [`ConvertUnsupportedReason::OcrAssetsUnavailable`] and
/// `content_type: Some("text/html")` for
/// [`ConvertUnsupportedReason::IncompatibleFormats`].
///
/// # Errors
///
/// Returns [`ConvertError::Unsupported`] when `ocr`, `per_page_markdown`, or
/// `layout` is requested on an HTML page.
pub fn validate_html_page_formats(request: &FormatsRequest) -> Result<(), ConvertError> {
    if request.ocr.is_some() {
        return Err(ConvertError::Unsupported {
            content_type: None,
            reason: ConvertUnsupportedReason::OcrAssetsUnavailable,
            fix: "Local OCR is not available in this build; omit `ocr` or use a document with selectable text.".to_owned(),
        });
    }
    if request.per_page_markdown.is_some() || request.layout.is_some() {
        return Err(ConvertError::Unsupported {
            content_type: Some("text/html".to_owned()),
            reason: ConvertUnsupportedReason::IncompatibleFormats,
            fix: "`per_page_markdown` and `layout` apply only to paginated documents (such as PDF); use `markdown` or `text` for HTML.".to_owned(),
        });
    }
    Ok(())
}

/// Validates `document.convert` formats and CSS `fields` for a confined
/// process Extractor Plugin BEFORE launching any Plugin process.
///
/// Permits `markdown`, `text`, and `metadata` only; refuses `ocr` with
/// [`ConvertUnsupportedReason::OcrAssetsUnavailable`] and HTML-only/paginated
/// formats or `fields` with [`ConvertUnsupportedReason::IncompatibleFormats`].
///
/// # Errors
///
/// Returns [`ConvertError::Unsupported`] when `ocr`, CSS `fields`, or
/// incompatible formats are requested.
pub fn validate_plugin_convert_formats(
    content_type: &str,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
) -> Result<(), ConvertError> {
    validate_family_convert_formats(content_type, formats, fields, &PLUGIN_FORMAT_POLICY)
}

/// Validates `base_url`, resolves effective default formats (`markdown: true`
/// when `formats` and `fields` are both empty), and validates format
/// compatibility for offline `document.convert` via an Extractor Plugin BEFORE
/// launching any Plugin process.
///
/// # Errors
///
/// Returns [`ConvertError::Unsupported`] with
/// [`ConvertUnsupportedReason::InvalidBaseUrl`] for an invalid `base_url`,
/// [`ConvertUnsupportedReason::OcrAssetsUnavailable`] when `ocr` is enabled, or
/// [`ConvertUnsupportedReason::IncompatibleFormats`] for unsupported formats or
/// CSS `fields`.
pub fn validate_plugin_convert_request(
    content_type: &str,
    base_url: Option<&str>,
    formats: Option<ConvertFormats>,
    fields: &BTreeMap<String, String>,
) -> Result<(Option<String>, ConvertFormats), ConvertError> {
    let parsed_base_url = match base_url {
        Some(raw) => {
            let parsed = Url::parse(raw).map_err(|err| ConvertError::Unsupported {
                content_type: Some(content_type.to_owned()),
                reason: ConvertUnsupportedReason::InvalidBaseUrl,
                fix: format!(
                    "`{raw}` is not a valid absolute URL ({err}); pass an absolute URL such as `https://example.com/page` or omit `base_url`."
                ),
            })?;
            Some(String::from(parsed))
        }
        None => None,
    };
    let effective = effective_convert_formats(formats, fields);
    validate_plugin_convert_formats(content_type, effective, fields)?;
    Ok((parsed_base_url, effective))
}

/// Validates `page.formats` options, `resolve`, and `selection` for a confined
/// process Extractor Plugin BEFORE launching any Plugin process.
///
/// # Errors
///
/// Returns [`ConvertError::Unsupported`] when `ocr` or incompatible formats,
/// `passages`, `resolve`, or `selection` are requested.
pub fn validate_plugin_page_formats(
    content_type: &str,
    request: &FormatsRequest,
    resolve: Option<&PassageRef>,
    selection: Option<&PassageSelection>,
) -> Result<(), ConvertError> {
    validate_family_page_formats(
        content_type,
        request,
        resolve,
        selection,
        &PLUGIN_FORMAT_POLICY,
    )
}

/// Projects a confined process Extractor Plugin's [`ExtractContentResult`] into
/// a [`ConvertResult`].
///
/// Sets `text_status` to `None` only for HTML/XHTML (`text/html`,
/// `application/xhtml+xml`) and to `Some(Present | InsufficientText)` for every
/// non-HTML content type.
///
/// # Errors
///
/// Propagates [`ConvertError::Unsupported`] from
/// [`validate_plugin_convert_formats`].
pub fn plugin_convert_result(
    content_type: &str,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
    base_url: Option<String>,
    raw_bytes_length: u64,
    result: &ExtractContentResult,
) -> Result<ConvertResult, ConvertError> {
    validate_plugin_convert_formats(content_type, formats, fields)?;
    Ok(project_convert_result(
        DocumentOutput {
            content_type,
            encoding: None,
            encoding_source: None,
            markdown: &result.markdown,
            text: &result.text,
            tables: None,
            text_status: plugin_text_status(content_type, result),
            omissions: &[],
        },
        formats,
        base_url,
        raw_bytes_length,
        || plugin_metadata(result),
        |_, _| None,
    ))
}

/// Projects a confined process Extractor Plugin's [`ExtractContentResult`] into
/// a [`PageFormats`] answer, honoring `MarkdownFormat::numbered_links()`.
///
/// Sets `text_status` to `None` only for HTML/XHTML (`text/html`,
/// `application/xhtml+xml`) and to `Some(Present | InsufficientText)` for every
/// non-HTML content type.
///
/// # Errors
///
/// Propagates [`ConvertError::Unsupported`] from
/// [`validate_plugin_page_formats`].
pub fn plugin_page_formats(
    content_type: &str,
    request: &FormatsRequest,
    resolve: Option<&PassageRef>,
    selection: Option<&PassageSelection>,
    url: &str,
    result: &ExtractContentResult,
) -> Result<PageFormats, ConvertError> {
    validate_plugin_page_formats(content_type, request, resolve, selection)?;
    Ok(project_page_formats(
        &DocumentOutput {
            content_type,
            encoding: None,
            encoding_source: None,
            markdown: &result.markdown,
            text: &result.text,
            tables: None,
            text_status: plugin_text_status(content_type, result),
            omissions: &[],
        },
        request,
        url,
        PagePassageProjection::default(),
        || plugin_metadata(result),
        |_, _| None,
    ))
}

fn plugin_metadata(result: &ExtractContentResult) -> Metadata {
    Metadata {
        title: result.title.clone(),
        meta: result.metadata.clone(),
        ..Metadata::default()
    }
}

fn is_html_essence(content_type: &str) -> bool {
    let essence = content_type.split(';').next().unwrap_or("").trim();
    essence.eq_ignore_ascii_case("text/html")
        || essence.eq_ignore_ascii_case("application/xhtml+xml")
}

fn plugin_text_status(
    content_type: &str,
    result: &ExtractContentResult,
) -> Option<DocumentTextStatus> {
    if is_html_essence(content_type) {
        return None;
    }
    if result.text.trim().is_empty() && result.markdown.trim().is_empty() {
        Some(DocumentTextStatus::InsufficientText)
    } else {
        Some(DocumentTextStatus::Present)
    }
}

fn ocr_unavailable(content_type: &str, family: &str) -> ConvertError {
    ConvertError::Unsupported {
        content_type: Some(content_type.to_owned()),
        reason: ConvertUnsupportedReason::OcrAssetsUnavailable,
        fix: format!("Local OCR is not available in this build; omit `ocr` for {family}."),
    }
}
