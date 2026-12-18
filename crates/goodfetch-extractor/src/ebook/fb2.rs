//! Bounded offline `FictionBook` 2 (`.fb2`, `application/x-fictionbook+xml`)
//! XML e-book parser (spec #4755, #4859; zero `Row::PageParses` HTML parses).

use std::collections::BTreeMap;

use goodfetch_protocol::convert::{DocumentPageStatus, DocumentTextStatus};
use goodfetch_protocol::page::Metadata;
use quick_xml::Reader;
use quick_xml::events::Event;

use super::path::preflight_xml_strict;
use super::xhtml_text::{decode_xml_entities, resolve_named_or_char_ref};
use super::{
    EbookFormat, EbookHeading, FB2_CONTENT_TYPE, MAX_EBOOK_OUTPUT_BYTES, ParsedEbook,
    ParsedEbookChapter,
};
use crate::bounded_io::{
    ExpansionBudget, ExpansionLimits, decode_text_bytes_for, limit_exceeded_error,
    unreadable_document_error,
};
use crate::convert_error::ConvertError;
use crate::whitespace;

const MAX_XML_DEPTH: usize = 128;

/// Parses a `FictionBook` 2 XML e-book bounded by `limits`.
pub(super) fn parse_fb2(
    bytes: &[u8],
    limits: ExpansionLimits,
) -> Result<ParsedEbook, ConvertError> {
    let mut budget = ExpansionBudget::new(limits, bytes.len());
    budget.reserve_bytes(bytes.len())?;
    preflight_xml_strict(bytes)?;

    let decoded = decode_text_bytes_for(bytes, FB2_CONTENT_TYPE, None, None)?;
    let mut reader = Reader::from_str(&decoded.text);
    reader.config_mut().trim_text(false);

    let mut walker = Fb2Walker::default();

    loop {
        match reader.read_event().map_err(|err| {
            unreadable_document_error(format!("malformed FictionBook 2 XML: {err}"))
        })? {
            Event::Start(start) => {
                walker.depth += 1;
                if walker.depth > MAX_XML_DEPTH {
                    return Err(limit_exceeded_error(format!(
                        "FB2 XML nesting depth exceeded {MAX_XML_DEPTH}"
                    )));
                }
                let tag = local_name(start.name().as_ref());
                walker.on_start(&tag);
            }
            Event::Empty(start) => {
                let tag = local_name(start.name().as_ref());
                if tag == "empty-line" && walker.region == Fb2Region::Body {
                    walker.push_blank_line();
                }
            }
            Event::Text(text) => {
                let decoded_text = text.decode().map_err(|err| {
                    unreadable_document_error(format!("invalid UTF-8 in FictionBook 2 XML: {err}"))
                })?;
                let unescaped = decode_xml_entities(&decoded_text);
                walker.on_text(&unescaped)?;
            }
            Event::CData(cdata) => {
                let raw = std::str::from_utf8(cdata.as_ref()).map_err(|err| {
                    unreadable_document_error(format!(
                        "invalid UTF-8 CDATA in FictionBook 2 XML: {err}"
                    ))
                })?;
                walker.on_text(raw)?;
            }
            Event::GeneralRef(entity) => {
                let name = entity.decode().map_err(|err| {
                    unreadable_document_error(format!(
                        "invalid XML entity in FictionBook 2 XML: {err}"
                    ))
                })?;
                if let Some(resolved) = resolve_named_or_char_ref(&name) {
                    walker.on_text(&resolved)?;
                }
            }
            Event::End(end) => {
                walker.depth = walker.depth.saturating_sub(1);
                let tag = local_name(end.name().as_ref());
                walker.on_end(&tag)?;
            }
            Event::Eof => break,
            _ => {}
        }
    }

    if !walker.saw_root {
        return Err(unreadable_document_error(
            "XML document is not a FictionBook 2 (`<FictionBook>`) e-book".to_owned(),
        ));
    }

    Ok(walker.finish())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Fb2Region {
    #[default]
    Outside,
    TitleInfo,
    Author,
    Binary,
    Body,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum BodyInline {
    #[default]
    Normal,
    Title,
    Code,
}

#[derive(Default)]
struct Fb2Walker {
    depth: usize,
    saw_root: bool,
    region: Fb2Region,
    body_inline: BodyInline,
    section_depth: usize,
    current_meta_field: Option<String>,
    meta_buf: String,
    author_parts: Vec<String>,
    title_buf: String,
    paragraph_buf: String,
    current_chapter_title: Option<String>,
    current_chapter_headings: Vec<EbookHeading>,
    current_chapter_text: String,
    current_chapter_md: String,
    chapters: Vec<ParsedEbookChapter>,
    output_bytes: usize,
    title: Option<String>,
    description: Option<String>,
    lang: Option<String>,
    meta: BTreeMap<String, String>,
}

impl Fb2Walker {
    fn on_start(&mut self, tag: &str) {
        match tag {
            "fictionbook" => self.saw_root = true,
            "binary" => self.region = Fb2Region::Binary,
            "title-info" => self.region = Fb2Region::TitleInfo,
            "author" if self.region == Fb2Region::TitleInfo => {
                self.region = Fb2Region::Author;
                self.author_parts.clear();
            }
            "body" if self.region != Fb2Region::Binary => self.region = Fb2Region::Body,
            "section" if self.region == Fb2Region::Body => {
                if self.section_depth == 0 {
                    self.flush_chapter();
                }
                self.section_depth += 1;
            }
            "title" if self.region == Fb2Region::Body => {
                self.body_inline = BodyInline::Title;
                self.title_buf.clear();
            }
            "p" | "v"
                if self.region == Fb2Region::Body && self.body_inline == BodyInline::Title =>
            {
                if !self.title_buf.is_empty() && !self.title_buf.ends_with(' ') {
                    self.title_buf.push(' ');
                }
            }
            "code" if self.region == Fb2Region::Body => {
                self.body_inline = BodyInline::Code;
            }
            "book-title" | "lang" | "annotation" if self.region == Fb2Region::TitleInfo => {
                self.current_meta_field = Some(tag.to_owned());
                self.meta_buf.clear();
            }
            "first-name" | "middle-name" | "last-name" if self.region == Fb2Region::Author => {
                self.current_meta_field = Some(tag.to_owned());
                self.meta_buf.clear();
            }
            _ => {}
        }
    }

    fn on_text(&mut self, text: &str) -> Result<(), ConvertError> {
        if self.region == Fb2Region::Binary {
            return Ok(());
        }
        if self.current_meta_field.is_some() {
            self.meta_buf.push_str(text);
            return Ok(());
        }
        if self.region != Fb2Region::Body {
            return Ok(());
        }
        if self.body_inline == BodyInline::Title {
            self.title_buf.push_str(text);
        } else {
            self.paragraph_buf.push_str(text);
        }
        self.check_output_limit()
    }

    fn on_end(&mut self, tag: &str) -> Result<(), ConvertError> {
        match tag {
            "binary" if self.region == Fb2Region::Binary => self.region = Fb2Region::Outside,
            "title-info" if matches!(self.region, Fb2Region::TitleInfo | Fb2Region::Author) => {
                self.region = Fb2Region::Outside;
            }
            "author" if self.region == Fb2Region::Author => {
                self.region = Fb2Region::TitleInfo;
                let joined = whitespace::collapsed(&self.author_parts.join(" "));
                if !joined.is_empty() {
                    self.meta.entry("creator".to_owned()).or_insert(joined);
                }
            }
            "book-title" | "lang" | "annotation" if self.region == Fb2Region::TitleInfo => {
                let cleaned = whitespace::collapsed(&self.meta_buf);
                self.meta_buf.clear();
                self.current_meta_field = None;
                if !cleaned.is_empty() {
                    match tag {
                        "book-title" if self.title.is_none() => self.title = Some(cleaned),
                        "lang" if self.lang.is_none() => self.lang = Some(cleaned),
                        "annotation" if self.description.is_none() => {
                            self.description = Some(cleaned);
                        }
                        _ => {}
                    }
                }
            }
            "first-name" | "middle-name" | "last-name" if self.region == Fb2Region::Author => {
                let part = whitespace::collapsed(&self.meta_buf);
                self.meta_buf.clear();
                self.current_meta_field = None;
                if !part.is_empty() {
                    self.author_parts.push(part);
                }
            }
            "title" if self.body_inline == BodyInline::Title => self.finish_title(),
            "code" if self.body_inline == BodyInline::Code => {
                self.body_inline = BodyInline::Normal;
            }
            "p" | "v"
                if self.region == Fb2Region::Body && self.body_inline == BodyInline::Title =>
            {
                if !self.title_buf.is_empty() && !self.title_buf.ends_with(' ') {
                    self.title_buf.push(' ');
                }
            }
            "p" | "v" | "subtitle"
                if self.region == Fb2Region::Body && self.body_inline != BodyInline::Title =>
            {
                self.finish_paragraph(tag);
            }
            "section" if self.region == Fb2Region::Body && self.section_depth > 0 => {
                self.section_depth -= 1;
                if self.section_depth == 0 {
                    self.flush_chapter();
                }
            }
            "body" if self.region == Fb2Region::Body => {
                self.flush_chapter();
                self.region = Fb2Region::Outside;
            }
            _ => {}
        }
        self.check_output_limit()
    }

    fn finish_title(&mut self) {
        self.body_inline = BodyInline::Normal;
        let heading = whitespace::collapsed(&self.title_buf);
        self.title_buf.clear();
        if heading.is_empty() {
            return;
        }
        let level = u8::try_from(self.section_depth.clamp(1, 6)).unwrap_or(1);
        if self.current_chapter_title.is_none() {
            self.current_chapter_title = Some(heading.clone());
        }
        self.current_chapter_headings.push(EbookHeading {
            level,
            text: heading.clone(),
        });
        self.push_block(
            &heading,
            &format!("{} {heading}", "#".repeat(usize::from(level))),
        );
    }

    fn finish_paragraph(&mut self, tag: &str) {
        let para = if self.body_inline == BodyInline::Code {
            self.paragraph_buf.clone()
        } else {
            whitespace::collapsed(&self.paragraph_buf)
        };
        self.paragraph_buf.clear();
        if para.is_empty() {
            return;
        }
        if tag == "subtitle" {
            let level = u8::try_from((self.section_depth + 1).clamp(2, 6)).unwrap_or(2);
            self.current_chapter_headings.push(EbookHeading {
                level,
                text: para.clone(),
            });
            self.push_block(&para, &format!("{} {para}", "#".repeat(usize::from(level))));
        } else {
            self.push_block(&para, &para);
        }
    }

    fn push_blank_line(&mut self) {
        if !self.current_chapter_text.is_empty() && !self.current_chapter_text.ends_with("\n\n") {
            self.current_chapter_text.push('\n');
        }
        if !self.current_chapter_md.is_empty() && !self.current_chapter_md.ends_with("\n\n") {
            self.current_chapter_md.push('\n');
        }
    }

    fn push_block(&mut self, text: &str, md: &str) {
        if !self.current_chapter_text.is_empty() {
            self.current_chapter_text.push_str("\n\n");
        }
        self.current_chapter_text.push_str(text);
        if !self.current_chapter_md.is_empty() {
            self.current_chapter_md.push_str("\n\n");
        }
        self.current_chapter_md.push_str(md);
    }

    fn flush_chapter(&mut self) {
        let text = self.current_chapter_text.trim().to_owned();
        let md = self.current_chapter_md.trim().to_owned();
        self.current_chapter_text.clear();
        self.current_chapter_md.clear();
        let title = self.current_chapter_title.take();
        let headings = std::mem::take(&mut self.current_chapter_headings);
        if text.is_empty() && md.is_empty() {
            return;
        }
        let chapter_num = u32::try_from(self.chapters.len() + 1).unwrap_or(u32::MAX);
        self.output_bytes = self
            .output_bytes
            .saturating_add(text.len())
            .saturating_add(md.len());
        self.chapters.push(ParsedEbookChapter {
            index: chapter_num,
            idref: None,
            href: None,
            title,
            linear: true,
            status: DocumentPageStatus::Text,
            headings,
            text: Some(text),
            markdown: Some(md),
            omission_reason: None,
            omission_detail: None,
        });
    }

    fn check_output_limit(&self) -> Result<(), ConvertError> {
        let pending = self
            .output_bytes
            .saturating_add(self.current_chapter_text.len())
            .saturating_add(self.current_chapter_md.len())
            .saturating_add(self.paragraph_buf.len())
            .saturating_add(self.title_buf.len());
        if pending > MAX_EBOOK_OUTPUT_BYTES {
            return Err(limit_exceeded_error(format!(
                "FB2 extracted output ({pending} bytes) exceeded limit ({MAX_EBOOK_OUTPUT_BYTES} bytes)"
            )));
        }
        Ok(())
    }

    fn finish(mut self) -> ParsedEbook {
        self.flush_chapter();
        let combined_text = self
            .chapters
            .iter()
            .filter_map(|c| c.text.as_deref())
            .collect::<Vec<_>>()
            .join("\n\n");
        let combined_markdown = self
            .chapters
            .iter()
            .filter_map(|c| c.markdown.as_deref())
            .collect::<Vec<_>>()
            .join("\n\n");
        let text_status = if combined_text.is_empty() {
            DocumentTextStatus::InsufficientText
        } else {
            DocumentTextStatus::Present
        };
        ParsedEbook {
            content_type: FB2_CONTENT_TYPE.to_owned(),
            format: EbookFormat::Fb2,
            text_status,
            chapters: self.chapters,
            omissions: Vec::new(),
            combined_text,
            combined_markdown,
            metadata: Metadata {
                title: self.title,
                description: self.description,
                canonical: None,
                lang: self.lang,
                open_graph: Vec::new(),
                twitter: Vec::new(),
                json_ld: Vec::new(),
                microdata: Vec::new(),
                meta: self.meta,
            },
        }
    }
}

fn local_name(raw: &[u8]) -> String {
    let slice = raw
        .iter()
        .rposition(|&b| b == b':')
        .map_or(raw, |pos| &raw[pos + 1..]);
    String::from_utf8_lossy(slice).to_ascii_lowercase()
}
