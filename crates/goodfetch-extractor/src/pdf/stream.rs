//! Bounded streaming PDF content-stream interpreter, cached resource scopes,
//! and incremental text decoding (spec #4755 / #4853).

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use goodfetch_protocol::convert::ConvertInvalidReason;
use lopdf::{Dictionary, Document, Encoding, Object, ObjectId, Stream};

use super::cmap::{MAX_PDF_CMAP_BYTES, PdfToUnicodeCMap};
use super::decompress::{ByteBudget, decompress_stream_bounded, is_limit_error};
use super::{MAX_PDF_OUTPUT_BYTES, ParseBudget};
use crate::convert_error::ConvertError;

/// Maximum Form `XObject` nesting depth while walking a page content stream.
const MAX_XOBJECT_DEPTH: usize = 8;

/// Default page height in PDF points (US Letter) when MediaBox/CropBox is absent.
const DEFAULT_PAGE_HEIGHT_PT: f64 = 792.0;

/// Per-page decompressed content-stream ceiling (16 MiB).
const MAX_PDF_PAGE_CONTENT_BYTES: usize = 16 * 1024 * 1024;

/// Maximum `/Contents` stream entries allowed on a single page.
const MAX_PDF_CONTENTS_PER_PAGE: usize = 1_024;

/// Maximum operands accumulated for a single content-stream operator (including
/// elements inside operand arrays).
const MAX_PDF_OPERANDS_PER_OP: usize = 16_384;

/// Maximum nesting depth for arrays or dictionaries inside a content stream.
const MAX_CONTENT_NESTING_DEPTH: usize = 8;

/// Maximum distinct indirect/inline fonts resolved across one PDF document.
const MAX_PDF_FONTS: usize = 4_096;

/// Maximum distinct `/ToUnicode` CMaps parsed across one PDF document.
const MAX_PDF_CMAPS: usize = 512;

/// Maximum entries read from a single `/Font` or `/XObject` resource dictionary.
const MAX_PDF_RESOURCES_PER_DICT: usize = 4_096;

/// Chunk size for incremental single-byte text decoding so oversized strings
/// abort promptly against `ParseBudget`.
const DECODE_CHUNK_BYTES: usize = 4_096;

/// Resolved font decoder: either our bounded forward-only `/ToUnicode` CMap or
/// a `lopdf` built-in/Differences encoding (used only when `/ToUnicode` is absent).
pub(super) enum PdfFontEncoding<'a> {
    ToUnicode(Rc<PdfToUnicodeCMap>),
    Builtin(Rc<Encoding<'a>>),
}

type FontMap<'a> = BTreeMap<Vec<u8>, Rc<PdfFontEncoding<'a>>>;
type XObjectMap = BTreeMap<Vec<u8>, ObjectId>;

#[derive(Clone)]
struct CachedFormResources<'a> {
    fonts: Rc<FontMap<'a>>,
    xobjects: Rc<XObjectMap>,
}

/// Per-document caches so shared `/ToUnicode` CMaps, font encodings, Form
/// `XObject` streams, and Form `/Resources` overlays are decompressed and
/// parsed at most once across pages and nested invocations.
#[derive(Default)]
pub(super) struct DocumentCaches<'a> {
    tounicode_cmaps: HashMap<ObjectId, Option<Rc<PdfToUnicodeCMap>>>,
    tounicode_cmaps_parsed: usize,
    font_encodings: HashMap<ObjectId, Option<Rc<PdfFontEncoding<'a>>>>,
    fonts_parsed: usize,
    form_streams: HashMap<ObjectId, Result<Rc<Vec<u8>>, String>>,
    form_resources: HashMap<ObjectId, CachedFormResources<'a>>,
}

#[derive(Clone, Debug)]
pub(super) struct TextSpan {
    pub(super) x_pt: f64,
    pub(super) top_y_pt: f64,
    pub(super) width_pt: f64,
    pub(super) font_size_pt: f64,
    pub(super) text: String,
}

pub(super) enum RawPageOutcome {
    Parsed {
        spans: Vec<TextSpan>,
        has_visual_content: bool,
    },
    Unreadable(String),
}

pub(super) fn extract_raw_page<'a>(
    doc: &'a Document,
    page_id: ObjectId,
    budget: &mut ParseBudget,
    caches: &mut DocumentCaches<'a>,
) -> Result<RawPageOutcome, ConvertError> {
    let Ok(page_dict) = doc.get_dictionary(page_id) else {
        return Ok(RawPageOutcome::Unreadable(
            "page dictionary is missing or invalid".to_owned(),
        ));
    };

    let page_height = page_height_pt(doc, page_dict);
    let content_bytes = match read_page_contents_strict(doc, page_dict, budget)? {
        Ok(bytes) => bytes,
        Err(detail) => return Ok(RawPageOutcome::Unreadable(detail)),
    };

    if content_bytes.is_empty() {
        return Ok(RawPageOutcome::Parsed {
            spans: Vec::new(),
            has_visual_content: false,
        });
    }

    let font_encodings = Rc::new(load_page_font_encodings(doc, page_id, budget, caches)?);
    let xobjects = Rc::new(collect_page_xobjects(doc, page_id, budget)?);

    let mut ctx = StreamInterpreter {
        doc,
        page_height,
        budget,
        caches,
        spans: Vec::new(),
        has_visual_content: false,
        depth: 0,
    };

    let mut font_stack = vec![font_encodings];
    let mut xobject_stack = vec![xobjects];

    if let Err(detail) = ctx.interpret_bytes(
        &content_bytes,
        &mut font_stack,
        &mut xobject_stack,
        Matrix::IDENTITY,
    )? {
        return Ok(RawPageOutcome::Unreadable(detail));
    }

    Ok(RawPageOutcome::Parsed {
        spans: ctx.spans,
        has_visual_content: ctx.has_visual_content,
    })
}

enum ContentSource<'a> {
    Indirect(ObjectId),
    Inline(&'a Stream),
}

