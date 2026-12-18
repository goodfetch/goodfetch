//! Bounded offline `.odp` (`OpenDocument` Presentation) parser over `zip` +
//! `quick-xml` (spec #4755, #4855).
//!
//! Reads `content.xml` and optional `meta.xml` under one shared
//! [`ExpansionBudget`], preserves declared `<draw:page>` slide order,
//! headings (`presentation:class="title"|"subtitle"` and `<text:h>`), body
//! paragraphs, tables (preserving table order and empty cells with bounded
//! repeats), and optional `<presentation:notes>`.

use goodfetch_protocol::convert::DocumentPageStatus;
use quick_xml::events::{BytesStart, Event};

use super::table_render::{
    OutputBudget, SectionItem, SheetLimits, build_dense_table, render_section_items,
};
use super::zip_xml::{
    BoundedZipPackage, XmlGuard, append_xml_text_event, attr_local, next_xml_event,
    read_package_metadata, reject_odf_encryption, xml_reader,
};
use super::{RawDocument, RawSection};
use crate::bounded_io::{ExpansionBudget, limit_exceeded_error, unreadable_document_error};
use crate::convert_error::ConvertError;

/// Maximum spaces expanded for a single `<text:s text:c="N"/>` element.
const MAX_TEXT_SPACE_REPEAT: usize = 1_024;

/// Parses an `.odp` presentation under one shared [`ExpansionBudget`].
pub(super) fn parse_odp(
    bytes: &[u8],
    budget: &mut ExpansionBudget,
    limits: SheetLimits,
    output: &mut OutputBudget,
) -> Result<RawDocument, ConvertError> {
    let mut package = BoundedZipPackage::open(bytes, budget)?;
    reject_odf_encryption(&mut package, budget, limits.xml_events, limits.xml_depth)?;

    let content_xml = package
        .read_xml_part("content.xml", budget)?
        .ok_or_else(|| {
            unreadable_document_error("ODP package is missing required `content.xml`".to_owned())
        })?;
    let metadata = read_package_metadata(
        &mut package,
        "meta.xml",
        budget,
        limits.xml_events,
        limits.xml_depth,
    )?;

    let sections = parse_odp_content(&content_xml, limits, output)?;
    if sections.is_empty() {
        return Err(unreadable_document_error(
            "ODP presentation contains no slides".to_owned(),
        ));
    }

    Ok(RawDocument { sections, metadata })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameRole {
    Title,
    Subtitle,
    Body,
    PageNumber,
}

struct ActiveOdpTable {
    in_header_rows: bool,
    header_rows_closed: bool,
    declared_header_rows: usize,
    rows: Vec<Vec<String>>,
    current_row: Option<(usize, Vec<String>)>,
    current_cell: Option<(usize, Vec<String>)>,
    current_para: String,
    in_para: bool,
}

struct ActiveSlide {
    index: u32,
    fallback_title: String,
    primary_title: Option<String>,
    items: Vec<SectionItem>,
    notes: Vec<String>,
    in_notes: bool,
    frame_stack: Vec<FrameRole>,
    active_text: Option<(u8, String)>,
    active_table: Option<ActiveOdpTable>,
}

impl ActiveSlide {
    fn current_frame_role(&self) -> FrameRole {
        self.frame_stack.last().copied().unwrap_or(FrameRole::Body)
    }
}

struct OdpParser<'a> {
    limits: SheetLimits,
    output: &'a mut OutputBudget,
    sections: Vec<RawSection>,
    active_slide: Option<ActiveSlide>,
}

impl<'a> OdpParser<'a> {
    fn new(limits: SheetLimits, output: &'a mut OutputBudget) -> Self {
        Self {
            limits,
            output,
            sections: Vec::new(),
            active_slide: None,
        }
    }

