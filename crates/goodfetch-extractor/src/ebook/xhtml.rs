//! Bounded single-pass `quick-xml` XHTML chapter extractor for EPUB 2 & 3
//! (spec #4755, #4859; zero `Row::PageParses` HTML parses).

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

use super::EbookHeading;
use super::xhtml_text::{
    attr_value, collapse_inline_whitespace, decode_xml_entities, escape_md_destination,
    extract_code_lang, local_tag_name, min_backtick_fence_len, normalize_block_output,
    normalize_line_endings, resolve_named_or_char_ref, sanitize_chapter_href,
};
use crate::bounded_io::{limit_exceeded_error, unreadable_document_error};
use crate::convert_error::ConvertError;
use crate::whitespace;

/// Maximum XML element nesting depth allowed while walking an XHTML chapter.
const MAX_XML_DEPTH: usize = 256;

/// Extracted structured content from one EPUB XHTML chapter.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ExtractedChapter {
    /// Headings in document order.
    pub headings: Vec<EbookHeading>,
    /// Plain text representation preserving code block indentation.
    pub text: String,
    /// Markdown representation with headings, lists, links, and fenced code.
    pub markdown: String,
    /// `<title>` text from `<head>` when present.
    pub head_title: Option<String>,
}

#[derive(Clone, Debug)]
enum ListKind {
    Unordered,
    Ordered(usize),
}

#[derive(Clone, Debug)]
struct LinkState {
    href: Option<String>,
    text_start: usize,
    md_start: usize,
}

#[derive(Default)]
struct ChapterWalker {
    headings: Vec<EbookHeading>,
    text: String,
    markdown: String,
    head_title: Option<String>,
    title_buf: String,
    in_title: bool,
    skip_depth: usize,
    xml_depth: usize,
    pre_depth: usize,
    inline_code_depth: usize,
    blockquote_depth: usize,
    heading_level: Option<u8>,
    heading_buf: String,
    pre_buf: String,
    pre_lang: Option<String>,
    list_stack: Vec<ListKind>,
    link_stack: Vec<LinkState>,
    table_row_cells: Vec<String>,
    table_header_row: bool,
    table_rows: Vec<(bool, Vec<String>)>,
    in_table_cell: bool,
    cell_buf: String,
    max_output_bytes: usize,
}

/// Parses one decoded EPUB XHTML/XML chapter in a single `O(N)` pass using
/// `quick-xml`, enforcing `max_output_bytes` and neutralizing active content
/// and dangerous link schemes.
pub(super) fn extract_xhtml_chapter(
    xml: &str,
    max_output_bytes: usize,
) -> Result<ExtractedChapter, ConvertError> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    reader.config_mut().check_end_names = false;
    reader.config_mut().expand_empty_elements = false;

    let mut walker = ChapterWalker {
        max_output_bytes,
        ..ChapterWalker::default()
    };

    loop {
        let event = reader.read_event().map_err(|err| {
            unreadable_document_error(format!("malformed EPUB chapter XML: {err}"))
        })?;
        match event {
            Event::Start(start) => walker.on_start(&start, false)?,
            Event::Empty(start) => walker.on_start(&start, true)?,
            Event::End(end) => {
                let name = local_tag_name(end.name().as_ref());
                walker.on_end(&name)?;
            }
            Event::Text(text) => {
                let decoded = text.decode().map_err(|err| {
                    unreadable_document_error(format!("invalid UTF-8 in EPUB chapter: {err}"))
                })?;
                let unescaped = decode_xml_entities(&decoded);
                walker.on_text(&unescaped)?;
            }
            Event::CData(cdata) => {
                let raw = std::str::from_utf8(cdata.as_ref()).map_err(|err| {
                    unreadable_document_error(format!("invalid UTF-8 CDATA in EPUB chapter: {err}"))
                })?;
                walker.on_text(raw)?;
            }
            Event::GeneralRef(entity) => {
                let name = entity.decode().map_err(|err| {
                    unreadable_document_error(format!("invalid XML entity in EPUB chapter: {err}"))
                })?;
                if let Some(resolved) = resolve_named_or_char_ref(&name) {
                    walker.on_text(&resolved)?;
                }
            }
            Event::DocType(dt) => {
                let raw = std::str::from_utf8(dt.as_ref()).unwrap_or("");
                if !raw.trim().eq_ignore_ascii_case("html") {
                    return Err(unreadable_document_error(
                        "EPUB chapter contains a disallowed XML DOCTYPE declaration".to_owned(),
                    ));
                }
            }
            Event::Eof => break,
            Event::Comment(_) | Event::Decl(_) | Event::PI(_) => {}
        }
        walker.check_budget()?;
    }

    walker.flush_pending_table();
    let text = normalize_block_output(&walker.text);
    let markdown = normalize_block_output(&walker.markdown);

    Ok(ExtractedChapter {
        headings: walker.headings,
        text,
        markdown,
        head_title: walker.head_title,
    })
}