/// Strictly decompresses all `/Contents` streams of a page in exact declared
/// order, charging every stage and separator byte against `budget`.
fn read_page_contents_strict(
    doc: &Document,
    page_dict: &Dictionary,
    budget: &mut ParseBudget,
) -> Result<Result<Vec<u8>, String>, ConvertError> {
    let Ok(contents_obj) = page_dict.get(b"Contents") else {
        return Ok(Ok(Vec::new()));
    };

    let mut sources: Vec<ContentSource<'_>> = Vec::new();
    match contents_obj {
        Object::Reference(id) => match doc.get_object(*id) {
            Ok(Object::Stream(_)) => sources.push(ContentSource::Indirect(*id)),
            Ok(Object::Array(items)) => {
                if items.len() > MAX_PDF_CONTENTS_PER_PAGE {
                    return Err(limit_exceeded_error(format!(
                        "PDF page /Contents array has {} entries, exceeding the {MAX_PDF_CONTENTS_PER_PAGE}-entry limit",
                        items.len()
                    )));
                }
                for item in items {
                    match item {
                        Object::Reference(sid) => sources.push(ContentSource::Indirect(*sid)),
                        Object::Stream(stream) => sources.push(ContentSource::Inline(stream)),
                        _ => {
                            return Ok(Err(
                                "page /Contents array holds a non-stream entry".to_owned()
                            ));
                        }
                    }
                }
            }
            Ok(Object::Null) => return Ok(Ok(Vec::new())),
            _ => {
                return Ok(Err(
                    "page /Contents reference does not resolve to a stream".to_owned()
                ));
            }
        },
        Object::Array(items) => {
            if items.len() > MAX_PDF_CONTENTS_PER_PAGE {
                return Err(limit_exceeded_error(format!(
                    "PDF page /Contents array has {} entries, exceeding the {MAX_PDF_CONTENTS_PER_PAGE}-entry limit",
                    items.len()
                )));
            }
            for item in items {
                match item {
                    Object::Reference(sid) => sources.push(ContentSource::Indirect(*sid)),
                    Object::Stream(stream) => sources.push(ContentSource::Inline(stream)),
                    _ => {
                        return Ok(Err(
                            "page /Contents array holds a non-stream entry".to_owned()
                        ));
                    }
                }
            }
        }
        Object::Stream(stream) => sources.push(ContentSource::Inline(stream)),
        Object::Null => return Ok(Ok(Vec::new())),
        _ => return Ok(Err("page /Contents has an unsupported type".to_owned())),
    }

    budget.charge_contents_entries(sources.len())?;

    let mut combined = Vec::new();
    for source in sources {
        let stream = match source {
            ContentSource::Indirect(sid) => {
                let Ok(Object::Stream(stream)) = doc.get_object(sid) else {
                    return Ok(Err(format!(
                        "page content stream object {} {} is missing or invalid",
                        sid.0, sid.1
                    )));
                };
                stream
            }
            ContentSource::Inline(stream) => stream,
        };

        let remaining_page = MAX_PDF_PAGE_CONTENT_BYTES.saturating_sub(combined.len());
        match decompress_stream_bounded(stream, budget, remaining_page)? {
            Ok(data) => {
                if !combined.is_empty() {
                    if combined.len() >= MAX_PDF_PAGE_CONTENT_BYTES {
                        return Err(limit_exceeded_error(format!(
                            "PDF page content stream exceeded {MAX_PDF_PAGE_CONTENT_BYTES}-byte per-page limit"
                        )));
                    }
                    budget.charge_decompressed(1)?;
                    combined.push(b'\n');
                }
                if combined.len().saturating_add(data.len()) > MAX_PDF_PAGE_CONTENT_BYTES {
                    return Err(limit_exceeded_error(format!(
                        "PDF page content stream exceeded {MAX_PDF_PAGE_CONTENT_BYTES}-byte per-page limit"
                    )));
                }
                combined.extend_from_slice(&data);
            }
            Err(detail) => return Ok(Err(detail)),
        }
    }

    Ok(Ok(combined))
}

fn load_page_font_encodings<'a>(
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

fn load_dict_font_encodings<'a>(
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