    fn on_start(&mut self, e: &BytesStart<'_>) -> Result<(), ConvertError> {
        match e.local_name().as_ref() {
            b"page" if self.active_slide.is_none() => self.start_page(e)?,
            b"notes" => {
                if let Some(slide) = self.active_slide.as_mut() {
                    slide.in_notes = true;
                }
            }
            b"frame" => {
                if let Some(slide) = self.active_slide.as_mut() {
                    slide
                        .frame_stack
                        .push(frame_role(attr_local(e, b"class")?.as_deref()));
                }
            }
            b"table" => self.start_table(),
            b"table-header-rows" => {
                if let Some(table) = self.active_table_mut() {
                    table.in_header_rows = true;
                }
            }
            b"table-row" => {
                let rep =
                    parse_bounded_repeat(e, b"number-rows-repeated", self.limits.rows_per_sheet)?;
                if let Some(table) = self.active_table_mut() {
                    table.current_row = Some((rep, Vec::new()));
                }
            }
            b"table-cell" | b"covered-table-cell" => {
                let rep = parse_bounded_repeat(
                    e,
                    b"number-columns-repeated",
                    self.limits.cols_per_sheet,
                )?;
                if let Some(table) = self.active_table_mut()
                    && table.current_row.is_some()
                {
                    table.current_cell = Some((rep, Vec::new()));
                }
            }
            b"h" => self.start_heading(e)?,
            b"p" => self.start_paragraph(),
            b"s" | b"tab" | b"line-break" => self.on_inline_token(e)?,
            _ => {}
        }
        Ok(())
    }

