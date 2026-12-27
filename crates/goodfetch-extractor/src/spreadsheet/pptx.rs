//! Bounded offline `.pptx` (OOXML `PresentationML`) parser over `zip` +
//! `quick-xml` (spec #4755, #4855).
//!
//! Reads `ppt/presentation.xml`, `ppt/_rels/presentation.xml.rels`, slides in
//! declared `<p:sldIdLst>` order, slide tables (preserving table order and
//! empty cells), declared slide titles/subtitles, and optional speaker notes
//! under one shared [`ExpansionBudget`]. Refuses encrypted packages, XXE/DTDs,
//! path traversal, and external relationships.

use std::collections::BTreeMap;

use goodfetch_protocol::convert::DocumentPageStatus;
use quick_xml::events::{BytesStart, Event};

use super::table_render::{
    OutputBudget, SectionItem, SheetLimits, build_dense_table, render_section_items,
};
use super::{RawDocument, RawSection};
use crate::bounded_io::zip_xml::{
    BoundedZipPackage, OoxmlRel, XmlGuard, append_xml_text_event, attr_local, attr_rel_id,
    next_xml_event, parse_ooxml_relationships, read_package_metadata, xml_reader,
};
use crate::bounded_io::{ExpansionBudget, limit_exceeded_error, unreadable_document_error};
use crate::convert_error::ConvertError;

/// Parses a `.pptx` presentation under one shared [`ExpansionBudget`].
pub(super) fn parse_pptx(
    bytes: &[u8],
    budget: &mut ExpansionBudget,
    limits: SheetLimits,
    output: &mut OutputBudget,
) -> Result<RawDocument, ConvertError> {
    let mut package = BoundedZipPackage::open(bytes, budget)?;

    let pres_xml = package
        .read_xml_part("ppt/presentation.xml", budget)?
        .ok_or_else(|| {
            unreadable_document_error(
                "PPTX package is missing required `ppt/presentation.xml`".to_owned(),
            )
        })?;
    let slide_rel_ids = parse_presentation_slide_ids(&pres_xml, limits)?;
    if slide_rel_ids.is_empty() {
        return Err(unreadable_document_error(
            "PPTX presentation declares no slides".to_owned(),
        ));
    }

    let rels_xml = package
        .read_xml_part("ppt/_rels/presentation.xml.rels", budget)?
        .ok_or_else(|| {
            unreadable_document_error(
                "PPTX package is missing required `ppt/_rels/presentation.xml.rels`".to_owned(),
            )
        })?;
    let rels: BTreeMap<String, OoxmlRel> = parse_ooxml_relationships(
        &rels_xml,
        "ppt/presentation.xml",
        limits.xml_events,
        limits.xml_depth,
    )?
    .into_iter()
    .map(|rel| (rel.id.clone(), rel))
    .collect();

    let metadata = read_package_metadata(
        &mut package,
        "docProps/core.xml",
        budget,
        limits.xml_events,
        limits.xml_depth,
    )?;

    let mut sections = Vec::with_capacity(slide_rel_ids.len());
    for (idx, rel_id) in slide_rel_ids.into_iter().enumerate() {
        let slide_num = u32::try_from(idx + 1).unwrap_or(u32::MAX);
        let section = parse_one_pptx_slide(
            slide_num,
            &rel_id,
            &rels,
            &mut package,
            budget,
            limits,
            output,
        )?;
        sections.push(section);
    }

    Ok(RawDocument { sections, metadata })
}

fn parse_presentation_slide_ids(
    xml: &str,
    limits: SheetLimits,
) -> Result<Vec<String>, ConvertError> {
    let mut reader = xml_reader(xml);
    let mut guard = XmlGuard::new(limits.xml_events, limits.xml_depth);
    let mut in_sld_id_lst = false;
    let mut rel_ids = Vec::new();

    loop {
        match next_xml_event(&mut reader, &mut guard)? {
            Event::Start(ref e) => match e.local_name().as_ref() {
                b"sldIdLst" => in_sld_id_lst = true,
                b"sldId" if in_sld_id_lst => push_slide_rel_id(e, &mut rel_ids, limits)?,
                _ => {}
            },
            Event::Empty(ref e) if in_sld_id_lst && e.local_name().as_ref() == b"sldId" => {
                push_slide_rel_id(e, &mut rel_ids, limits)?;
            }
            Event::End(ref e) if e.local_name().as_ref() == b"sldIdLst" => {
                in_sld_id_lst = false;
            }
            Event::Eof => break,
            _ => {}
        }
    }

    Ok(rel_ids)
}