impl ChapterWalker {
    fn check_budget(&self) -> Result<(), ConvertError> {
        let total = self
            .text
            .len()
            .saturating_add(self.markdown.len())
            .saturating_add(self.pre_buf.len())
            .saturating_add(self.heading_buf.len())
            .saturating_add(self.cell_buf.len());
        if total > self.max_output_bytes {
            return Err(limit_exceeded_error(format!(
                "EPUB chapter output ({total} bytes) exceeded output limit ({} bytes)",
                self.max_output_bytes
            )));
        }
        Ok(())
    }

    fn on_start(&mut self, start: &BytesStart<'_>, is_empty: bool) -> Result<(), ConvertError> {
        let tag = local_tag_name(start.name().as_ref());
        let is_empty = is_empty || is_html_void_element(&tag);

        if !is_empty {
            self.xml_depth = self.xml_depth.saturating_add(1);
            if self.xml_depth > MAX_XML_DEPTH {
                return Err(limit_exceeded_error(format!(
                    "EPUB chapter XML nesting depth exceeded {MAX_XML_DEPTH}"
                )));
            }
        }

        if self.skip_depth > 0 {
            if tag == "title" && self.skip_depth == 1 && !is_empty && self.head_title.is_none() {
                self.in_title = true;
                self.title_buf.clear();
            }
            if !is_empty {
                self.skip_depth += 1;
            }
            return Ok(());
        }

        if matches!(
            tag.as_str(),
            "head" | "script" | "style" | "noscript" | "template" | "iframe" | "object" | "embed"
        ) {
            if !is_empty {
                self.skip_depth = 1;
            }
            return Ok(());
        }

        match tag.as_str() {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "p" | "div" | "section" | "article"
            | "header" | "footer" | "aside" | "main" | "br" | "hr" | "blockquote" | "ul" | "ol"
            | "li" | "table" | "tr" | "th" | "td" => {
                self.on_start_block(&tag, is_empty);
            }
            _ => self.on_start_inline(&tag, start, is_empty),
        }
        Ok(())
    }

