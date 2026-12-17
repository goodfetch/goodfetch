//! Bounded PDF content-stream interpreter and strict stream decompression.

use std::collections::BTreeMap;

use goodfetch_protocol::convert::ConvertInvalidReason;
use lopdf::content::Content;
use lopdf::{Dictionary, Document, Encoding, Object, ObjectId};

use super::{ParseBudget, is_limit_error};
use crate::convert_error::ConvertError;

/// Maximum Form XObject nesting depth while walking a page content stream.
const MAX_XOBJECT_DEPTH: usize = 8;

/// Default page height in PDF points (US Letter) when MediaBox/CropBox is absent.
const DEFAULT_PAGE_HEIGHT_PT: f64 = 792.0;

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

pub(super) fn extract_raw_page(
    doc: &Document,
    page_id: ObjectId,
    budget: &mut ParseBudget,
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

    let Ok(content) = Content::decode(&content_bytes) else {
        return Ok(RawPageOutcome::Unreadable(
            "page content stream could not be decoded".to_owned(),
        ));
    };

    let font_encodings = load_page_font_encodings(doc, page_id, budget)?;
    let xobjects = collect_page_xobjects(doc, page_id);

    let mut ctx = StreamInterpreter {
        doc,
        page_height,
        budget,
        spans: Vec::new(),
        has_visual_content: false,
        depth: 0,
    };

    if let Err(detail) = ctx.interpret(
        &content.operations,
        &font_encodings,
        &xobjects,
        Matrix::IDENTITY,
    )? {
        return Ok(RawPageOutcome::Unreadable(detail));
    }

    Ok(RawPageOutcome::Parsed {
        spans: ctx.spans,
        has_visual_content: ctx.has_visual_content,
    })
}

