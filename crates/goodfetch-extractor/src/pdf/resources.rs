//! Per-document PDF resource caches, font-encoding loaders, and Form `XObject`
//! lookup tables (spec #4755 / #4853).

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use lopdf::{Dictionary, Document, Object, ObjectId, Stream};

use super::ParseBudget;
use super::cmap::{MAX_PDF_CMAP_BYTES, PdfToUnicodeCMap};
use super::decompress::{ByteBudget, decompress_stream_bounded, is_limit_error};
use super::stream::limit_exceeded_error;
use super::text_decode::PdfFontEncoding;
use crate::convert_error::ConvertError;

/// Maximum distinct indirect/inline fonts resolved across one PDF document.
const MAX_PDF_FONTS: usize = 4_096;

/// Maximum distinct `/ToUnicode` `CMaps` parsed across one PDF document.
const MAX_PDF_CMAPS: usize = 512;

/// Maximum entries read from a single `/Font` or `/XObject` resource dictionary.
const MAX_PDF_RESOURCES_PER_DICT: usize = 4_096;

pub(super) type FontMap<'a> = BTreeMap<Vec<u8>, Rc<PdfFontEncoding<'a>>>;
pub(super) type XObjectMap = BTreeMap<Vec<u8>, ObjectId>;

#[derive(Clone)]
pub(super) struct CachedFormResources<'a> {
    pub(super) fonts: Rc<FontMap<'a>>,
    pub(super) xobjects: Rc<XObjectMap>,
}

/// Per-document caches so shared `/ToUnicode` `CMaps`, font encodings, Form
/// `XObject` streams, and Form `/Resources` overlays are decompressed and
/// parsed at most once across pages and nested invocations.
#[derive(Default)]
pub(super) struct DocumentCaches<'a> {
    tounicode_cmaps: HashMap<ObjectId, Option<Rc<PdfToUnicodeCMap>>>,
    tounicode_cmaps_parsed: usize,
    font_encodings: HashMap<ObjectId, Option<Rc<PdfFontEncoding<'a>>>>,
    fonts_parsed: usize,
    pub(super) form_streams: HashMap<ObjectId, Result<Rc<Vec<u8>>, String>>,
    pub(super) form_resources: HashMap<ObjectId, CachedFormResources<'a>>,
}

pub(super) fn load_page_font_encodings<'a>(
    doc: &'a Document,
    page_id: ObjectId,
    budget: &mut ParseBudget,
    caches: &mut DocumentCaches<'a>,
) -> Result<FontMap<'a>, ConvertError> {
    let mut out = BTreeMap::new();
    let Ok((maybe_dict, resource_ids)) = doc.get_page_resources(page_id) else {
        return Ok(out);
    };
    if let Some(dict) = maybe_dict {
        load_dict_font_encodings_into(doc, dict, budget, caches, &mut out)?;
    }
    for id in resource_ids {
        if let Ok(dict) = doc.get_dictionary(id) {
            load_dict_font_encodings_into(doc, dict, budget, caches, &mut out)?;
        }
    }
    Ok(out)
}

pub(super) fn load_dict_font_encodings<'a>(
    doc: &'a Document,
    resources: &'a Dictionary,
    budget: &mut ParseBudget,
    caches: &mut DocumentCaches<'a>,
) -> Result<FontMap<'a>, ConvertError> {
    let mut out = BTreeMap::new();
    load_dict_font_encodings_into(doc, resources, budget, caches, &mut out)?;
    Ok(out)
}