fn push_slide_rel_id(
    e: &BytesStart<'_>,
    rel_ids: &mut Vec<String>,
    limits: SheetLimits,
) -> Result<(), ConvertError> {
    if rel_ids.len() >= limits.sheets_or_slides {
        return Err(limit_exceeded_error(format!(
            "PPTX slide count exceeded limit ({})",
            limits.sheets_or_slides
        )));
    }
    let rel_id = attr_rel_id(e)?.unwrap_or_default();
    rel_ids.push(rel_id);
    Ok(())
}

fn parse_one_pptx_slide(
    slide_num: u32,
    rel_id: &str,
    rels: &BTreeMap<String, OoxmlRel>,
    package: &mut BoundedZipPackage<'_>,
    budget: &mut ExpansionBudget,
    limits: SheetLimits,
    output: &mut OutputBudget,
) -> Result<RawSection, ConvertError> {
    let fallback_title = format!("Slide {slide_num}");
    let Some(rel) = rels.get(rel_id) else {
        return Ok(RawSection::unreadable(
            slide_num,
            fallback_title,
            format!("slide relationship `{rel_id}` is missing or external"),
        ));
    };

    let Some(slide_xml) = package.read_xml_part(&rel.target, budget)? else {
        return Ok(RawSection::unreadable(
            slide_num,
            fallback_title,
            format!("slide part `{}` is missing from package", rel.target),
        ));
    };

    let mut items = parse_pptx_slide_items(&slide_xml, &fallback_title, limits, output)?;

    let notes = read_slide_notes(&rel.target, package, budget, limits)?;
    if !notes.is_empty() {
        items.push(SectionItem::Notes(notes));
    }

    if items.is_empty() {
        return Ok(RawSection::blank(slide_num, fallback_title));
    }

    let mut headings = Vec::new();
    let mut paragraphs = Vec::new();
    let mut tables = Vec::new();
    let mut primary_title: Option<String> = None;

    for item in &items {
        match item {
            SectionItem::Heading { level, text } => {
                if *level <= 2 && primary_title.is_none() {
                    primary_title = Some(text.clone());
                }
                headings.push(text.clone());
            }
            SectionItem::Paragraph(text) => paragraphs.push(text.clone()),
            SectionItem::Table(table) => tables.push(table.clone()),
            SectionItem::Notes(notes_list) => paragraphs.extend(notes_list.iter().cloned()),
        }
    }

    let section_heading = if primary_title.is_some() {
        None
    } else {
        Some(fallback_title.as_str())
    };
    let (plain_text, markdown) = render_section_items(section_heading, &items, output)?;

    Ok(RawSection {
        index: slide_num,
        title: primary_title.unwrap_or(fallback_title),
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShapeRole {
    Title,
    Subtitle,
    Body,
    SlideNumber,
}

struct ActiveTable {
    explicit_first_row: Option<bool>,
    rows: Vec<Vec<String>>,
    max_cols: usize,
    total_cells: usize,
    text_bytes: usize,
    current_row: Option<Vec<String>>,
    current_cell_paras: Option<Vec<String>>,
    current_para: String,
    in_para: bool,
    in_t: bool,
}

struct ActiveShape {
    role: ShapeRole,
    in_tx_body: bool,
    in_para: bool,
    in_t: bool,
    current_para: String,
    paragraphs: Vec<String>,
}

struct PptxSlideParser<'a> {
    fallback_title: &'a str,
    limits: SheetLimits,
    output: &'a mut OutputBudget,
    items: Vec<SectionItem>,
    current_title: Option<String>,
    active_shape: Option<ActiveShape>,
    active_table: Option<ActiveTable>,
}

impl<'a> PptxSlideParser<'a> {
    fn new(fallback_title: &'a str, limits: SheetLimits, output: &'a mut OutputBudget) -> Self {
        Self {
            fallback_title,
            limits,
            output,
            items: Vec::new(),
            current_title: None,
            active_shape: None,
            active_table: None,
        }
    }

    fn on_start(&mut self, e: &BytesStart<'_>) -> Result<(), ConvertError> {
        match e.local_name().as_ref() {
            b"sp" if self.active_table.is_none() => {
                self.active_shape = Some(ActiveShape {
                    role: ShapeRole::Body,
                    in_tx_body: false,
                    in_para: false,
                    in_t: false,
                    current_para: String::new(),
                    paragraphs: Vec::new(),
                });
            }
            b"ph" => self.set_placeholder(e)?,
            b"txBody" => {
                if let Some(shape) = self.active_shape.as_mut() {
                    shape.in_tx_body = true;
                }
            }
            b"tbl" => {
                self.active_table = Some(ActiveTable {
                    explicit_first_row: None,
                    rows: Vec::new(),
                    max_cols: 0,
                    total_cells: 0,
                    text_bytes: 0,
                    current_row: None,
                    current_cell_paras: None,
                    current_para: String::new(),
                    in_para: false,
                    in_t: false,
                });
            }
            b"tblPr" => self.set_table_props(e)?,
            b"tr" => self.start_table_row()?,
            b"tc" => self.start_table_cell()?,
            b"p" => self.start_para(),
            b"t" => self.set_in_t(true),
            _ => {}
        }
        Ok(())
    }

    fn on_empty(&mut self, e: &BytesStart<'_>) -> Result<(), ConvertError> {
        match e.local_name().as_ref() {
            b"ph" => self.set_placeholder(e)?,
            b"tblPr" => self.set_table_props(e)?,
            b"tc" => {
                if let Some(table) = self.active_table.as_mut() {
                    push_pptx_table_cell(table, String::new(), self.limits, self.output)?;
                }
            }
            b"br" => self.push_inline_char('\n'),
            b"tab" => self.push_inline_char('\t'),
            _ => {}
        }
        Ok(())
    }

    fn on_end(&mut self, name: &[u8]) -> Result<(), ConvertError> {
        match name {
            b"t" => self.set_in_t(false),
            b"p" => self.end_para(),
            b"tc" => {
                if let Some(table) = self.active_table.as_mut()
                    && let Some(paras) = table.current_cell_paras.take()
                {
                    push_pptx_table_cell(table, paras.join("\n"), self.limits, self.output)?;
                }
            }
            b"tr" => {
                if let Some(table) = self.active_table.as_mut()
                    && let Some(row) = table.current_row.take()
                {
                    let next_rows = table.rows.len().checked_add(1).ok_or_else(|| {
                        limit_exceeded_error("PPTX table row count overflowed".to_owned())
                    })?;
                    let next_max_cols = table.max_cols.max(row.len());
                    check_pptx_table_area(next_rows, next_max_cols, self.limits, self.output)?;
                    table.max_cols = next_max_cols;
                    table.rows.push(row);
                }
            }
            b"tbl" => self.end_table()?,
            b"txBody" => {
                if let Some(shape) = self.active_shape.as_mut() {
                    shape.in_tx_body = false;
                }
            }
            b"sp" => {
                if let Some(shape) = self.active_shape.take() {
                    push_shape_items(shape, &mut self.current_title, &mut self.items);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn set_placeholder(&mut self, e: &BytesStart<'_>) -> Result<(), ConvertError> {
        if let Some(shape) = self.active_shape.as_mut() {
            shape.role = placeholder_role(attr_local(e, b"type")?.as_deref());
        }
        Ok(())
    }

    fn set_table_props(&mut self, e: &BytesStart<'_>) -> Result<(), ConvertError> {
        if let Some(table) = self.active_table.as_mut()
            && let Some(first_row) = attr_local(e, b"firstRow")?
        {
            table.explicit_first_row = Some(matches!(first_row.as_str(), "1" | "true" | "TRUE"));
        }
        Ok(())
    }

    fn start_table_row(&mut self) -> Result<(), ConvertError> {
        if let Some(table) = self.active_table.as_mut() {
            let next_rows = table.rows.len().checked_add(1).ok_or_else(|| {
                limit_exceeded_error("PPTX table row count overflowed".to_owned())
            })?;
            if next_rows > self.limits.rows_per_sheet {
                return Err(limit_exceeded_error(format!(
                    "PPTX table row count exceeded limit ({})",
                    self.limits.rows_per_sheet
                )));
            }
            check_pptx_table_area(next_rows, table.max_cols, self.limits, self.output)?;
            table.current_row = Some(Vec::new());
        }
        Ok(())
    }

    fn start_table_cell(&mut self) -> Result<(), ConvertError> {
        if let Some(table) = self.active_table.as_mut()
            && let Some(row) = table.current_row.as_ref()
        {
            let _ = check_next_pptx_cell(table, row.len(), self.limits, self.output)?;
            table.current_cell_paras = Some(Vec::new());
        }
        Ok(())
    }

    fn start_para(&mut self) {
        if let Some(table) = self.active_table.as_mut() {
            if table.current_cell_paras.is_some() {
                table.in_para = true;
                table.current_para.clear();
            }
        } else if let Some(shape) = self.active_shape.as_mut()
            && shape.in_tx_body
        {
            shape.in_para = true;
            shape.current_para.clear();
        }
    }

    fn end_para(&mut self) {
        if let Some(table) = self.active_table.as_mut() {
            if table.in_para {
                let text = std::mem::take(&mut table.current_para);
                let trimmed = text.trim();
                if !trimmed.is_empty()
                    && let Some(paras) = table.current_cell_paras.as_mut()
                {
                    paras.push(trimmed.to_owned());
                }
                table.in_para = false;
                table.in_t = false;
            }
        } else if let Some(shape) = self.active_shape.as_mut()
            && shape.in_para
        {
            let text = std::mem::take(&mut shape.current_para);
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                shape.paragraphs.push(trimmed.to_owned());
            }
            shape.in_para = false;
            shape.in_t = false;
        }
    }

    fn set_in_t(&mut self, active: bool) {
        if let Some(table) = self.active_table.as_mut() {
            if !active || table.in_para {
                table.in_t = active;
            }
        } else if let Some(shape) = self.active_shape.as_mut()
            && (!active || shape.in_para)
        {
            shape.in_t = active;
        }
    }

    fn push_inline_char(&mut self, ch: char) {
        if let Some(table) = self.active_table.as_mut() {
            if table.in_para {
                table.current_para.push(ch);
            }
        } else if let Some(shape) = self.active_shape.as_mut()
            && shape.in_para
        {
            shape.current_para.push(ch);
        }
    }

    fn end_table(&mut self) -> Result<(), ConvertError> {
        let Some(table) = self.active_table.take() else {
            return Ok(());
        };
        let declared_headers = match table.explicit_first_row {
            Some(true) => usize::from(!table.rows.is_empty()),
            Some(false) => 0,
            None => usize::from(table.rows.len() > 1),
        };
        let caption = Some(
            self.current_title
                .clone()
                .unwrap_or_else(|| self.fallback_title.to_owned()),
        );
        if let Some(built) = build_dense_table(
            caption,
            table.rows,
            declared_headers,
            self.limits,
            self.output,
        )? {
            self.items.push(SectionItem::Table(built));
        }
        Ok(())
    }
}

fn check_pptx_table_area(
    rows: usize,
    max_cols: usize,
    limits: SheetLimits,
    output: &OutputBudget,
) -> Result<(), ConvertError> {
    let area = rows
        .checked_mul(max_cols)
        .ok_or_else(|| limit_exceeded_error("PPTX table area overflowed bounds".to_owned()))?;
    let max_area = limits.implied_area.min(output.remaining_cells());
    if area > max_area {
        return Err(limit_exceeded_error(format!(
            "PPTX table area ({rows}x{max_cols} = {area} cells) exceeded limit ({max_area})"
        )));
    }
    Ok(())
}

fn check_next_pptx_cell(
    table: &ActiveTable,
    row_len: usize,
    limits: SheetLimits,
    output: &OutputBudget,
) -> Result<(usize, usize), ConvertError> {
    let next_cols = row_len
        .checked_add(1)
        .ok_or_else(|| limit_exceeded_error("PPTX table column count overflowed".to_owned()))?;
    if next_cols > limits.cols_per_sheet {
        return Err(limit_exceeded_error(format!(
            "PPTX table column count exceeded limit ({})",
            limits.cols_per_sheet
        )));
    }
    let next_rows = table.rows.len().saturating_add(1);
    let next_max_cols = table.max_cols.max(next_cols);
    check_pptx_table_area(next_rows, next_max_cols, limits, output)?;
    let next_total_cells = table
        .total_cells
        .checked_add(1)
        .ok_or_else(|| limit_exceeded_error("PPTX table cell count overflowed".to_owned()))?;
    if next_total_cells > output.remaining_cells() {
        return Err(limit_exceeded_error(format!(
            "PPTX table cell count ({next_total_cells}) exceeded remaining document limit ({})",
            output.remaining_cells()
        )));
    }
    Ok((next_max_cols, next_total_cells))
}

fn push_pptx_table_cell(
    table: &mut ActiveTable,
    value: String,
    limits: SheetLimits,
    output: &OutputBudget,
) -> Result<(), ConvertError> {
    let Some(row_len) = table.current_row.as_ref().map(Vec::len) else {
        return Ok(());
    };
    let (next_max_cols, next_total_cells) = check_next_pptx_cell(table, row_len, limits, output)?;
    let next_text_bytes = table
        .text_bytes
        .checked_add(value.len())
        .ok_or_else(|| limit_exceeded_error("PPTX table text byte count overflowed".to_owned()))?;
    let max_bytes = output.remaining_output_bytes().min(limits.output_bytes);
    if next_text_bytes > max_bytes {
        return Err(limit_exceeded_error(format!(
            "PPTX table text ({next_text_bytes} bytes) exceeded output limit ({} bytes)",
            limits.output_bytes
        )));
    }
    table.max_cols = next_max_cols;
    table.total_cells = next_total_cells;
    table.text_bytes = next_text_bytes;
    if let Some(row) = table.current_row.as_mut() {
        row.push(value);
    }
    Ok(())
}

fn parse_pptx_slide_items(
    xml: &str,
    fallback_title: &str,
    limits: SheetLimits,
    output: &mut OutputBudget,
) -> Result<Vec<SectionItem>, ConvertError> {
    let mut reader = xml_reader(xml);
    let mut guard = XmlGuard::new(limits.xml_events, limits.xml_depth);
    let mut parser = PptxSlideParser::new(fallback_title, limits, output);

    loop {
        let event = next_xml_event(&mut reader, &mut guard)?;
        match &event {
            Event::Start(e) => parser.on_start(e)?,
            Event::Empty(e) => parser.on_empty(e)?,
            Event::End(e) => parser.on_end(e.local_name().as_ref())?,
            Event::Eof => break,
            _ => {
                if let Some(table) = parser.active_table.as_mut() {
                    if table.in_t {
                        let _ = append_xml_text_event(&event, &mut table.current_para)?;
                    }
                } else if let Some(shape) = parser.active_shape.as_mut()
                    && shape.in_t
                {
                    let _ = append_xml_text_event(&event, &mut shape.current_para)?;
                }
            }
        }
    }

    Ok(parser.items)
}

fn placeholder_role(kind: Option<&str>) -> ShapeRole {
    match kind {
        Some("title" | "ctrTitle") => ShapeRole::Title,
        Some("subTitle") => ShapeRole::Subtitle,
        Some("sldNum") => ShapeRole::SlideNumber,
        _ => ShapeRole::Body,
    }
}

fn push_shape_items(
    shape: ActiveShape,
    current_title: &mut Option<String>,
    items: &mut Vec<SectionItem>,
) {
    if shape.role == ShapeRole::SlideNumber || shape.paragraphs.is_empty() {
        return;
    }
    match shape.role {
        ShapeRole::Title => {
            let text = shape.paragraphs.join(" ");
            if current_title.is_none() {
                *current_title = Some(text.clone());
            }
            items.push(SectionItem::Heading { level: 2, text });
        }
        ShapeRole::Subtitle => {
            let text = shape.paragraphs.join(" ");
            items.push(SectionItem::Heading { level: 3, text });
        }
        ShapeRole::Body => {
            for para in shape.paragraphs {
                items.push(SectionItem::Paragraph(para));
            }
        }
        ShapeRole::SlideNumber => {}
    }
}

fn read_slide_notes(
    slide_path: &str,
    package: &mut BoundedZipPackage<'_>,
    budget: &mut ExpansionBudget,
    limits: SheetLimits,
) -> Result<Vec<String>, ConvertError> {
    let rels_path = slide_rels_path(slide_path);
    let Some(rels_xml) = package.read_xml_part(&rels_path, budget)? else {
        return Ok(Vec::new());
    };
    let rels =
        parse_ooxml_relationships(&rels_xml, slide_path, limits.xml_events, limits.xml_depth)?;
    let Some(notes_rel) = rels
        .iter()
        .find(|r| r.rel_type.to_ascii_lowercase().ends_with("/notesslide"))
    else {
        return Ok(Vec::new());
    };
    let Some(notes_xml) = package.read_xml_part(&notes_rel.target, budget)? else {
        return Ok(Vec::new());
    };
    parse_notes_paragraphs(&notes_xml, limits)
}

fn slide_rels_path(slide_path: &str) -> String {
    match slide_path.rsplit_once('/') {
        Some((dir, file)) => format!("{dir}/_rels/{file}.rels"),
        None => format!("_rels/{slide_path}.rels"),
    }
}

fn parse_notes_paragraphs(xml: &str, limits: SheetLimits) -> Result<Vec<String>, ConvertError> {
    let mut reader = xml_reader(xml);
    let mut guard = XmlGuard::new(limits.xml_events, limits.xml_depth);
    let mut notes = Vec::new();
    let mut active_shape: Option<ActiveShape> = None;

    loop {
        let event = next_xml_event(&mut reader, &mut guard)?;
        match &event {
            Event::Start(e) => match e.local_name().as_ref() {
                b"sp" => {
                    active_shape = Some(ActiveShape {
                        role: ShapeRole::Body,
                        in_tx_body: false,
                        in_para: false,
                        in_t: false,
                        current_para: String::new(),
                        paragraphs: Vec::new(),
                    });
                }
                b"ph" => {
                    if let Some(shape) = active_shape.as_mut() {
                        shape.role = placeholder_role(attr_local(e, b"type")?.as_deref());
                    }
                }
                b"txBody" => {
                    if let Some(shape) = active_shape.as_mut() {
                        shape.in_tx_body = true;
                    }
                }
                b"p" => {
                    if let Some(shape) = active_shape.as_mut()
                        && shape.in_tx_body
                    {
                        shape.in_para = true;
                        shape.current_para.clear();
                    }
                }
                b"t" => {
                    if let Some(shape) = active_shape.as_mut()
                        && shape.in_para
                    {
                        shape.in_t = true;
                    }
                }
                _ => {}
            },
            Event::Empty(e) => match e.local_name().as_ref() {
                b"ph" => {
                    if let Some(shape) = active_shape.as_mut() {
                        shape.role = placeholder_role(attr_local(e, b"type")?.as_deref());
                    }
                }
                b"br" => {
                    if let Some(shape) = active_shape.as_mut()
                        && shape.in_para
                    {
                        shape.current_para.push('\n');
                    }
                }
                _ => {}
            },
            Event::End(e) => match e.local_name().as_ref() {
                b"t" => {
                    if let Some(shape) = active_shape.as_mut() {
                        shape.in_t = false;
                    }
                }
                b"p" => {
                    if let Some(shape) = active_shape.as_mut()
                        && shape.in_para
                    {
                        let text = std::mem::take(&mut shape.current_para);
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            shape.paragraphs.push(trimmed.to_owned());
                        }
                        shape.in_para = false;
                        shape.in_t = false;
                    }
                }
                b"sp" => {
                    if let Some(shape) = active_shape.take()
                        && shape.role != ShapeRole::SlideNumber
                    {
                        notes.extend(shape.paragraphs);
                    }
                }
                _ => {}
            },
            Event::Eof => break,
            _ => {
                if let Some(shape) = active_shape.as_mut()
                    && shape.in_t
                {
                    let _ = append_xml_text_event(&event, &mut shape.current_para)?;
                }
            }
        }
    }

    Ok(notes)
}