    fn on_start_block(&mut self, tag: &str, is_empty: bool) {
        match tag {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                if !is_empty {
                    let level = tag.as_bytes()[1].saturating_sub(b'0');
                    self.heading_level = Some(level);
                    self.heading_buf.clear();
                }
            }
            "p" | "div" | "section" | "article" | "header" | "footer" | "aside" | "main" => {
                self.push_block_break();
            }
            "br" => {
                if self.pre_depth > 0 {
                    self.pre_buf.push('\n');
                } else if self.heading_level.is_some() {
                    self.heading_buf.push(' ');
                } else if self.in_table_cell {
                    self.cell_buf.push(' ');
                } else {
                    self.text.push('\n');
                    self.markdown.push('\n');
                }
            }
            "hr" => {
                self.push_block_break();
                self.markdown.push_str("---\n\n");
            }
            "blockquote" => {
                self.push_block_break();
                if !is_empty {
                    self.blockquote_depth += 1;
                }
            }
            "ul" => {
                self.push_block_break();
                if !is_empty {
                    self.list_stack.push(ListKind::Unordered);
                }
            }
            "ol" => {
                self.push_block_break();
                if !is_empty {
                    self.list_stack.push(ListKind::Ordered(1));
                }
            }
            "li" => self.start_list_item(),
            "table" => {
                self.push_block_break();
                self.table_rows.clear();
            }
            "tr" => {
                self.table_row_cells.clear();
                self.table_header_row = false;
            }
            "th" | "td" => {
                if tag == "th" {
                    self.table_header_row = true;
                }
                if !is_empty {
                    self.in_table_cell = true;
                    self.cell_buf.clear();
                }
            }
            _ => {}
        }
    }

    fn on_start_inline(&mut self, tag: &str, start: &BytesStart<'_>, is_empty: bool) {
        match tag {
            "pre" => {
                self.push_block_break();
                if !is_empty {
                    if self.pre_depth == 0 {
                        self.pre_buf.clear();
                        self.pre_lang = extract_code_lang(start);
                    }
                    self.pre_depth += 1;
                }
            }
            "code" => {
                if self.pre_depth > 0 {
                    if self.pre_lang.is_none() {
                        self.pre_lang = extract_code_lang(start);
                    }
                } else if !is_empty {
                    self.inline_code_depth += 1;
                    self.push_inline_md("`");
                }
            }
            "strong" | "b" if self.pre_depth == 0 && !is_empty => self.push_inline_md("**"),
            "em" | "i" if self.pre_depth == 0 && !is_empty => self.push_inline_md("*"),
            "a" if self.pre_depth == 0 && !is_empty => {
                let raw_href = attr_value(start, "href");
                let safe_href = raw_href.and_then(|h| sanitize_chapter_href(&h));
                self.link_stack.push(LinkState {
                    href: safe_href,
                    text_start: self.text.len(),
                    md_start: self.markdown.len(),
                });
            }
            "img" if self.pre_depth == 0 => {
                let alt = attr_value(start, "alt")
                    .map(|a| whitespace::collapsed(&a))
                    .unwrap_or_default();
                if !alt.is_empty() {
                    self.push_inline_text_and_md(&alt);
                }
            }
            _ => {}
        }
    }

    fn on_end(&mut self, tag: &str) -> Result<(), ConvertError> {
        if is_html_void_element(tag) {
            return Ok(());
        }
        self.xml_depth = self.xml_depth.saturating_sub(1);

        if self.skip_depth > 0 {
            if tag == "title" && self.in_title {
                let collapsed = whitespace::collapsed(&self.title_buf);
                if !collapsed.is_empty() {
                    self.head_title = Some(collapsed);
                }
                self.in_title = false;
                self.title_buf.clear();
            }
            self.skip_depth = self.skip_depth.saturating_sub(1);
            return Ok(());
        }

        match tag {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => self.finish_heading(),
            "p" | "div" | "section" | "article" | "header" | "footer" | "aside" | "main" => {
                self.push_block_break();
            }
            "blockquote" => {
                self.blockquote_depth = self.blockquote_depth.saturating_sub(1);
                self.push_block_break();
            }
            "ul" | "ol" => {
                self.list_stack.pop();
                self.push_block_break();
            }
            "li" => {
                if !self.text.ends_with('\n') {
                    self.text.push('\n');
                }
                if !self.markdown.ends_with('\n') {
                    self.markdown.push('\n');
                }
            }
            "pre" => {
                if self.pre_depth > 0 {
                    self.pre_depth -= 1;
                    if self.pre_depth == 0 {
                        self.flush_pre_block();
                    }
                }
            }
            "code" if self.pre_depth == 0 && self.inline_code_depth > 0 => {
                self.inline_code_depth -= 1;
                self.push_inline_md("`");
            }
            "strong" | "b" if self.pre_depth == 0 => self.push_inline_md("**"),
            "em" | "i" if self.pre_depth == 0 => self.push_inline_md("*"),
            "a" if self.pre_depth == 0 => self.finish_link(),
            "th" | "td" => {
                if self.in_table_cell {
                    self.in_table_cell = false;
                    let cell = whitespace::collapsed(&self.cell_buf);
                    self.cell_buf.clear();
                    self.table_row_cells.push(cell);
                }
            }
            "tr" => {
                if !self.table_row_cells.is_empty() {
                    let row = std::mem::take(&mut self.table_row_cells);
                    self.table_rows.push((self.table_header_row, row));
                    self.table_header_row = false;
                }
            }
            "table" => self.flush_pending_table(),
            _ => {}
        }
        self.check_budget()
    }

    fn finish_heading(&mut self) {
        let Some(level) = self.heading_level.take() else {
            return;
        };
        let heading_text = whitespace::collapsed(&self.heading_buf);
        self.heading_buf.clear();
        if heading_text.is_empty() {
            return;
        }
        self.push_block_break();
        self.headings.push(EbookHeading {
            level,
            text: heading_text.clone(),
        });
        for _ in 0..level {
            self.markdown.push('#');
        }
        self.markdown.push(' ');
        self.markdown.push_str(&heading_text);
        self.markdown.push_str("\n\n");
        self.text.push_str(&heading_text);
        self.text.push_str("\n\n");
    }

    fn finish_link(&mut self) {
        if let Some(link) = self.link_stack.pop()
            && let Some(href) = link.href
            && link.md_start <= self.markdown.len()
            && link.text_start <= self.text.len()
        {
            let label = self.markdown[link.md_start..].trim().to_owned();
            if !label.is_empty() && !self.in_table_cell && self.heading_level.is_none() {
                self.markdown.truncate(link.md_start);
                self.markdown.push('[');
                self.markdown.push_str(&label);
                self.markdown.push_str("](");
                self.markdown.push_str(&escape_md_destination(&href));
                self.markdown.push(')');
            }
        }
    }

    fn on_text(&mut self, text: &str) -> Result<(), ConvertError> {
        if self.in_title {
            self.title_buf.push_str(text);
            return Ok(());
        }
        if self.skip_depth > 0 {
            return Ok(());
        }
        if self.pre_depth > 0 {
            self.pre_buf.push_str(text);
            return self.check_budget();
        }
        if self.heading_level.is_some() {
            self.heading_buf.push_str(text);
            return self.check_budget();
        }
        if self.in_table_cell {
            self.cell_buf.push_str(text);
            return self.check_budget();
        }

        let normalized = collapse_inline_whitespace(text);
        if normalized.is_empty() {
            return Ok(());
        }

        if normalized == " " && (self.text.is_empty() || self.text.ends_with([' ', '\n'])) {
            return Ok(());
        }

        if self.blockquote_depth > 0 && (self.markdown.is_empty() || self.markdown.ends_with('\n'))
        {
            for _ in 0..self.blockquote_depth {
                self.markdown.push_str("> ");
            }
        }

        self.push_inline_text_and_md(&normalized);
        self.check_budget()
    }

    fn push_inline_md(&mut self, s: &str) {
        if self.heading_level.is_none() && !self.in_table_cell && self.pre_depth == 0 {
            self.markdown.push_str(s);
        }
    }

    fn push_inline_text_and_md(&mut self, s: &str) {
        let trimmed_start = if self.text.is_empty() || self.text.ends_with(['\n', ' ']) {
            s.trim_start_matches(' ')
        } else {
            s
        };
        if trimmed_start.is_empty() {
            return;
        }
        self.text.push_str(trimmed_start);
        self.markdown.push_str(trimmed_start);
    }

    fn push_block_break(&mut self) {
        if !self.text.is_empty() && !self.text.ends_with("\n\n") {
            if self.text.ends_with('\n') {
                self.text.push('\n');
            } else {
                self.text.push_str("\n\n");
            }
        }
        if !self.markdown.is_empty() && !self.markdown.ends_with("\n\n") {
            if self.markdown.ends_with('\n') {
                self.markdown.push('\n');
            } else {
                self.markdown.push_str("\n\n");
            }
        }
    }

    fn start_list_item(&mut self) {
        if !self.text.is_empty() && !self.text.ends_with('\n') {
            self.text.push('\n');
        }
        if !self.markdown.is_empty() && !self.markdown.ends_with('\n') {
            self.markdown.push('\n');
        }
        let indent_levels = self.list_stack.len().saturating_sub(1);
        for _ in 0..indent_levels {
            self.text.push_str("  ");
            self.markdown.push_str("  ");
        }
        if let Some(ListKind::Ordered(next)) = self.list_stack.last_mut() {
            let prefix = format!("{next}. ");
            *next = next.saturating_add(1);
            self.text.push_str(&prefix);
            self.markdown.push_str(&prefix);
        } else {
            self.text.push_str("- ");
            self.markdown.push_str("- ");
        }
    }

    fn flush_pre_block(&mut self) {
        let normalized = normalize_line_endings(&self.pre_buf);
        self.pre_buf.clear();
        let lang = self.pre_lang.take().unwrap_or_default();
        if normalized.is_empty() {
            return;
        }
        let fence_len = min_backtick_fence_len(&normalized);
        self.push_block_break();
        self.text.push_str(&normalized);
        if !normalized.ends_with('\n') {
            self.text.push('\n');
        }
        self.text.push('\n');

        for _ in 0..fence_len {
            self.markdown.push('`');
        }
        self.markdown.push_str(&lang);
        self.markdown.push('\n');
        self.markdown.push_str(&normalized);
        if !normalized.ends_with('\n') {
            self.markdown.push('\n');
        }
        for _ in 0..fence_len {
            self.markdown.push('`');
        }
        self.markdown.push_str("\n\n");
    }

    fn flush_pending_table(&mut self) {
        if self.table_rows.is_empty() {
            return;
        }
        let rows = std::mem::take(&mut self.table_rows);
        let col_count = rows.iter().map(|(_, r)| r.len()).max().unwrap_or(0);
        if col_count == 0 {
            return;
        }
        self.push_block_break();
        for (row_idx, (_, cells)) in rows.iter().enumerate() {
            for (c_idx, cell) in cells.iter().enumerate() {
                if c_idx > 0 {
                    self.text.push('\t');
                }
                self.text.push_str(cell);
            }
            self.text.push('\n');

            self.markdown.push('|');
            for c_idx in 0..col_count {
                let cell = cells.get(c_idx).map_or("", String::as_str);
                self.markdown.push(' ');
                self.markdown.push_str(&cell.replace('|', "\\|"));
                self.markdown.push_str(" |");
            }
            self.markdown.push('\n');
            if row_idx == 0 {
                self.markdown.push('|');
                for _ in 0..col_count {
                    self.markdown.push_str(" --- |");
                }
                self.markdown.push('\n');
            }
        }
        self.text.push('\n');
        self.markdown.push('\n');
    }
}

fn is_html_void_element(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}