fn load_dict_font_encodings_into<'a>(
    doc: &'a Document,
    resources: &'a Dictionary,
    budget: &mut ParseBudget,
    caches: &mut DocumentCaches<'a>,
    out: &mut FontMap<'a>,
) -> Result<(), ConvertError> {
    let Ok(font_obj) = resources.get(b"Font") else {
        return Ok(());
    };
    let Ok(font_dict) = resolve_dictionary(doc, font_obj) else {
        return Ok(());
    };
    if font_dict.len() > MAX_PDF_RESOURCES_PER_DICT {
        return Err(limit_exceeded_error(format!(
            "PDF /Font resource dictionary has {} entries, exceeding the {MAX_PDF_RESOURCES_PER_DICT}-entry limit",
            font_dict.len()
        )));
    }
    for (name, entry) in font_dict {
        if out.contains_key(name) {
            continue;
        }
        budget.charge_resource_entries(1)?;
        let resolved = match entry {
            Object::Reference(font_id) => {
                if let Some(cached) = caches.font_encodings.get(font_id) {
                    cached.clone()
                } else {
                    if caches.fonts_parsed >= MAX_PDF_FONTS {
                        return Err(limit_exceeded_error(format!(
                            "PDF distinct fonts exceeded {MAX_PDF_FONTS} limit"
                        )));
                    }
                    caches.fonts_parsed += 1;
                    let loaded = match doc.get_dictionary(*font_id) {
                        Ok(dict) => load_single_font_encoding(doc, dict, budget, caches)?,
                        Err(_) => None,
                    };
                    caches.font_encodings.insert(*font_id, loaded.clone());
                    loaded
                }
            }
            Object::Dictionary(dict) => {
                if caches.fonts_parsed >= MAX_PDF_FONTS {
                    return Err(limit_exceeded_error(format!(
                        "PDF distinct fonts exceeded {MAX_PDF_FONTS} limit"
                    )));
                }
                caches.fonts_parsed += 1;
                load_single_font_encoding(doc, dict, budget, caches)?
            }
            _ => None,
        };
        if let Some(encoding) = resolved {
            out.insert(name.clone(), encoding);
        }
    }
    Ok(())
}

/// Resolves a font dictionary's encoding.
///
/// When `/ToUnicode` is present, decompresses it ONCE via
/// [`decompress_stream_bounded`], parses it with [`PdfToUnicodeCMap`] (zero
/// reverse map), and caches it by `/ToUnicode` stream [`ObjectId`] across both
/// indirect and inline font dictionaries. Only delegates to `lopdf`'s built-in
/// font encoding resolver when `/ToUnicode` is absent.
fn load_single_font_encoding<'a>(
    doc: &'a Document,
    font_dict: &'a Dictionary,
    budget: &mut ParseBudget,
    caches: &mut DocumentCaches<'a>,
) -> Result<Option<Rc<PdfFontEncoding<'a>>>, ConvertError> {
    if let Ok(to_unicode_obj) = font_dict.get(b"ToUnicode") {
        let cmap = match to_unicode_obj {
            Object::Reference(cmap_id) => {
                if let Some(cached) = caches.tounicode_cmaps.get(cmap_id) {
                    cached.clone()
                } else {
                    if caches.tounicode_cmaps_parsed >= MAX_PDF_CMAPS {
                        return Err(limit_exceeded_error(format!(
                            "PDF distinct ToUnicode CMaps exceeded {MAX_PDF_CMAPS} limit"
                        )));
                    }
                    caches.tounicode_cmaps_parsed += 1;
                    let parsed = match doc.get_object(*cmap_id) {
                        Ok(Object::Stream(stream)) => parse_tounicode_stream(stream, budget)?,
                        _ => None,
                    };
                    caches.tounicode_cmaps.insert(*cmap_id, parsed.clone());
                    parsed
                }
            }
            Object::Stream(stream) => {
                if caches.tounicode_cmaps_parsed >= MAX_PDF_CMAPS {
                    return Err(limit_exceeded_error(format!(
                        "PDF distinct ToUnicode CMaps exceeded {MAX_PDF_CMAPS} limit"
                    )));
                }
                caches.tounicode_cmaps_parsed += 1;
                parse_tounicode_stream(stream, budget)?
            }
            _ => None,
        };
        if let Some(cmap) = cmap {
            return Ok(Some(Rc::new(PdfFontEncoding::ToUnicode(cmap))));
        }
        // Do not call `font_dict.get_font_encoding_with_limit` when `/ToUnicode`
        // was present but unreadable: `lopdf` would re-decompress and parse the
        // untrusted CMap stream.
        return Ok(None);
    }

    let limit = budget.remaining();
    match font_dict.get_font_encoding_with_limit(doc, limit) {
        Ok(encoding) => Ok(Some(Rc::new(PdfFontEncoding::Builtin(Rc::new(encoding))))),
        Err(err) if is_limit_error(&err) => Err(limit_exceeded_error(format!(
            "PDF font encoding stream exceeded limit: {err}"
        ))),
        Err(_) => Ok(None),
    }
}

