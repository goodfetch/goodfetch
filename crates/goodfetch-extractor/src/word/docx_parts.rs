//! Auxiliary `.docx` part parsers (`_rels/.rels`, `word/_rels/document.xml.rels`,
//! `word/styles.xml`) and CFB encryption detection.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

use crate::bounded_io::cfb::{CfbPreflightPolicy, preflight_cfb};
use crate::bounded_io::zip_xml::{BoundedZipPackage, attr_local, parse_ooxml_relationships};
use crate::bounded_io::{ExpansionBudget, unreadable_document_error, xml_local_name};
use crate::convert_error::ConvertError;

use super::render::{
    MAX_WORD_XML_EVENTS, MAX_XML_DEPTH, enter_xml_depth, heading_level_from_style_name,
};

const MAX_STYLE_INHERIT_DEPTH: usize = 16;

pub(super) fn detect_cfb_docx_error(bytes: &[u8], budget: &ExpansionBudget) -> ConvertError {
    if let Err(err) = preflight_cfb(
        bytes,
        CfbPreflightPolicy::cfb_permissive(budget.limits().max_entries),
    ) {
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

pub(super) fn resolve_main_document_path(
    package: &mut BoundedZipPackage<'_>,
    budget: &mut ExpansionBudget,
) -> Result<String, ConvertError> {
    let default_path = "word/document.xml".to_owned();
    let Some(rels_xml) = package.read_xml_part("_rels/.rels", budget)? else {
        return Ok(default_path);
    };
    let rels = parse_ooxml_relationships(&rels_xml, "", MAX_WORD_XML_EVENTS, MAX_XML_DEPTH)?;
    Ok(rels
        .into_iter()
        .find(|rel| rel.rel_type.ends_with("/officeDocument"))
        .map_or(default_path, |rel| rel.target))
}

pub(super) fn read_document_internal_rels(
    package: &mut BoundedZipPackage<'_>,
    document_path: &str,
    budget: &mut ExpansionBudget,
) -> Result<BTreeSet<String>, ConvertError> {
    let (base_dir, file_name) = match document_path.rsplit_once('/') {
        Some((dir, name)) => (dir, name),
        None => ("", document_path),
    };
    let rels_path = if base_dir.is_empty() {
        format!("_rels/{file_name}.rels")
    } else {
        format!("{base_dir}/_rels/{file_name}.rels")
    };
    let Some(rels_xml) = package.read_xml_part(&rels_path, budget)? else {
        return Ok(BTreeSet::new());
    };
    let rels =
        parse_ooxml_relationships(&rels_xml, document_path, MAX_WORD_XML_EVENTS, MAX_XML_DEPTH)?;
    let targets = rels
        .into_iter()
        .filter(|rel| {
            rel.rel_type.ends_with("/footnotes")
                || rel.rel_type.ends_with("/endnotes")
                || rel.rel_type.ends_with("/header")
                || rel.rel_type.ends_with("/footer")
        })
        .map(|rel| rel.target)
        .collect();
    Ok(targets)
}

pub(super) fn collect_extra_text_parts(
    package: &BoundedZipPackage<'_>,
    rel_targets: &BTreeSet<String>,
) -> Result<Vec<String>, ConvertError> {
    let mut out = BTreeSet::new();
    for target in rel_targets {
        if package.contains(target)? {
            out.insert(target.clone());
        }
    }
    for standard in ["word/footnotes.xml", "word/endnotes.xml"] {
        if package.contains(standard)? {
            out.insert(standard.to_owned());
        }
    }
    Ok(out.into_iter().collect())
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
                    current_id = attr_local(e, b"styleId")?;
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
        b"name" => style.name = attr_local(elem, b"val")?,
        b"basedOn" => style.based_on = attr_local(elem, b"val")?,
        b"outlineLvl" => {
            if let Some(val) = attr_local(elem, b"val")?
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