    fn on_empty(&mut self, e: &BytesStart<'_>) -> Result<(), ConvertError> {
        match e.local_name().as_ref() {
            b"page" if self.active_slide.is_none() => {
                if self.sections.len() >= self.limits.sheets_or_slides {
                    return Err(limit_exceeded_error(format!(
                        "ODP slide count exceeded limit ({})",
                        self.limits.sheets_or_slides
                    )));
                }
                let index = u32::try_from(self.sections.len() + 1).unwrap_or(u32::MAX);
                let name = attr_local(e, b"name")?
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("Slide {index}"));
                self.sections.push(RawSection::blank(index, name));
            }
            b"table-cell" | b"covered-table-cell" => {
                let rep = parse_bounded_repeat(
                    e,
                    b"number-columns-repeated",
                    self.limits.cols_per_sheet,
                )?;
                let limits = self.limits;
                if let Some(table) = self.active_table_mut()
                    && let Some((_, row_cells)) = table.current_row.as_mut()
                {
                    push_repeated_cell(row_cells, rep, "", limits)?;
                }
            }
            b"s" | b"tab" | b"line-break" => self.on_inline_token(e)?,
            _ => {}
        }
        Ok(())
    }

    fn on_end(&mut self, name: &[u8]) -> Result<(), ConvertError> {
        match name {
            b"page" => {
                if let Some(slide) = self.active_slide.take() {
                    self.sections.push(finish_odp_slide(slide, self.output)?);
                }
            }
            b"notes" => {
                if let Some(slide) = self.active_slide.as_mut() {
                    slide.in_notes = false;
                }
            }
            b"frame" => {
                if let Some(slide) = self.active_slide.as_mut() {
                    slide.frame_stack.pop();
                }
            }
            b"table-header-rows" => {
                if let Some(table) = self.active_table_mut() {
                    table.in_header_rows = false;
                }
            }
            b"p" | b"h" => self.end_text(),
            b"table-cell" | b"covered-table-cell" => {
                let limits = self.limits;
                if let Some(table) = self.active_table_mut()
                    && let Some((rep, paras)) = table.current_cell.take()
                    && let Some((_, row_cells)) = table.current_row.as_mut()
                {
                    push_repeated_cell(row_cells, rep, &paras.join("\n"), limits)?;
                }
            }
            b"table-row" => {
                let limits = self.limits;
                if let Some(table) = self.active_table_mut()
                    && let Some((rep, row_cells)) = table.current_row.take()
                {
                    push_repeated_row(table, rep, &row_cells, limits)?;
                }
            }
            b"table" => self.end_table()?,
            _ => {}
        }
        Ok(())
    }

    fn active_table_mut(&mut self) -> Option<&mut ActiveOdpTable> {
        self.active_slide
            .as_mut()
            .and_then(|slide| slide.active_table.as_mut())
    }

    fn start_page(&mut self, e: &BytesStart<'_>) -> Result<(), ConvertError> {
        if self.sections.len() >= self.limits.sheets_or_slides {
            return Err(limit_exceeded_error(format!(
                "ODP slide count exceeded limit ({})",
                self.limits.sheets_or_slides
            )));
        }
        let index = u32::try_from(self.sections.len() + 1).unwrap_or(u32::MAX);
        let name = attr_local(e, b"name")?
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Slide {index}"));
        self.active_slide = Some(ActiveSlide {
            index,
            fallback_title: name,
            primary_title: None,
            items: Vec::new(),
            notes: Vec::new(),
            in_notes: false,
            frame_stack: Vec::new(),
            active_text: None,
            active_table: None,
        });
        Ok(())
    }

    fn start_table(&mut self) {
        if let Some(slide) = self.active_slide.as_mut()
            && slide.active_table.is_none()
        {
            slide.active_table = Some(ActiveOdpTable {
                in_header_rows: false,
                header_rows_closed: false,
                declared_header_rows: 0,
                rows: Vec::new(),
                current_row: None,
                current_cell: None,
                current_para: String::new(),
                in_para: false,
            });
        }
    }

    fn start_heading(&mut self, e: &BytesStart<'_>) -> Result<(), ConvertError> {
        if let Some(slide) = self.active_slide.as_mut()
            && slide.active_table.is_none()
            && slide.current_frame_role() != FrameRole::PageNumber
        {
            let level = parse_heading_level(e)?;
            slide.active_text = Some((level, String::new()));
        }
        Ok(())
    }

    fn start_paragraph(&mut self) {
        let Some(slide) = self.active_slide.as_mut() else {
            return;
        };
        if let Some(table) = slide.active_table.as_mut() {
            if table.current_cell.is_some() {
                table.in_para = true;
                table.current_para.clear();
            }
        } else if slide.current_frame_role() != FrameRole::PageNumber {
            let level = match slide.current_frame_role() {
                FrameRole::Title if !slide.in_notes => 2,
                FrameRole::Subtitle if !slide.in_notes => 3,
                _ => 0,
            };
            slide.active_text = Some((level, String::new()));
        }
    }

    fn end_text(&mut self) {
        let Some(slide) = self.active_slide.as_mut() else {
            return;
        };
        if let Some(table) = slide.active_table.as_mut() {
            if table.in_para {
                let text = std::mem::take(&mut table.current_para);
                let trimmed = text.trim();
                if !trimmed.is_empty()
                    && let Some((_, paras)) = table.current_cell.as_mut()
                {
                    paras.push(trimmed.to_owned());
                }
                table.in_para = false;
            }
        } else if let Some((level, buf)) = slide.active_text.take() {
            let trimmed = buf.trim();
            if !trimmed.is_empty() {
                if slide.in_notes {
                    slide.notes.push(trimmed.to_owned());
                } else if level > 0 {
                    if level <= 2 && slide.primary_title.is_none() {
                        slide.primary_title = Some(trimmed.to_owned());
                    }
                    slide.items.push(SectionItem::Heading {
                        level,
                        text: trimmed.to_owned(),
                    });
                } else {
                    slide.items.push(SectionItem::Paragraph(trimmed.to_owned()));
                }
            }
        }
    }

    fn end_table(&mut self) -> Result<(), ConvertError> {
        let Some(slide) = self.active_slide.as_mut() else {
            return Ok(());
        };
        let Some(table) = slide.active_table.take() else {
            return Ok(());
        };
        let caption = Some(
            slide
                .primary_title
                .clone()
                .unwrap_or_else(|| slide.fallback_title.clone()),
        );
        let headers = if table.declared_header_rows > 0 {
            table.declared_header_rows
        } else {
            usize::from(table.rows.len() > 1)
        };
        if let Some(built) =
            build_dense_table(caption, table.rows, headers, self.limits, self.output)?
        {
            slide.items.push(SectionItem::Table(built));
        }
        Ok(())
    }

    fn on_inline_token(&mut self, e: &BytesStart<'_>) -> Result<(), ConvertError> {
        match e.local_name().as_ref() {
            b"s" => {
                if let Some(slide) = self.active_slide.as_mut() {
                    if let Some(table) = slide.active_table.as_mut() {
                        if table.in_para {
                            append_odp_spaces(e, &mut table.current_para)?;
                        }
                    } else if let Some((_, buf)) = slide.active_text.as_mut() {
                        append_odp_spaces(e, buf)?;
                    }
                }
            }
            b"tab" => push_special_char(self.active_slide.as_mut(), '\t'),
            b"line-break" => push_special_char(self.active_slide.as_mut(), '\n'),
            _ => {}
        }
        Ok(())
    }
}

