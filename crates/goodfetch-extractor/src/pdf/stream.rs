//! Bounded streaming PDF content-stream interpreter (spec #4755 / #4853).

use std::collections::BTreeMap;
use std::rc::Rc;

use goodfetch_protocol::convert::ConvertInvalidReason;
use lopdf::{Dictionary, Document, Object, ObjectId, Stream};

use super::ParseBudget;
use super::decompress::decompress_stream_bounded;
use super::preflight::{scan_regular_token_end, skip_ws_and_comments};
use super::resources::{
    CachedFormResources, DocumentCaches, FontMap, XObjectMap, collect_page_xobjects,
    collect_xobjects_from_resources, load_dict_font_encodings, load_page_font_encodings,
    lookup_font, lookup_xobject, resolve_dictionary,
};
use super::text_decode::{decode_pdf_text_bounded, decode_tj_array_bounded};
use super::tokens::{
    ContentOperand, parse_array, parse_hex_string, parse_literal_string, parse_name,
    parse_pdf_number, push_operand, skip_inline_dict, skip_inline_image_without_decompression,
};
use crate::convert_error::ConvertError;

/// Maximum Form `XObject` nesting depth while walking a page content stream.
const MAX_XOBJECT_DEPTH: usize = 8;

/// Default page height in PDF points (US Letter) when MediaBox/CropBox is absent.
const DEFAULT_PAGE_HEIGHT_PT: f64 = 792.0;

/// Per-page decompressed content-stream ceiling (16 MiB).
const MAX_PDF_PAGE_CONTENT_BYTES: usize = 16 * 1024 * 1024;

/// Maximum `/Contents` stream entries allowed on a single page.
const MAX_PDF_CONTENTS_PER_PAGE: usize = 1_024;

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
                if let Err(detail) = collect_contents_array_sources(items, &mut sources)? {
                    return Ok(Err(detail));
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
            if let Err(detail) = collect_contents_array_sources(items, &mut sources)? {
                return Ok(Err(detail));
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

fn collect_contents_array_sources<'a>(
    items: &'a [Object],
    sources: &mut Vec<ContentSource<'a>>,
) -> Result<Result<(), String>, ConvertError> {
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
    Ok(Ok(()))
}

pub(super) fn limit_exceeded_error(detail: String) -> ConvertError {
    ConvertError::Invalid {
        reason: ConvertInvalidReason::LimitExceeded,
        detail,
        fix: "Supply a smaller or simpler PDF within safety limits.".to_owned(),
    }
}
