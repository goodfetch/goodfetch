//! Auxiliary `.docx` part parsers (`_rels/.rels`, `word/_rels/document.xml.rels`,
//! `docProps/core.xml`, `word/styles.xml`) and CFB encryption detection.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;

use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use zip::ZipArchive;

use crate::bounded_io::{
    ExpansionBudget, decode_xml_bounded, sanitize_archive_path, unreadable_document_error,
    xml_local_name,
};
use crate::convert_error::ConvertError;

use super::render::{
    WordDocumentBuilder, enter_xml_depth, heading_level_from_style_name, parse_dc_metadata_xml,
    read_zip_member_bounded,
};

const MAX_STYLE_INHERIT_DEPTH: usize = 16;

pub(super) fn detect_cfb_docx_error(bytes: &[u8], budget: &ExpansionBudget) -> ConvertError {
    if let Err(err) = super::doc_cfb::preflight_cfb_chains(bytes, budget) {
        return err;
    }
    if let Ok(comp) = cfb::OpenOptions::new()
        .max_buffer_size(64 * 1024)
        .open_with(Cursor::new(bytes))
        && (comp.is_stream("/EncryptionInfo") || comp.is_stream("/EncryptedPackage"))
    {
        return unreadable_document_error(
            "DOCX document is encrypted (OLE/MS-OFFCRYPTO package) and cannot be read without a key"
                .to_owned(),
        );
    }
    unreadable_document_error(
        "DOCX input has a CFB/OLE header instead of a valid OOXML ZIP archive".to_owned(),
    )
}

pub(super) fn resolve_main_document_path<R: std::io::Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    entries: &BTreeMap<String, usize>,
    budget: &mut ExpansionBudget,
) -> Result<String, ConvertError> {
    let default_path = "word/document.xml".to_owned();
    let Some(&rels_idx) = entries.get("_rels/.rels") else {
        return Ok(default_path);
    };
    let rels_bytes = read_zip_member_bounded(archive, rels_idx, budget, "DOCX")?;
    let rels_xml = decode_xml_bounded(&rels_bytes)?;
    let mut reader = Reader::from_str(&rels_xml.text);
    let mut depth = 0usize;

    loop {
        match reader.read_event() {
            Ok(Event::Start(ref e)) => {
                enter_xml_depth(&mut depth)?;
                if let Some(target) = office_document_rel_target(e)? {
                    return Ok(target);
                }
            }
            Ok(Event::Empty(ref e)) => {
                if let Some(target) = office_document_rel_target(e)? {
                    return Ok(target);
                }
            }
            Ok(Event::End(_)) => depth = depth.saturating_sub(1),
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => {
                return Err(unreadable_document_error(format!(
                    "DOCX `_rels/.rels` is malformed XML: {err}"
                )));
            }
        }
    }
    Ok(default_path)
}

struct InternalRelationship {
    rel_type: String,
    target: String,
}

fn parse_relationship_attrs(
    elem: &BytesStart<'_>,
) -> Result<Option<InternalRelationship>, ConvertError> {
    if xml_local_name(elem.name().as_ref()) != b"Relationship" {
        return Ok(None);
    }
    let mut rel_type = None;
    let mut target = None;
    let mut is_external = false;
    for attr in elem.attributes() {
        let attr = attr.map_err(|err| {
            unreadable_document_error(format!("DOCX relationship attribute error: {err}"))
        })?;
        let key = xml_local_name(attr.key.as_ref());
        let val = attr
            .normalized_value(XmlVersion::Implicit1_0)
            .map_err(|err| {
                unreadable_document_error(format!("DOCX relationship value error: {err}"))
            })?;
        match key {
            b"Type" => rel_type = Some(val.into_owned()),
            b"Target" => target = Some(val.into_owned()),
            b"TargetMode" if val.eq_ignore_ascii_case("External") => is_external = true,
            _ => {}
        }
    }
    if is_external {
        return Ok(None);
    }
    match (rel_type, target) {
        (Some(rel_type), Some(target)) => Ok(Some(InternalRelationship { rel_type, target })),
        _ => Ok(None),
    }
}