/// Strictly decompresses all `/Contents` streams of a page without falling back
/// to raw compressed bytes on stream corruption.
fn read_page_contents_strict(
    doc: &Document,
    page_dict: &Dictionary,
    budget: &mut ParseBudget,
) -> Result<Result<Vec<u8>, String>, ConvertError> {
    let Ok(contents_obj) = page_dict.get(b"Contents") else {
        return Ok(Ok(Vec::new()));
    };

    let mut stream_ids = Vec::new();
    let mut inline_streams = Vec::new();

    match contents_obj {
        Object::Reference(id) => match doc.get_object(*id) {
            Ok(Object::Stream(_)) => stream_ids.push(*id),
            Ok(Object::Array(items)) => {
                for item in items {
                    match item {
                        Object::Reference(sid) => stream_ids.push(*sid),
                        Object::Stream(stream) => inline_streams.push(stream),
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
            for item in items {
                match item {
                    Object::Reference(sid) => stream_ids.push(*sid),
                    Object::Stream(stream) => inline_streams.push(stream),
                    _ => {
                        return Ok(Err(
                            "page /Contents array holds a non-stream entry".to_owned()
                        ));
                    }
                }
            }
        }
        Object::Stream(stream) => inline_streams.push(stream),
        Object::Null => return Ok(Ok(Vec::new())),
        _ => return Ok(Err("page /Contents has an unsupported type".to_owned())),
    }

    let mut combined = Vec::new();
    for sid in stream_ids {
        let Ok(Object::Stream(stream)) = doc.get_object(sid) else {
            return Ok(Err(format!(
                "page content stream object {} {} is missing or invalid",
                sid.0, sid.1
            )));
        };
        match decompress_stream_strict(stream, budget)? {
            Ok(data) => {
                if !combined.is_empty() {
                    combined.push(b'\n');
                }
                combined.extend_from_slice(&data);
            }
            Err(detail) => return Ok(Err(detail)),
        }
    }
    for stream in inline_streams {
        match decompress_stream_strict(stream, budget)? {
            Ok(data) => {
                if !combined.is_empty() {
                    combined.push(b'\n');
                }
                combined.extend_from_slice(&data);
            }
            Err(detail) => return Ok(Err(detail)),
        }
    }

    Ok(Ok(combined))
}

fn decompress_stream_strict(
    stream: &lopdf::Stream,
    budget: &mut ParseBudget,
) -> Result<Result<Vec<u8>, String>, ConvertError> {
    if stream.is_compressed() {
        match stream.decompressed_content_with_limit(budget.remaining_decompressed()) {
            Ok(data) => {
                if data.is_empty()
                    && !stream.content.is_empty()
                    && !is_valid_empty_compressed_stream(stream)
                {
                    return Ok(Err(
                        "compressed content stream could not be decompressed".to_owned()
                    ));
                }
                budget.charge_decompressed(data.len())?;
                Ok(Ok(data))
            }
            Err(err) if is_limit_error(&err) => Err(ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                detail: format!("PDF content stream exceeded decompression limit: {err}"),
                fix: "Supply a smaller PDF within the decompression safety budget.".to_owned(),
            }),
            Err(err) => Ok(Err(format!("content stream failed to decompress: {err}"))),
        }
    } else {
        budget.charge_decompressed(stream.content.len())?;
        Ok(Ok(stream.content.clone()))
    }
}

/// Detects when `lopdf`'s lenient Flate/LZW decoder swallowed a stream error
/// and yielded zero bytes from non-empty compressed input.
fn is_valid_empty_compressed_stream(stream: &lopdf::Stream) -> bool {
    let Ok(filters) = stream.filters() else {
        return true;
    };
    let bytes = stream.content.as_slice();
    match filters.as_slice() {
        [b"FlateDecode" | b"Fl"] => {
            // Valid empty zlib stream (RFC 1950): valid CMF/FLG check + Adler-32(b"") == 1.
            let valid_zlib_empty = bytes.len() >= 8
                && (bytes[0] & 0x0F) == 8
                && (u16::from(bytes[0]) * 256 + u16::from(bytes[1])).is_multiple_of(31)
                && bytes.ends_with(&[0x00, 0x00, 0x00, 0x01]);
            // Valid empty raw deflate blocks.
            let valid_raw_empty = matches!(bytes, [0x03, 0x00] | [0x01, 0x00, 0x00, 0xFF, 0xFF]);
            valid_zlib_empty || valid_raw_empty
        }
        [b"LZWDecode" | b"LZW"] => bytes.len() <= 3,
        _ => true,
    }
}

fn load_page_font_encodings<'a>(
    doc: &'a Document,
    page_id: ObjectId,
    budget: &mut ParseBudget,
) -> Result<BTreeMap<Vec<u8>, Encoding<'a>>, ConvertError> {
    let mut out = BTreeMap::new();
    let Ok(fonts) = doc.get_page_fonts(page_id) else {
        return Ok(out);
    };
    for (name, font_dict) in fonts {
        match font_dict.get_font_encoding_with_limit(doc, budget.remaining_decompressed()) {
            Ok(encoding) => {
                out.insert(name, encoding);
            }
            Err(err) => {
                if is_limit_error(&err) {
                    return Err(ConvertError::Invalid {
                        reason: ConvertInvalidReason::LimitExceeded,
                        detail: format!("PDF font encoding stream exceeded limit: {err}"),
                        fix: "Supply a smaller PDF within the decompression safety budget."
                            .to_owned(),
                    });
                }
                // Non-limit font encoding parse failures fall back to the default PDF encoding.
                continue;
            }
        }
    }
    Ok(out)
}