fn parse_odp_content(
    xml: &str,
    limits: SheetLimits,
    output: &mut OutputBudget,
) -> Result<Vec<RawSection>, ConvertError> {
    let mut reader = xml_reader(xml);
    let mut guard = XmlGuard::new(limits.xml_events, limits.xml_depth);
    let mut parser = OdpParser::new(limits, output);

    loop {
        let event = next_xml_event(&mut reader, &mut guard)?;
        match &event {
            Event::Start(e) => parser.on_start(e)?,
            Event::Empty(e) => parser.on_empty(e)?,
            Event::End(e) => parser.on_end(e.local_name().as_ref())?,
            Event::Eof => break,
            _ => {
                if let Some(slide) = parser.active_slide.as_mut() {
                    if let Some(table) = slide.active_table.as_mut() {
                        if table.in_para {
                            let _ = append_xml_text_event(&event, &mut table.current_para)?;
                        }
                    } else if let Some((_, buf)) = slide.active_text.as_mut() {
                        let _ = append_xml_text_event(&event, buf)?;
                    }
                }
            }
        }
    }

    Ok(parser.sections)
}

fn finish_odp_slide(
    mut slide: ActiveSlide,
    output: &mut OutputBudget,
) -> Result<RawSection, ConvertError> {
    if !slide.notes.is_empty() {
        slide.items.push(SectionItem::Notes(slide.notes));
    }
    if slide.items.is_empty() {
        return Ok(RawSection::blank(slide.index, slide.fallback_title));
    }

    let mut headings = Vec::new();
    let mut paragraphs = Vec::new();
    let mut tables = Vec::new();
    for item in &slide.items {
        match item {
            SectionItem::Heading { text, .. } => headings.push(text.clone()),
            SectionItem::Paragraph(text) => paragraphs.push(text.clone()),
            SectionItem::Table(table) => tables.push(table.clone()),
            SectionItem::Notes(notes) => paragraphs.extend(notes.iter().cloned()),
        }
    }

    let section_heading = if slide.primary_title.is_some() {
        None
    } else {
        Some(slide.fallback_title.as_str())
    };
    let (plain_text, markdown) = render_section_items(section_heading, &slide.items, output)?;

    Ok(RawSection {
        index: slide.index,
        title: slide.primary_title.unwrap_or(slide.fallback_title),
        headings,
        paragraphs,
        tables,
        status: DocumentPageStatus::Text,
        omission_reason: None,
        omission_detail: None,
        text: Some(plain_text),
        markdown: Some(markdown),
    })
}

fn frame_role(class: Option<&str>) -> FrameRole {
    match class {
        Some("title") => FrameRole::Title,
        Some("subtitle") => FrameRole::Subtitle,
        Some("page-number") => FrameRole::PageNumber,
        _ => FrameRole::Body,
    }
}