fn collect_page_xobjects(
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

fn collect_xobjects_from_resources(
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

fn page_height_pt(doc: &Document, page_dict: &Dictionary) -> f64 {
    for key in [b"CropBox".as_slice(), b"MediaBox".as_slice()] {
        if let Some(height) = box_height_pt(doc, page_dict, key) {
            return height;
        }
    }
    // Check inherited MediaBox from parent /Pages tree.
    let mut current = page_dict;
    for _ in 0..16 {
        let Ok(parent_ref) = current.get(b"Parent").and_then(Object::as_reference) else {
            break;
        };
        let Ok(parent_dict) = doc.get_dictionary(parent_ref) else {
            break;
        };
        if let Some(height) = box_height_pt(doc, parent_dict, b"MediaBox") {
            return height;
        }
        current = parent_dict;
    }
    DEFAULT_PAGE_HEIGHT_PT
}

fn box_height_pt(doc: &Document, dict: &Dictionary, key: &[u8]) -> Option<f64> {
    let obj = dict.get(key).ok()?;
    let arr = match obj {
        Object::Array(arr) => arr,
        Object::Reference(id) => doc.get_object(*id).ok()?.as_array().ok()?,
        _ => return None,
    };
    if arr.len() != 4 {
        return None;
    }
    let y0 = obj_as_f64(&arr[1])?;
    let y1 = obj_as_f64(&arr[3])?;
    let height = (y1 - y0).abs();
    (height > 1.0 && height.is_finite()).then_some(height)
}

fn obj_as_f64(obj: &Object) -> Option<f64> {
    match obj {
        Object::Integer(v) => Some(f64::from(i32::try_from(*v).unwrap_or(0))),
        Object::Real(v) if v.is_finite() => Some(*v),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug)]
struct Matrix {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    e: f64,
    f: f64,
}

impl Matrix {
    const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    fn is_finite(self) -> bool {
        self.a.is_finite()
            && self.b.is_finite()
            && self.c.is_finite()
            && self.d.is_finite()
            && self.e.is_finite()
            && self.f.is_finite()
    }

    fn from_content_operands(ops: &[ContentOperand]) -> Option<Self> {
        if ops.len() < 6 {
            return None;
        }
        let m = Self {
            a: ops[0].as_f64()?,
            b: ops[1].as_f64()?,
            c: ops[2].as_f64()?,
            d: ops[3].as_f64()?,
            e: ops[4].as_f64()?,
            f: ops[5].as_f64()?,
        };
        m.is_finite().then_some(m)
    }

    fn from_lopdf_array(ops: &[Object]) -> Option<Self> {
        if ops.len() < 6 {
            return None;
        }
        let m = Self {
            a: obj_as_f64(&ops[0])?,
            b: obj_as_f64(&ops[1])?,
            c: obj_as_f64(&ops[2])?,
            d: obj_as_f64(&ops[3])?,
            e: obj_as_f64(&ops[4])?,
            f: obj_as_f64(&ops[5])?,
        };
        m.is_finite().then_some(m)
    }

    fn try_mul(self, rhs: Self) -> Option<Self> {
        let product = Self {
            a: self.a * rhs.a + self.b * rhs.c,
            b: self.a * rhs.b + self.b * rhs.d,
            c: self.c * rhs.a + self.d * rhs.c,
            d: self.c * rhs.b + self.d * rhs.d,
            e: self.e * rhs.a + self.f * rhs.c + rhs.e,
            f: self.e * rhs.b + self.f * rhs.d + rhs.f,
        };
        product.is_finite().then_some(product)
    }

    fn translate(tx: f64, ty: f64) -> Self {
        Self {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            e: tx,
            f: ty,
        }
    }

    fn scale_y(self) -> f64 {
        let s = self.c.hypot(self.d);
        if s > 0.001 && s.is_finite() { s } else { 1.0 }
    }
}

#[derive(Clone)]
struct GraphicsState {
    ctm: Matrix,
    font_name: Option<Vec<u8>>,
    font_size: f64,
    leading: f64,
    horizontal_scale: f64,
}

impl GraphicsState {
    const fn new(ctm: Matrix) -> Self {
        Self {
            ctm,
            font_name: None,
            font_size: 12.0,
            leading: 0.0,
            horizontal_scale: 1.0,
        }
    }
}

/// Compact content-stream operand parsed incrementally without buffering a full
/// `lopdf::content::Content` AST.
enum ContentOperand {
    Number(f64),
    Name(Vec<u8>),
    String(Vec<u8>),
    Array(Vec<ContentOperand>),
    Other,
}

impl ContentOperand {
    fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(v) if v.is_finite() => Some(*v),
            _ => None,
        }
    }

    fn as_name(&self) -> Option<&[u8]> {
        match self {
            Self::Name(name) => Some(name.as_slice()),
            _ => None,
        }
    }
}

struct StreamInterpreter<'a, 'b, 'c> {
    doc: &'a Document,
    page_height: f64,
    budget: &'b mut ParseBudget,
    caches: &'c mut DocumentCaches<'a>,
    spans: Vec<TextSpan>,
    has_visual_content: bool,
    depth: usize,
}