fn office_document_rel_target(elem: &BytesStart<'_>) -> Result<Option<String>, ConvertError> {
    let Some(rel) = parse_relationship_attrs(elem)? else {
        return Ok(None);
    };
    if !rel.rel_type.ends_with("/officeDocument") {
        return Ok(None);
    }
    let trimmed = rel.target.trim_start_matches('/');
    let clean = sanitize_archive_path(trimmed)?;
    Ok(Some(clean))
}

pub(super) fn read_document_internal_rels<R: std::io::Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    entries: &BTreeMap<String, usize>,
    document_path: &str,
    budget: &mut ExpansionBudget,
) -> Result<BTreeSet<String>, ConvertError> {
    let mut targets = BTreeSet::new();
    let (base_dir, file_name) = match document_path.rsplit_once('/') {
        Some((dir, name)) => (dir, name),
        None => ("", document_path),
    };
    let rels_path = if base_dir.is_empty() {
        format!("_rels/{file_name}.rels")
    } else {
        format!("{base_dir}/_rels/{file_name}.rels")
    };
    let Some(&rels_idx) = entries.get(&rels_path) else {
        return Ok(targets);
    };
    let rels_bytes = read_zip_member_bounded(archive, rels_idx, budget, "DOCX")?;
    let rels_xml = decode_xml_bounded(&rels_bytes)?;
    let mut reader = Reader::from_str(&rels_xml.text);
    let mut depth = 0usize;

    loop {
        match reader.read_event() {
            Ok(Event::Start(ref e)) => {
                enter_xml_depth(&mut depth)?;
                collect_supported_doc_rel(e, base_dir, &mut targets)?;
            }
            Ok(Event::Empty(ref e)) => {
                collect_supported_doc_rel(e, base_dir, &mut targets)?;
            }
            Ok(Event::End(_)) => depth = depth.saturating_sub(1),
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => {
                return Err(unreadable_document_error(format!(
                    "DOCX `{rels_path}` is malformed XML: {err}"
                )));
            }
        }
    }
    Ok(targets)
}

fn collect_supported_doc_rel(
    elem: &BytesStart<'_>,
    base_dir: &str,
    targets: &mut BTreeSet<String>,
) -> Result<(), ConvertError> {
    let Some(rel) = parse_relationship_attrs(elem)? else {
        return Ok(());
    };
    let is_text_part = rel.rel_type.ends_with("/footnotes")
        || rel.rel_type.ends_with("/endnotes")
        || rel.rel_type.ends_with("/header")
        || rel.rel_type.ends_with("/footer");
    if !is_text_part {
        return Ok(());
    }
    let joined = if rel.target.starts_with('/') {
        rel.target.trim_start_matches('/').to_owned()
    } else if base_dir.is_empty() {
        rel.target
    } else {
        format!("{base_dir}/{}", rel.target)
    };
    let clean = sanitize_archive_path(&joined)?;
    targets.insert(clean);
    Ok(())
}

pub(super) fn collect_extra_text_parts(
    entries: &BTreeMap<String, usize>,
    rel_targets: &BTreeSet<String>,
) -> Vec<String> {
    let mut out = BTreeSet::new();
    for target in rel_targets {
        if entries.contains_key(target) {
            out.insert(target.clone());
        }
    }
    for standard in ["word/footnotes.xml", "word/endnotes.xml"] {
        if entries.contains_key(standard) {
            out.insert(standard.to_owned());
        }
    }
    out.into_iter().collect()
}

pub(super) fn parse_core_properties(
    xml: &str,
    builder: &mut WordDocumentBuilder,
) -> Result<(), ConvertError> {
    parse_dc_metadata_xml(
        xml,
        "DOCX `docProps/core.xml`",
        |local| match local {
            b"title" => Some("title"),
            b"description" => Some("description"),
            b"creator" => Some("author"),
            b"subject" => Some("subject"),
            b"language" => Some("language"),
            _ => None,
        },
        builder,
    )
}