fn load_dict_font_encodings<'a>(
    doc: &'a Document,
    resources: &'a Dictionary,
    budget: &mut ParseBudget,
) -> Result<BTreeMap<Vec<u8>, Encoding<'a>>, ConvertError> {
    let mut out = BTreeMap::new();
    let Ok(font_obj) = resources.get(b"Font") else {
        return Ok(out);
    };
    let Ok(font_dict) = resolve_dictionary(doc, font_obj) else {
        return Ok(out);
    };
    for (name, entry) in font_dict {
        let Ok(dict) = resolve_dictionary(doc, entry) else {
            continue;
        };
        match dict.get_font_encoding_with_limit(doc, budget.remaining_decompressed()) {
            Ok(encoding) => {
                out.insert(name.clone(), encoding);
            }
            Err(err) => {
                if is_limit_error(&err) {
                    return Err(ConvertError::Invalid {
                        reason: ConvertInvalidReason::LimitExceeded,
                        detail: format!("PDF XObject font encoding exceeded limit: {err}"),
                        fix: "Supply a smaller PDF within the decompression safety budget."
                            .to_owned(),
                    });
                }
                // Non-limit font encoding parse failures fall back to the default PDF encoding.
                continue;
            }
        }
    }
    Ok(out)
}

fn collect_page_xobjects(doc: &Document, page_id: ObjectId) -> BTreeMap<Vec<u8>, ObjectId> {
    let mut map = BTreeMap::new();
    let Ok((maybe_dict, resource_ids)) = doc.get_page_resources(page_id) else {
        return map;
    };
    if let Some(dict) = maybe_dict {
        collect_xobjects_from_resources(doc, dict, &mut map);
    }
    for id in resource_ids {
        if let Ok(dict) = doc.get_dictionary(id) {
            collect_xobjects_from_resources(doc, dict, &mut map);
        }
    }
    map
}