impl<'a> StreamInterpreter<'a, '_, '_> {
    /// Streams PDF content-stream tokens directly from `bytes` into a small
    /// reusable operand buffer, enforcing per-op operand caps, aggregate token
    /// & operation caps, and zero-decompression inline image skipping (`BI..EI`).
    fn interpret_bytes(
        &mut self,
        bytes: &[u8],
        font_stack: &mut Vec<Rc<FontMap<'a>>>,
        xobject_stack: &mut Vec<Rc<XObjectMap>>,
        initial_ctm: Matrix,
    ) -> Result<Result<(), String>, ConvertError> {
        let mut stack: Vec<GraphicsState> = Vec::new();
        let mut gs = GraphicsState::new(initial_ctm);
        let mut tm = Matrix::IDENTITY;
        let mut tlm = Matrix::IDENTITY;

        let mut operands: Vec<ContentOperand> = Vec::new();
        let mut op_operand_count = 0usize;
        let mut pos = 0usize;
        let len = bytes.len();

        while pos < len {
            pos = skip_ws_and_comments(bytes, pos);
            if pos >= len {
                break;
            }

            let b = bytes[pos];
            match b {
                b'(' => {
                    self.budget.charge_tokens(1)?;
                    let (raw, next_pos) = parse_literal_string(bytes, pos);
                    pos = next_pos;
                    push_operand(
                        &mut operands,
                        &mut op_operand_count,
                        ContentOperand::String(raw),
                    )?;
                }
                b'<' if pos + 1 < len && bytes[pos + 1] == b'<' => {
                    pos = skip_inline_dict(bytes, pos, self.budget)?;
                    push_operand(&mut operands, &mut op_operand_count, ContentOperand::Other)?;
                }
                b'<' => {
                    self.budget.charge_tokens(1)?;
                    let (raw, next_pos) = parse_hex_string(bytes, pos);
                    pos = next_pos;
                    push_operand(
                        &mut operands,
                        &mut op_operand_count,
                        ContentOperand::String(raw),
                    )?;
                }
                b'[' => {
                    self.budget.charge_tokens(1)?;
                    let (arr, next_pos) =
                        parse_array(bytes, pos, 1, self.budget, &mut op_operand_count)?;
                    pos = next_pos;
                    push_operand(
                        &mut operands,
                        &mut op_operand_count,
                        ContentOperand::Array(arr),
                    )?;
                }
                b'/' => {
                    self.budget.charge_tokens(1)?;
                    let (name, next_pos) = parse_name(bytes, pos);
                    pos = next_pos;
                    push_operand(
                        &mut operands,
                        &mut op_operand_count,
                        ContentOperand::Name(name),
                    )?;
                }
                b']' | b'>' | b')' | b'{' | b'}' => {
                    self.budget.charge_tokens(1)?;
                    pos += 1;
                }
                _ => {
                    self.budget.charge_tokens(1)?;
                    let start = pos;
                    pos = scan_regular_token_end(bytes, pos);
                    let token = &bytes[start..pos];

                    if let Some(num) = parse_pdf_number(token) {
                        let opnd = if num.is_finite() {
                            ContentOperand::Number(num)
                        } else {
                            ContentOperand::Other
                        };
                        push_operand(&mut operands, &mut op_operand_count, opnd)?;
                        continue;
                    }
                    if matches!(token, b"true" | b"false" | b"null") {
                        push_operand(&mut operands, &mut op_operand_count, ContentOperand::Other)?;
                        continue;
                    }

                    // Keyword operator: charge operation BEFORE executing.
                    self.budget.charge_operations(1)?;

                    if token == b"BI" {
                        self.has_visual_content = true;
                        operands.clear();
                        op_operand_count = 0;
                        pos = skip_inline_image_without_decompression(bytes, pos, self.budget)?;
                        continue;
                    }

                    if let Err(detail) = self.execute_operator(
                        token,
                        &operands,
                        &mut stack,
                        &mut gs,
                        &mut tm,
                        &mut tlm,
                        font_stack,
                        xobject_stack,
                    )? {
                        return Ok(Err(detail));
                    }

                    operands.clear();
                    op_operand_count = 0;
                }
            }
        }

        Ok(Ok(()))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "operator dispatch mutates graphics/text state and resource stacks in place"
    )]
    fn execute_operator(
        &mut self,
        operator: &[u8],
        operands: &[ContentOperand],
        stack: &mut Vec<GraphicsState>,
        gs: &mut GraphicsState,
        tm: &mut Matrix,
        tlm: &mut Matrix,
        font_stack: &mut Vec<Rc<FontMap<'a>>>,
        xobject_stack: &mut Vec<Rc<XObjectMap>>,
    ) -> Result<Result<(), String>, ConvertError> {
        match operator {
            b"q" => {
                if stack.len() < 64 {
                    stack.push(gs.clone());
                }
            }
            b"Q" => {
                if let Some(prev) = stack.pop() {
                    *gs = prev;
                }
            }
            b"cm" => {
                if let Some(m) = Matrix::from_content_operands(operands)
                    && let Some(next) = m.try_mul(gs.ctm)
                {
                    gs.ctm = next;
                }
            }
            b"BT" => {
                *tm = Matrix::IDENTITY;
                *tlm = Matrix::IDENTITY;
            }
            b"Tf" | b"TL" | b"Tz" | b"Tm" | b"Td" | b"TD" | b"T*" => {
                apply_text_state_operator(operator, operands, gs, tm, tlm);
            }
            b"Tj" | b"'" | b"\"" | b"TJ" => {
                self.apply_text_show_operator(operator, operands, gs, tm, tlm, font_stack)?;
            }
            b"Do" => {
                if let Some(name) = operands.first().and_then(ContentOperand::as_name)
                    && let Some(xobj_id) = lookup_xobject(xobject_stack, name)
                    && let Err(detail) =
                        self.invoke_xobject(xobj_id, gs.ctm, font_stack, xobject_stack)?
                {
                    return Ok(Err(detail));
                }
            }
            b"BI" | b"ID" | b"EI" | b"S" | b"s" | b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b"
            | b"b*" | b"sh" => {
                self.has_visual_content = true;
            }
            _ => {}
        }
        Ok(Ok(()))
    }

    fn apply_text_show_operator(
        &mut self,
        operator: &[u8],
        operands: &[ContentOperand],
        gs: &GraphicsState,
        tm: &mut Matrix,
        tlm: &mut Matrix,
        font_stack: &[Rc<FontMap<'a>>],
    ) -> Result<(), ConvertError> {
        let limit = self.budget.remaining_raw_text();
        let font_enc = gs
            .font_name
            .as_deref()
            .and_then(|name| lookup_font(font_stack, name));

        match operator {
            b"Tj" => {
                if let Some(ContentOperand::String(bytes)) = operands.first() {
                    let mut decoded = String::new();
                    decode_pdf_text_bounded(bytes, font_enc, &mut decoded, limit)?;
                    self.push_span(gs, tm, decoded)?;
                }
            }
            b"'" => {
                if let Some(next) = Matrix::translate(0.0, -gs.leading).try_mul(*tlm) {
                    *tlm = next;
                    *tm = next;
                }
                if let Some(ContentOperand::String(bytes)) = operands.first() {
                    let mut decoded = String::new();
                    decode_pdf_text_bounded(bytes, font_enc, &mut decoded, limit)?;
                    self.push_span(gs, tm, decoded)?;
                }
            }
            b"\"" => {
                if let Some(next) = Matrix::translate(0.0, -gs.leading).try_mul(*tlm) {
                    *tlm = next;
                    *tm = next;
                }
                if let Some(ContentOperand::String(bytes)) = operands.get(2) {
                    let mut decoded = String::new();
                    decode_pdf_text_bounded(bytes, font_enc, &mut decoded, limit)?;
                    self.push_span(gs, tm, decoded)?;
                }
            }
            b"TJ" => {
                if let Some(ContentOperand::Array(items)) = operands.first() {
                    let text = decode_tj_array_bounded(items, font_enc, limit)?;
                    self.push_span(gs, tm, text)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn push_span(
        &mut self,
        gs: &GraphicsState,
        tm: &mut Matrix,
        text: String,
    ) -> Result<(), ConvertError> {
        if text.is_empty() {
            return Ok(());
        }
        self.budget.charge_span(text.len())?;

        let world = tm.try_mul(gs.ctm).unwrap_or(Matrix::IDENTITY);
        let eff_size = (gs.font_size * world.scale_y()).clamp(1.0, 200.0);
        let char_count = f64::from(u32::try_from(text.chars().count()).unwrap_or(u32::MAX));
        let est_width = (char_count * eff_size * 0.52 * gs.horizontal_scale).max(1.0);
        let top_y = (self.page_height - world.f).max(0.0);

        if world.e.is_finite() && top_y.is_finite() && est_width.is_finite() {
            self.spans.push(TextSpan {
                x_pt: world.e,
                top_y_pt: top_y,
                width_pt: est_width,
                font_size_pt: eff_size,
                text,
            });
        }

        // Advance text matrix horizontally by estimated advance in text space.
        let advance_text_space = char_count * gs.font_size * 0.52 * gs.horizontal_scale;
        let next_e = tm.e + advance_text_space * tm.a;
        let next_f = tm.f + advance_text_space * tm.b;
        if next_e.is_finite() && next_f.is_finite() {
            tm.e = next_e;
            tm.f = next_f;
        }
        Ok(())
    }

    fn invoke_xobject(
        &mut self,
        xobj_id: ObjectId,
        ctm: Matrix,
        font_stack: &mut Vec<Rc<FontMap<'a>>>,
        xobject_stack: &mut Vec<Rc<XObjectMap>>,
    ) -> Result<Result<(), String>, ConvertError> {
        let Ok(Object::Stream(stream)) = self.doc.get_object(xobj_id) else {
            return Ok(Ok(()));
        };
        let subtype = stream
            .dict
            .get(b"Subtype")
            .ok()
            .and_then(|obj| obj.as_name().ok());
        match subtype {
            Some(b"Image") => {
                self.has_visual_content = true;
                Ok(Ok(()))
            }
            Some(b"Form") => {
                self.budget.charge_xobject_invocation()?;
                if self.depth >= MAX_XOBJECT_DEPTH {
                    return Ok(Ok(()));
                }

                let form_bytes = if let Some(cached) = self.caches.form_streams.get(&xobj_id) {
                    match cached {
                        Ok(bytes) => Rc::clone(bytes),
                        Err(detail) => return Ok(Err(detail.clone())),
                    }
                } else {
                    let decoded = match decompress_stream_bounded(
                        stream,
                        self.budget,
                        MAX_PDF_PAGE_CONTENT_BYTES,
                    )? {
                        Ok(data) => Ok(Rc::new(data)),
                        Err(detail) => Err(detail),
                    };
                    self.caches.form_streams.insert(xobj_id, decoded.clone());
                    match decoded {
                        Ok(bytes) => bytes,
                        Err(detail) => return Ok(Err(detail)),
                    }
                };

                let form_matrix = stream
                    .dict
                    .get_deref(b"Matrix", self.doc)
                    .ok()
                    .and_then(|obj| obj.as_array().ok())
                    .and_then(|arr| Matrix::from_lopdf_array(arr))
                    .unwrap_or(Matrix::IDENTITY);
                let next_ctm = form_matrix.try_mul(ctm).unwrap_or(ctm);

                // Cache parsed Form `/Resources` overlays per Form `ObjectId` so
                // repeated invocations reuse `Rc` maps in O(1) without cloning.
                let cached_res = if let Some(existing) = self.caches.form_resources.get(&xobj_id) {
                    existing.clone()
                } else {
                    let mut form_fonts = BTreeMap::new();
                    let mut form_xobjects = BTreeMap::new();
                    if let Ok(res_obj) = stream.dict.get(b"Resources")
                        && let Ok(res_dict) = resolve_dictionary(self.doc, res_obj)
                    {
                        form_fonts =
                            load_dict_font_encodings(self.doc, res_dict, self.budget, self.caches)?;
                        collect_xobjects_from_resources(
                            self.doc,
                            res_dict,
                            self.budget,
                            &mut form_xobjects,
                        )?;
                    }
                    let entry = CachedFormResources {
                        fonts: Rc::new(form_fonts),
                        xobjects: Rc::new(form_xobjects),
                    };
                    self.caches.form_resources.insert(xobj_id, entry.clone());
                    entry
                };

                let pushed_fonts = !cached_res.fonts.is_empty();
                let pushed_xobjects = !cached_res.xobjects.is_empty();
                if pushed_fonts {
                    font_stack.push(cached_res.fonts);
                }
                if pushed_xobjects {
                    xobject_stack.push(cached_res.xobjects);
                }

                self.depth += 1;
                let res = self.interpret_bytes(&form_bytes, font_stack, xobject_stack, next_ctm);
                self.depth -= 1;

                if pushed_xobjects {
                    xobject_stack.pop();
                }
                if pushed_fonts {
                    font_stack.pop();
                }
                res
            }
            _ => Ok(Ok(())),
        }
    }
}

fn lookup_font<'a, 'b>(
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

fn lookup_xobject(stack: &[Rc<XObjectMap>], name: &[u8]) -> Option<ObjectId> {
    for map in stack.iter().rev() {
        if let Some(&id) = map.get(name) {
            return Some(id);
        }
    }
    None
}

fn apply_text_state_operator(
    operator: &[u8],
    operands: &[ContentOperand],
    gs: &mut GraphicsState,
    tm: &mut Matrix,
    tlm: &mut Matrix,
) {
    match operator {
        b"Tf" => {
            if operands.len() >= 2 {
                if let Some(name) = operands[0].as_name() {
                    gs.font_name = Some(name.to_vec());
                }
                if let Some(size) = operands[1].as_f64()
                    && size.abs() > 0.01
                {
                    gs.font_size = size.abs().clamp(0.01, 10_000.0);
                }
            }
        }
        b"TL" => {
            if let Some(leading) = operands.first().and_then(ContentOperand::as_f64) {
                gs.leading = leading.clamp(-10_000.0, 10_000.0);
            }
        }
        b"Tz" => {
            if let Some(scale) = operands.first().and_then(ContentOperand::as_f64)
                && scale > 0.0
            {
                gs.horizontal_scale = scale.clamp(1.0, 10_000.0) / 100.0;
            }
        }
        b"Tm" => {
            if let Some(m) = Matrix::from_content_operands(operands) {
                *tm = m;
                *tlm = m;
            }
        }
        b"Td" => {
            if operands.len() >= 2
                && let (Some(tx), Some(ty)) = (operands[0].as_f64(), operands[1].as_f64())
                && let Some(next) = Matrix::translate(tx, ty).try_mul(*tlm)
            {
                *tlm = next;
                *tm = next;
            }
        }
        b"TD" => {
            if operands.len() >= 2
                && let (Some(tx), Some(ty)) = (operands[0].as_f64(), operands[1].as_f64())
            {
                gs.leading = (-ty).clamp(-10_000.0, 10_000.0);
                if let Some(next) = Matrix::translate(tx, ty).try_mul(*tlm) {
                    *tlm = next;
                    *tm = next;
                }
            }
        }
        b"T*" => {
            if let Some(next) = Matrix::translate(0.0, -gs.leading).try_mul(*tlm) {
                *tlm = next;
                *tm = next;
            }
        }
        _ => {}
    }
}

fn decode_tj_array_bounded(
    items: &[ContentOperand],
    font_enc: Option<&PdfFontEncoding<'_>>,
    limit: usize,
) -> Result<String, ConvertError> {
    let mut text = String::new();
    for item in items {
        match item {
            ContentOperand::String(bytes) => {
                decode_pdf_text_bounded(bytes, font_enc, &mut text, limit)?;
            }
            ContentOperand::Number(adj)
                if *adj <= -120.0 && !text.ends_with(' ') && !text.is_empty() =>
            {
                if text.len().saturating_add(1) > limit {
                    return Err(text_limit_error());
                }
                text.push(' ');
            }
            _ => {}
        }
    }
    Ok(text)
}

fn decode_pdf_text_bounded(
    bytes: &[u8],
    font_enc: Option<&PdfFontEncoding<'_>>,
    out: &mut String,
    max_bytes: usize,
) -> Result<(), ConvertError> {
    if let Some(enc) = font_enc {
        match enc {
            PdfFontEncoding::ToUnicode(cmap) => {
                return cmap.decode_bounded(bytes, out, max_bytes);
            }
            PdfFontEncoding::Builtin(encoding) => {
                if decode_lopdf_builtin_bounded(encoding, bytes, out, max_bytes)? {
                    return Ok(());
                }
            }
        }
    }
    decode_pdf_string_fallback_bounded(bytes, out, max_bytes)
}

/// Decodes a `lopdf` built-in/Differences encoding incrementally into `out`
/// without exceeding `max_bytes`. Returns `Ok(true)` if handled or `Ok(false)`
/// to fall back to [`decode_pdf_string_fallback_bounded`].
fn decode_lopdf_builtin_bounded(
    encoding: &Encoding<'_>,
    bytes: &[u8],
    out: &mut String,
    max_bytes: usize,
) -> Result<bool, ConvertError> {
    match encoding {
        Encoding::OneByteEncoding(_)
        | Encoding::Differences(_)
        | Encoding::SimpleEncoding(b"WinAnsiEncoding") => {
            let start_len = out.len();
            for chunk in bytes.chunks(DECODE_CHUNK_BYTES) {
                if encoding.write_to_string(chunk, out).is_err() {
                    out.truncate(start_len);
                    return Ok(false);
                }
                if out.len() > max_bytes {
                    return Err(text_limit_error());
                }
            }
            Ok(true)
        }
        Encoding::SimpleEncoding(name) if is_unicode_predefined_cmap(name) => {
            decode_utf16be_bounded(bytes, out, max_bytes)?;
            Ok(true)
        }
        Encoding::SimpleEncoding(_) | Encoding::UnicodeMapEncoding(_) => Ok(false),
    }
}

fn is_unicode_predefined_cmap(name: &[u8]) -> bool {
    matches!(
        name,
        b"Identity-H"
            | b"Identity-V"
            | b"UniGB-UCS2-H"
            | b"UniGB-UCS2-V"
            | b"UniGB-UTF16-H"
            | b"UniGB-UTF16-V"
            | b"UniCNS-UCS2-H"
            | b"UniCNS-UCS2-V"
            | b"UniCNS-UTF16-H"
            | b"UniCNS-UTF16-V"
            | b"UniJIS-UCS2-H"
            | b"UniJIS-UCS2-V"
            | b"UniJIS-UCS2-HW-H"
            | b"UniJIS-UCS2-HW-V"
            | b"UniJIS-UTF16-H"
            | b"UniJIS-UTF16-V"
            | b"UniKS-UCS2-H"
            | b"UniKS-UCS2-V"
            | b"UniKS-UTF16-H"
            | b"UniKS-UTF16-V"
    )
}

fn decode_utf16be_bounded(
    bytes: &[u8],
    out: &mut String,
    max_bytes: usize,
) -> Result<(), ConvertError> {
    let units = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]));
    for decoded in char::decode_utf16(units) {
        let ch = decoded.unwrap_or('\u{FFFD}');
        if out.len().saturating_add(ch.len_utf8()) > max_bytes {
            return Err(text_limit_error());
        }
        out.push(ch);
    }
    Ok(())
}

fn decode_pdf_string_fallback_bounded(
    bytes: &[u8],
    out: &mut String,
    max_bytes: usize,
) -> Result<(), ConvertError> {
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return decode_utf16be_bounded(&bytes[2..], out, max_bytes);
    }
    if let Ok(utf8) = std::str::from_utf8(bytes) {
        if out.len().saturating_add(utf8.len()) > max_bytes {
            return Err(text_limit_error());
        }
        out.push_str(utf8);
        return Ok(());
    }
    for chunk in bytes.chunks(DECODE_CHUNK_BYTES) {
        let (decoded, _) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(chunk);
        if out.len().saturating_add(decoded.len()) > max_bytes {
            return Err(text_limit_error());
        }
        out.push_str(&decoded);
    }
    Ok(())
}

/// Decodes a PDF metadata string up to `max_bytes` UTF-8 bytes, truncating
/// cleanly at a UTF-8 character boundary without allocating past `max_bytes`.
pub(super) fn decode_pdf_string_fallback_truncated(bytes: &[u8], max_bytes: usize) -> String {
    let mut out = String::new();
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let units = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]));
        for decoded in char::decode_utf16(units) {
            let ch = decoded.unwrap_or('\u{FFFD}');
            if out.len().saturating_add(ch.len_utf8()) > max_bytes {
                break;
            }
            out.push(ch);
        }
        return out;
    }
    if let Ok(utf8) = std::str::from_utf8(bytes) {
        if utf8.len() <= max_bytes {
            return utf8.to_owned();
        }
        let mut end = max_bytes;
        while end > 0 && !utf8.is_char_boundary(end) {
            end -= 1;
        }
        return utf8[..end].to_owned();
    }
    for chunk in bytes.chunks(DECODE_CHUNK_BYTES) {
        let (decoded, _) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(chunk);
        if out.len().saturating_add(decoded.len()) <= max_bytes {
            out.push_str(&decoded);
        } else {
            let remaining = max_bytes.saturating_sub(out.len());
            let mut end = remaining.min(decoded.len());
            while end > 0 && !decoded.is_char_boundary(end) {
                end -= 1;
            }
            out.push_str(&decoded[..end]);
            break;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Streaming PDF content-stream tokenizer helpers
// ---------------------------------------------------------------------------

fn push_operand(
    operands: &mut Vec<ContentOperand>,
    op_operand_count: &mut usize,
    operand: ContentOperand,
) -> Result<(), ConvertError> {
    if *op_operand_count >= MAX_PDF_OPERANDS_PER_OP {
        return Err(limit_exceeded_error(format!(
            "PDF content-stream operator exceeded {MAX_PDF_OPERANDS_PER_OP} operands"
        )));
    }
    *op_operand_count += 1;
    operands.push(operand);
    Ok(())
}

fn parse_array(
    bytes: &[u8],
    start: usize,
    depth: usize,
    budget: &mut ParseBudget,
    op_operand_count: &mut usize,
) -> Result<(Vec<ContentOperand>, usize), ConvertError> {
    if depth > MAX_CONTENT_NESTING_DEPTH {
        return Err(limit_exceeded_error(format!(
            "PDF content-stream array nesting exceeded {MAX_CONTENT_NESTING_DEPTH}"
        )));
    }
    let mut items = Vec::new();
    let mut pos = start + 1;
    let len = bytes.len();

    while pos < len {
        pos = skip_ws_and_comments(bytes, pos);
        if pos >= len {
            break;
        }
        match bytes[pos] {
            b']' => {
                budget.charge_tokens(1)?;
                return Ok((items, pos + 1));
            }
            b'(' => {
                budget.charge_tokens(1)?;
                let (raw, next) = parse_literal_string(bytes, pos);
                pos = next;
                push_operand(&mut items, op_operand_count, ContentOperand::String(raw))?;
            }
            b'<' if pos + 1 < len && bytes[pos + 1] == b'<' => {
                pos = skip_inline_dict(bytes, pos, budget)?;
                push_operand(&mut items, op_operand_count, ContentOperand::Other)?;
            }
            b'<' => {
                budget.charge_tokens(1)?;
                let (raw, next) = parse_hex_string(bytes, pos);
                pos = next;
                push_operand(&mut items, op_operand_count, ContentOperand::String(raw))?;
            }
            b'[' => {
                budget.charge_tokens(1)?;
                let (nested, next) = parse_array(bytes, pos, depth + 1, budget, op_operand_count)?;
                pos = next;
                push_operand(&mut items, op_operand_count, ContentOperand::Array(nested))?;
            }
            b'/' => {
                budget.charge_tokens(1)?;
                let (name, next) = parse_name(bytes, pos);
                pos = next;
                push_operand(&mut items, op_operand_count, ContentOperand::Name(name))?;
            }
            b'>' | b')' | b'{' | b'}' => {
                budget.charge_tokens(1)?;
                pos += 1;
            }
            _ => {
                budget.charge_tokens(1)?;
                let tok_start = pos;
                pos = scan_regular_token_end(bytes, pos);
                let token = &bytes[tok_start..pos];
                let opnd = match parse_pdf_number(token) {
                    Some(n) if n.is_finite() => ContentOperand::Number(n),
                    _ => ContentOperand::Other,
                };
                push_operand(&mut items, op_operand_count, opnd)?;
            }
        }
    }
    Ok((items, pos))
}

fn skip_inline_dict(
    bytes: &[u8],
    start: usize,
    budget: &mut ParseBudget,
) -> Result<usize, ConvertError> {
    let mut pos = start + 2;
    let mut depth = 1usize;
    let len = bytes.len();
    budget.charge_tokens(1)?;

    while pos < len && depth > 0 {
        pos = skip_ws_and_comments(bytes, pos);
        if pos >= len {
            break;
        }
        budget.charge_tokens(1)?;
        match bytes[pos] {
            b'<' if pos + 1 < len && bytes[pos + 1] == b'<' => {
                depth += 1;
                if depth > MAX_CONTENT_NESTING_DEPTH {
                    return Err(limit_exceeded_error(format!(
                        "PDF content-stream dictionary nesting exceeded {MAX_CONTENT_NESTING_DEPTH}"
                    )));
                }
                pos += 2;
            }
            b'>' if pos + 1 < len && bytes[pos + 1] == b'>' => {
                depth -= 1;
                pos += 2;
            }
            b'(' => {
                let (_, next) = parse_literal_string(bytes, pos);
                pos = next;
            }
            b'<' => {
                pos += 1;
                while pos < len && bytes[pos] != b'>' {
                    pos += 1;
                }
                if pos < len {
                    pos += 1;
                }
            }
            b'/' => {
                pos = scan_regular_token_end(bytes, pos + 1);
            }
            b'[' | b']' | b'>' | b')' | b'{' | b'}' => {
                pos += 1;
            }
            _ => {
                pos = scan_regular_token_end(bytes, pos);
            }
        }
    }
    Ok(pos)
}

/// Skips an inline image `BI <dict> ID <raw payload> EI` WITHOUT decompressing
/// the image payload (eliminating `lopdf`'s 256 MiB/image `flate_length` /
/// `lzw_length` bomb).
fn skip_inline_image_without_decompression(
    bytes: &[u8],
    mut pos: usize,
    budget: &mut ParseBudget,
) -> Result<usize, ConvertError> {
    let len = bytes.len();
    // 1. Scan inline image dictionary entries until keyword `ID`.
    while pos < len {
        pos = skip_ws_and_comments(bytes, pos);
        if pos >= len {
            return Ok(len);
        }
        budget.charge_tokens(1)?;
        match bytes[pos] {
            b'(' => {
                let (_, next) = parse_literal_string(bytes, pos);
                pos = next;
            }
            b'<' if pos + 1 < len && bytes[pos + 1] == b'<' => {
                pos = skip_inline_dict(bytes, pos, budget)?;
            }
            b'<' => {
                pos += 1;
                while pos < len && bytes[pos] != b'>' {
                    pos += 1;
                }
                if pos < len {
                    pos += 1;
                }
            }
            b'/' => {
                pos = scan_regular_token_end(bytes, pos + 1);
            }
            b'[' | b']' | b'>' | b')' | b'{' | b'}' => {
                pos += 1;
            }
            _ => {
                let start = pos;
                pos = scan_regular_token_end(bytes, pos);
                if &bytes[start..pos] == b"ID" {
                    break;
                }
            }
        }
    }

    // 2. Skip single whitespace byte following `ID` (PDF 1.7 §8.9.7).
    if pos < len && is_pdf_ws(bytes[pos]) {
        if bytes[pos] == b'\r' && pos + 1 < len && bytes[pos + 1] == b'\n' {
            pos += 2;
        } else {
            pos += 1;
        }
    }

    // 3. Scan forward for whitespace-framed `EI` without decompressing.
    let mut i = pos;
    while i + 2 <= len {
        if bytes[i] == b'E' && bytes[i + 1] == b'I' {
            let before_ok = i == pos || is_pdf_ws(bytes[i - 1]);
            let after = i + 2;
            let after_ok = after == len || is_pdf_ws(bytes[after]) || is_pdf_delim(bytes[after]);
            if before_ok && after_ok {
                return Ok(after);
            }
        }
        i += 1;
    }
    Ok(len)
}

fn parse_literal_string(bytes: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut out = Vec::new();
    let mut pos = start + 1;
    let len = bytes.len();
    let mut depth = 1usize;

    while pos < len && depth > 0 {
        let b = bytes[pos];
        match b {
            b'\\' => {
                pos += 1;
                if pos >= len {
                    break;
                }
                match bytes[pos] {
                    b'n' => {
                        out.push(b'\n');
                        pos += 1;
                    }
                    b'r' => {
                        out.push(b'\r');
                        pos += 1;
                    }
                    b't' => {
                        out.push(b'\t');
                        pos += 1;
                    }
                    b'b' => {
                        out.push(0x08);
                        pos += 1;
                    }
                    b'f' => {
                        out.push(0x0C);
                        pos += 1;
                    }
                    b'(' | b')' | b'\\' => {
                        out.push(bytes[pos]);
                        pos += 1;
                    }
                    b'\r' => {
                        pos += 1;
                        if pos < len && bytes[pos] == b'\n' {
                            pos += 1;
                        }
                    }
                    b'\n' => {
                        pos += 1;
                    }
                    b'0'..=b'7' => {
                        let mut val = u16::from(bytes[pos] - b'0');
                        pos += 1;
                        for _ in 0..2 {
                            if pos < len && matches!(bytes[pos], b'0'..=b'7') {
                                val = val * 8 + u16::from(bytes[pos] - b'0');
                                pos += 1;
                            } else {
                                break;
                            }
                        }
                        out.push((val & 0xFF) as u8);
                    }
                    other => {
                        out.push(other);
                        pos += 1;
                    }
                }
            }
            b'(' => {
                depth += 1;
                out.push(b'(');
                pos += 1;
            }
            b')' => {
                depth -= 1;
                if depth > 0 {
                    out.push(b')');
                }
                pos += 1;
            }
            b'\r' => {
                // Per PDF 1.7 §7.3.4.2, unescaped CR and CRLF inside literal
                // strings normalize to LF.
                out.push(b'\n');
                pos += 1;
                if pos < len && bytes[pos] == b'\n' {
                    pos += 1;
                }
            }
            _ => {
                out.push(b);
                pos += 1;
            }
        }
    }
    (out, pos)
}

fn parse_hex_string(bytes: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut out = Vec::new();
    let mut pos = start + 1;
    let len = bytes.len();
    let mut high: Option<u8> = None;

    while pos < len {
        let b = bytes[pos];
        pos += 1;
        if b == b'>' {
            break;
        }
        if is_pdf_ws(b) {
            continue;
        }
        if let Some(nib) = hex_nibble(b) {
            if let Some(hi) = high.take() {
                out.push((hi << 4) | nib);
            } else {
                high = Some(nib);
            }
        }
    }
    if let Some(hi) = high {
        out.push(hi << 4);
    }
    (out, pos)
}

fn parse_name(bytes: &[u8], start: usize) -> (Vec<u8>, usize) {
    let end = scan_regular_token_end(bytes, start + 1);
    let raw = &bytes[start + 1..end];
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] == b'#'
            && i + 2 < raw.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(raw[i + 1]), hex_nibble(raw[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(raw[i]);
        i += 1;
    }
    (out, end)
}

fn parse_pdf_number(token: &[u8]) -> Option<f64> {
    if token.is_empty() {
        return None;
    }
    let mut idx = 0usize;
    if matches!(token[0], b'+' | b'-') {
        idx = 1;
        if idx >= token.len() {
            return None;
        }
    }
    let mut saw_digit = false;
    let mut saw_dot = false;
    for &b in &token[idx..] {
        if b.is_ascii_digit() {
            saw_digit = true;
        } else if b == b'.' && !saw_dot {
            saw_dot = true;
        } else {
            return None;
        }
    }
    if !saw_digit {
        return None;
    }
    let s = std::str::from_utf8(token).ok()?;
    s.parse::<f64>().ok()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn is_pdf_ws(b: u8) -> bool {
    matches!(b, 0x00 | b'\t' | b'\n' | 0x0C | b'\r' | b' ')
}

fn is_pdf_delim(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

fn skip_ws_and_comments(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
    while pos < len {
        let b = bytes[pos];
        if is_pdf_ws(b) {
            pos += 1;
        } else if b == b'%' {
            pos += 1;
            while pos < len && bytes[pos] != b'\n' && bytes[pos] != b'\r' {
                pos += 1;
            }
        } else {
            break;
        }
    }
    pos
}

fn scan_regular_token_end(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
    while pos < len && !is_pdf_ws(bytes[pos]) && !is_pdf_delim(bytes[pos]) {
        pos += 1;
    }
    pos
}

fn limit_exceeded_error(detail: String) -> ConvertError {
    ConvertError::Invalid {
        reason: ConvertInvalidReason::LimitExceeded,
        detail,
        fix: "Supply a smaller or simpler PDF within safety limits.".to_owned(),
    }
}

fn text_limit_error() -> ConvertError {
    ConvertError::Invalid {
        reason: ConvertInvalidReason::LimitExceeded,
        detail: format!("PDF extracted text exceeded {MAX_PDF_OUTPUT_BYTES} bytes"),
        fix: "Supply a smaller PDF within the extracted text budget.".to_owned(),
    }
}