#[derive(Default)]
struct RawStyle {
    name: Option<String>,
    based_on: Option<String>,
    outline_lvl: Option<u8>,
}

pub(super) fn parse_styles(xml: &str) -> Result<BTreeMap<String, u8>, ConvertError> {
    let mut reader = Reader::from_str(xml);
    let mut depth = 0usize;
    let mut raw_styles: BTreeMap<String, RawStyle> = BTreeMap::new();
    let mut current_id: Option<String> = None;
    let mut current = RawStyle::default();

    loop {
        match reader.read_event() {
            Ok(Event::Start(ref e)) => {
                enter_xml_depth(&mut depth)?;
                let qname = e.name();
                let name = xml_local_name(qname.as_ref());
                if name == b"style" {
                    current_id = attr_val(e, b"styleId")?;
                    current = RawStyle::default();
                } else if current_id.is_some() {
                    apply_style_child(name, e, &mut current)?;
                }
            }
            Ok(Event::Empty(ref e)) => {
                if current_id.is_some() {
                    let qname = e.name();
                    apply_style_child(xml_local_name(qname.as_ref()), e, &mut current)?;
                }
            }
            Ok(Event::End(ref e)) => {
                depth = depth.saturating_sub(1);
                if xml_local_name(e.name().as_ref()) == b"style"
                    && let Some(id) = current_id.take()
                {
                    raw_styles.insert(id, std::mem::take(&mut current));
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => {
                return Err(unreadable_document_error(format!(
                    "DOCX `word/styles.xml` is malformed XML: {err}"
                )));
            }
        }
    }

    let mut resolved = BTreeMap::new();
    for id in raw_styles.keys() {
        if let Some(level) = resolve_style_heading(id, &raw_styles) {
            resolved.insert(id.clone(), level);
        }
    }
    Ok(resolved)
}

fn apply_style_child(
    name: &[u8],
    elem: &BytesStart<'_>,
    style: &mut RawStyle,
) -> Result<(), ConvertError> {
    match name {
        b"name" => style.name = attr_val(elem, b"val")?,
        b"basedOn" => style.based_on = attr_val(elem, b"val")?,
        b"outlineLvl" => {
            if let Some(val) = attr_val(elem, b"val")?
                && let Ok(lvl) = val.trim().parse::<u8>()
                && lvl < 9
            {
                style.outline_lvl = Some(lvl.saturating_add(1).min(6));
            }
        }
        _ => {}
    }
    Ok(())
}

fn resolve_style_heading(start_id: &str, styles: &BTreeMap<String, RawStyle>) -> Option<u8> {
    let mut cursor = Some(start_id);
    for _ in 0..MAX_STYLE_INHERIT_DEPTH {
        let id = cursor?;
        if let Some(level) = heading_level_from_style_name(id) {
            return Some(level);
        }
        let style = styles.get(id)?;
        if let Some(level) = style.outline_lvl {
            return Some(level);
        }
        if let Some(name) = &style.name
            && let Some(level) = heading_level_from_style_name(name)
        {
            return Some(level);
        }
        cursor = style.based_on.as_deref();
    }
    None
}

pub(super) fn attr_val(
    elem: &BytesStart<'_>,
    expected_local: &[u8],
) -> Result<Option<String>, ConvertError> {
    for attr in elem.attributes() {
        let attr = attr
            .map_err(|err| unreadable_document_error(format!("DOCX XML attribute error: {err}")))?;
        if xml_local_name(attr.key.as_ref()) == expected_local {
            let val = attr
                .normalized_value(XmlVersion::Implicit1_0)
                .map_err(|err| {
                    unreadable_document_error(format!("DOCX XML attribute value error: {err}"))
                })?;
            return Ok(Some(val.into_owned()));
        }
    }
    Ok(None)
}