fn parse_heading_level(e: &BytesStart<'_>) -> Result<u8, ConvertError> {
    let raw = attr_local(e, b"outline-level")?;
    let level: u8 = raw
        .as_deref()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(2);
    Ok(level.clamp(2, 4))
}

fn parse_bounded_repeat(
    e: &BytesStart<'_>,
    local: &[u8],
    max_allowed: usize,
) -> Result<usize, ConvertError> {
    let Some(raw) = attr_local(e, local)? else {
        return Ok(1);
    };
    let trimmed = raw.trim();
    let count: usize = trimmed.parse().map_err(|_| {
        unreadable_document_error(format!(
            "ODP table repeat `{trimmed}` is not a valid integer"
        ))
    })?;
    if count == 0 {
        return Err(unreadable_document_error(
            "ODP table repeat must be >= 1".to_owned(),
        ));
    }
    if count > max_allowed {
        return Err(limit_exceeded_error(format!(
            "ODP table repeat ({count}) exceeded limit ({max_allowed})"
        )));
    }
    Ok(count)
}

fn push_repeated_cell(
    row: &mut Vec<String>,
    repeat: usize,
    value: &str,
    limits: SheetLimits,
) -> Result<(), ConvertError> {
    let next_len = row
        .len()
        .checked_add(repeat)
        .ok_or_else(|| limit_exceeded_error("ODP table column count overflowed".to_owned()))?;
    if next_len > limits.cols_per_sheet {
        return Err(limit_exceeded_error(format!(
            "ODP table column count ({next_len}) exceeded limit ({})",
            limits.cols_per_sheet
        )));
    }
    for _ in 0..repeat {
        row.push(value.to_owned());
    }
    Ok(())
}

fn push_repeated_row(
    table: &mut ActiveOdpTable,
    repeat: usize,
    row_cells: &[String],
    limits: SheetLimits,
) -> Result<(), ConvertError> {
    let next_rows = table
        .rows
        .len()
        .checked_add(repeat)
        .ok_or_else(|| limit_exceeded_error("ODP table row count overflowed".to_owned()))?;
    if next_rows > limits.rows_per_sheet {
        return Err(limit_exceeded_error(format!(
            "ODP table row count ({next_rows}) exceeded limit ({})",
            limits.rows_per_sheet
        )));
    }
    let added_cells = repeat
        .checked_mul(row_cells.len())
        .ok_or_else(|| limit_exceeded_error("ODP table cell count overflowed".to_owned()))?;
    if added_cells > limits.implied_area {
        return Err(limit_exceeded_error(format!(
            "ODP table cell count ({added_cells}) exceeded area limit ({})",
            limits.implied_area
        )));
    }
    if table.in_header_rows && !table.header_rows_closed {
        table.declared_header_rows = table.declared_header_rows.saturating_add(repeat);
    } else {
        table.header_rows_closed = true;
    }
    for _ in 0..repeat {
        table.rows.push(row_cells.to_vec());
    }
    Ok(())
}

fn push_special_char(slide: Option<&mut ActiveSlide>, ch: char) {
    let Some(slide) = slide else {
        return;
    };
    if let Some(table) = slide.active_table.as_mut() {
        if table.in_para {
            table.current_para.push(ch);
        }
    } else if let Some((_, buf)) = slide.active_text.as_mut() {
        buf.push(ch);
    }
}

fn append_odp_spaces(e: &BytesStart<'_>, out: &mut String) -> Result<(), ConvertError> {
    let count: usize = match attr_local(e, b"c")? {
        Some(raw) => raw.trim().parse().map_err(|_| {
            unreadable_document_error(format!("ODP `<text:s c=\"{raw}\">` is invalid"))
        })?,
        None => 1,
    };
    if count > MAX_TEXT_SPACE_REPEAT {
        return Err(limit_exceeded_error(format!(
            "ODP `<text:s c=\"{count}\">` exceeded space-repeat limit ({MAX_TEXT_SPACE_REPEAT})"
        )));
    }
    for _ in 0..count {
        out.push(' ');
    }
    Ok(())
}