fn collect_xobjects_from_resources(
    doc: &Document,
    resources: &Dictionary,
    out: &mut BTreeMap<Vec<u8>, ObjectId>,
) {
    let Ok(xobj) = resources.get(b"XObject") else {
        return;
    };
    let Ok(xobj_dict) = resolve_dictionary(doc, xobj) else {
        return;
    };
    for (name, value) in xobj_dict {
        if let Ok(id) = value.as_reference() {
            out.entry(name.clone()).or_insert(id);
        }
    }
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
        Object::Real(v) => Some(f64::from(*v)),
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

    fn from_operands(ops: &[Object]) -> Option<Self> {
        if ops.len() < 6 {
            return None;
        }
        Some(Self {
            a: obj_as_f64(&ops[0])?,
            b: obj_as_f64(&ops[1])?,
            c: obj_as_f64(&ops[2])?,
            d: obj_as_f64(&ops[3])?,
            e: obj_as_f64(&ops[4])?,
            f: obj_as_f64(&ops[5])?,
        })
    }

    fn mul(self, rhs: Self) -> Self {
        Self {
            a: self.a * rhs.a + self.b * rhs.c,
            b: self.a * rhs.b + self.b * rhs.d,
            c: self.c * rhs.a + self.d * rhs.c,
            d: self.c * rhs.b + self.d * rhs.d,
            e: self.e * rhs.a + self.f * rhs.c + rhs.e,
            f: self.e * rhs.b + self.f * rhs.d + rhs.f,
        }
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

struct StreamInterpreter<'a, 'b> {
    doc: &'a Document,
    page_height: f64,
    budget: &'b mut ParseBudget,
    spans: Vec<TextSpan>,
    has_visual_content: bool,
    depth: usize,
}

impl<'a> StreamInterpreter<'a, '_> {
    fn interpret(
        &mut self,
        operations: &[lopdf::content::Operation],
        fonts: &BTreeMap<Vec<u8>, Encoding<'a>>,
        xobjects: &BTreeMap<Vec<u8>, ObjectId>,
        initial_ctm: Matrix,
    ) -> Result<Result<(), String>, ConvertError> {
        let mut stack: Vec<GraphicsState> = Vec::new();
        let mut gs = GraphicsState::new(initial_ctm);
        let mut tm = Matrix::IDENTITY;
        let mut tlm = Matrix::IDENTITY;

        for op in operations {
            match op.operator.as_str() {
                "q" => {
                    if stack.len() < 64 {
                        stack.push(gs.clone());
                    }
                }
                "Q" => {
                    if let Some(prev) = stack.pop() {
                        gs = prev;
                    }
                }
                "cm" => {
                    if let Some(m) = Matrix::from_operands(&op.operands) {
                        gs.ctm = m.mul(gs.ctm);
                    }
                }
                "BT" => {
                    tm = Matrix::IDENTITY;
                    tlm = Matrix::IDENTITY;
                }
                "ET" => {}
                "Tf" => {
                    if op.operands.len() >= 2 {
                        if let Ok(name) = op.operands[0].as_name() {
                            gs.font_name = Some(name.to_vec());
                        }
                        if let Some(size) = obj_as_f64(&op.operands[1])
                            && size.abs() > 0.01
                        {
                            gs.font_size = size.abs();
                        }
                    }
                }
                "TL" => {
                    if let Some(leading) = op.operands.first().and_then(obj_as_f64) {
                        gs.leading = leading;
                    }
                }
                "Tz" => {
                    if let Some(scale) = op.operands.first().and_then(obj_as_f64)
                        && scale > 0.0
                    {
                        gs.horizontal_scale = scale / 100.0;
                    }
                }
                "Tm" => {
                    if let Some(m) = Matrix::from_operands(&op.operands) {
                        tm = m;
                        tlm = m;
                    }
                }
                "Td" => {
                    if op.operands.len() >= 2
                        && let (Some(tx), Some(ty)) =
                            (obj_as_f64(&op.operands[0]), obj_as_f64(&op.operands[1]))
                    {
                        tlm = Matrix::translate(tx, ty).mul(tlm);
                        tm = tlm;
                    }
                }
                "TD" => {
                    if op.operands.len() >= 2
                        && let (Some(tx), Some(ty)) =
                            (obj_as_f64(&op.operands[0]), obj_as_f64(&op.operands[1]))
                    {
                        gs.leading = -ty;
                        tlm = Matrix::translate(tx, ty).mul(tlm);
                        tm = tlm;
                    }
                }
                "T*" => {
                    tlm = Matrix::translate(0.0, -gs.leading).mul(tlm);
                    tm = tlm;
                }
                "Tj" => {
                    if let Some(Object::String(bytes, _)) = op.operands.first() {
                        let decoded = decode_pdf_text(bytes, gs.font_name.as_deref(), fonts);
                        self.push_span(&gs, &mut tm, decoded);
                    }
                }
                "'" => {
                    tlm = Matrix::translate(0.0, -gs.leading).mul(tlm);
                    tm = tlm;
                    if let Some(Object::String(bytes, _)) = op.operands.first() {
                        let decoded = decode_pdf_text(bytes, gs.font_name.as_deref(), fonts);
                        self.push_span(&gs, &mut tm, decoded);
                    }
                }
                "\"" => {
                    tlm = Matrix::translate(0.0, -gs.leading).mul(tlm);
                    tm = tlm;
                    if let Some(Object::String(bytes, _)) = op.operands.get(2) {
                        let decoded = decode_pdf_text(bytes, gs.font_name.as_deref(), fonts);
                        self.push_span(&gs, &mut tm, decoded);
                    }
                }
                "TJ" => {
                    if let Some(Object::Array(items)) = op.operands.first() {
                        let mut text = String::new();
                        for item in items {
                            match item {
                                Object::String(bytes, _) => {
                                    text.push_str(&decode_pdf_text(
                                        bytes,
                                        gs.font_name.as_deref(),
                                        fonts,
                                    ));
                                }
                                Object::Integer(adj) if *adj <= -120 => {
                                    if !text.ends_with(' ') && !text.is_empty() {
                                        text.push(' ');
                                    }
                                }
                                Object::Real(adj) if *adj <= -120.0 => {
                                    if !text.ends_with(' ') && !text.is_empty() {
                                        text.push(' ');
                                    }
                                }
                                _ => {}
                            }
                        }
                        self.push_span(&gs, &mut tm, text);
                    }
                }
                "Do" => {
                    if let Some(Ok(name)) = op.operands.first().map(Object::as_name)
                        && let Some(&xobj_id) = xobjects.get(name)
                        && let Err(detail) = self.invoke_xobject(xobj_id, gs.ctm, fonts)?
                    {
                        return Ok(Err(detail));
                    }
                }
                "BI" | "ID" | "EI" | "S" | "s" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*"
                | "sh" => {
                    self.has_visual_content = true;
                }
                _ => {}
            }
        }
        Ok(Ok(()))
    }

    fn push_span(&mut self, gs: &GraphicsState, tm: &mut Matrix, text: String) {
        if text.is_empty() {
            return;
        }
        let world = tm.mul(gs.ctm);
        let eff_size = (gs.font_size * world.scale_y()).clamp(1.0, 200.0);
        let char_count = f64::from(u32::try_from(text.chars().count()).unwrap_or(u32::MAX));
        let est_width = (char_count * eff_size * 0.52 * gs.horizontal_scale).max(1.0);
        let top_y = (self.page_height - world.f).max(0.0);

        self.spans.push(TextSpan {
            x_pt: world.e,
            top_y_pt: top_y,
            width_pt: est_width,
            font_size_pt: eff_size,
            text,
        });

        // Advance text matrix horizontally by estimated advance in text space.
        let advance_text_space = char_count * gs.font_size * 0.52 * gs.horizontal_scale;
        tm.e += advance_text_space * tm.a;
        tm.f += advance_text_space * tm.b;
    }

    fn invoke_xobject(
        &mut self,
        xobj_id: ObjectId,
        ctm: Matrix,
        parent_fonts: &BTreeMap<Vec<u8>, Encoding<'a>>,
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
                if self.depth >= MAX_XOBJECT_DEPTH {
                    return Ok(Ok(()));
                }
                let data = match decompress_stream_strict(stream, self.budget)? {
                    Ok(data) => data,
                    Err(detail) => return Ok(Err(detail)),
                };
                let Ok(content) = Content::decode(&data) else {
                    return Ok(Err(
                        "Form XObject content stream failed to decode".to_owned()
                    ));
                };
                let form_matrix = stream
                    .dict
                    .get(b"Matrix")
                    .ok()
                    .and_then(|obj| obj.as_array().ok())
                    .and_then(|arr| Matrix::from_operands(arr))
                    .unwrap_or(Matrix::IDENTITY);
                let next_ctm = form_matrix.mul(ctm);

                let mut form_fonts = BTreeMap::new();
                let mut form_xobjects = BTreeMap::new();
                if let Ok(res_obj) = stream.dict.get(b"Resources")
                    && let Ok(res_dict) = resolve_dictionary(self.doc, res_obj)
                {
                    form_fonts = load_dict_font_encodings(self.doc, res_dict, self.budget)?;
                    collect_xobjects_from_resources(self.doc, res_dict, &mut form_xobjects);
                }

                self.depth += 1;
                let res = if form_fonts.is_empty() {
                    self.interpret(&content.operations, parent_fonts, &form_xobjects, next_ctm)
                } else {
                    self.interpret(&content.operations, &form_fonts, &form_xobjects, next_ctm)
                };
                self.depth -= 1;
                res
            }
            _ => Ok(Ok(())),
        }
    }
}

fn decode_pdf_text(
    bytes: &[u8],
    font_name: Option<&[u8]>,
    fonts: &BTreeMap<Vec<u8>, Encoding<'_>>,
) -> String {
    if let Some(name) = font_name
        && let Some(encoding) = fonts.get(name)
        && let Ok(decoded) = Document::decode_text(encoding, bytes)
    {
        return decoded;
    }
    decode_pdf_string_fallback(bytes)
}

pub(super) fn decode_pdf_string_fallback(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if let Ok(utf8) = std::str::from_utf8(bytes) {
        return utf8.to_owned();
    }
    encoding_rs::WINDOWS_1252.decode(bytes).0.into_owned()
}