fn parse_tounicode_stream(
    stream: &Stream,
    budget: &mut ParseBudget,
) -> Result<Option<Rc<PdfToUnicodeCMap>>, ConvertError> {
    match decompress_stream_bounded(stream, budget, MAX_PDF_CMAP_BYTES)? {
        Ok(bytes) => {
            let cmap = PdfToUnicodeCMap::parse(&bytes)?;
            Ok(Some(Rc::new(cmap)))
        }
        Err(_) => Ok(None),
    }
}

pub(super) fn collect_page_xobjects(
    doc: &Document,
    page_id: ObjectId,
    budget: &mut ParseBudget,
) -> Result<XObjectMap, ConvertError> {
    let mut map = BTreeMap::new();
    let Ok((maybe_dict, resource_ids)) = doc.get_page_resources(page_id) else {
        return Ok(map);
    };
    if let Some(dict) = maybe_dict {
        collect_xobjects_from_resources(doc, dict, budget, &mut map)?;
    }
    for id in resource_ids {
        if let Ok(dict) = doc.get_dictionary(id) {
            collect_xobjects_from_resources(doc, dict, budget, &mut map)?;
        }
    }
    Ok(map)
}

pub(super) fn collect_xobjects_from_resources(
    doc: &Document,
    resources: &Dictionary,
    budget: &mut ParseBudget,
    out: &mut XObjectMap,
) -> Result<(), ConvertError> {
    let Ok(xobj) = resources.get(b"XObject") else {
        return Ok(());
    };
    let Ok(xobj_dict) = resolve_dictionary(doc, xobj) else {
        return Ok(());
    };
    if xobj_dict.len() > MAX_PDF_RESOURCES_PER_DICT {
        return Err(limit_exceeded_error(format!(
            "PDF /XObject resource dictionary has {} entries, exceeding the {MAX_PDF_RESOURCES_PER_DICT}-entry limit",
            xobj_dict.len()
        )));
    }
    for (name, value) in xobj_dict {
        if out.contains_key(name) {
            continue;
        }
        budget.charge_resource_entries(1)?;
        if let Ok(id) = value.as_reference() {
            out.insert(name.clone(), id);
        }
    }
    Ok(())
}

pub(super) fn resolve_dictionary<'a>(
    doc: &'a Document,
    obj: &'a Object,
) -> Result<&'a Dictionary, ()> {
    match obj {
        Object::Dictionary(dict) => Ok(dict),
        Object::Reference(id) => doc.get_dictionary(*id).map_err(|_| ()),
        _ => Err(()),
    }
}

pub(super) fn lookup_font<'a, 'b>(
    stack: &'b [Rc<FontMap<'a>>],
    name: &[u8],
) -> Option<&'b PdfFontEncoding<'a>> {
    for map in stack.iter().rev() {
        if let Some(enc) = map.get(name) {
            return Some(enc.as_ref());
        }
    }
    None
}

pub(super) fn lookup_xobject(stack: &[Rc<XObjectMap>], name: &[u8]) -> Option<ObjectId> {
    for map in stack.iter().rev() {
        if let Some(&id) = map.get(name) {
            return Some(id);
        }
    }
    None
}
