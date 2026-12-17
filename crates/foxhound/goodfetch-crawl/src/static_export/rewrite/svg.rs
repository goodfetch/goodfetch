//! Real XML streaming sanitizer (`quick-xml`) for standalone `DocumentKind::Svg` (#4867).
//!
//! Uses `quick_xml::Reader` with strict end-tag checking (`check_end_names = true`)
//! and fails closed to an inert `<svg xmlns="http://www.w3.org/2000/svg"/>` on any
//! ill-formed XML, malformed attribute, or encoding error. Drops DTDs, processing
//! instructions, comments, and active subtrees; buffers `<*:style>` across text,
//! CDATA, and `GeneralRef` character/entity events before CSS rewriting; and emits
//! escaped XML text and attributes through `quick_xml::Writer`.

use std::borrow::Cow;
use std::sync::Arc;

use goodfetch_protocol::foxhound::static_export::{StaticMissingReason, StaticResourceKind};
use quick_xml::XmlVersion;
use quick_xml::escape::{resolve_predefined_entity, unescape};
use quick_xml::events::{BytesEnd, BytesPI, BytesRef, BytesStart, BytesText, Event};
use quick_xml::reader::Reader;
use quick_xml::writer::Writer;

use super::super::namespace::{Namespace, resolve_url};
use super::markup::{
    SVG_PRESENTATION_URL_ATTRS, extract_doctype_external_urls, extract_meta_refresh_url,
    extract_pi_href, is_dangerous_scheme, is_object_element, is_smil_element,
    is_universal_dropped_attr, normalized_scheme, xml_local_name,
};
use super::{HtmlSanitizer, MissingCollector, RefOutcome, RewriteContext};

/// Inert fallback returned when standalone SVG/XML input is ill-formed.
const INERT_SVG: &[u8] = b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>";

/// Sanitizes and rewrites one standalone XML/SVG document (`DocumentKind::Svg`).
pub(super) fn rewrite_svg_document(
    sanitizer: &HtmlSanitizer,
    input: &[u8],
    doc_url: &str,
    local_path: &str,
    ns: &Arc<Namespace>,
    missing: &mut MissingCollector,
    depth: usize,
) -> Vec<u8> {
    let mut ctx = RewriteContext {
        effective_base: doc_url.to_owned(),
        local_path,
        ns,
        missing,
        sanitizer,
        depth,
    };

    match sanitize_svg_stream(input, &mut ctx) {
        Ok(bytes) => bytes,
        Err(SvgMalformed) => INERT_SVG.to_vec(),
    }
}

struct SvgMalformed;

struct StyleCapture {
    start_tag: BytesStart<'static>,
    depth: usize,
    css: String,
}

struct SvgStreamState {
    xml_version: XmlVersion,
    open_depth: usize,
    skip_depth: usize,
    saw_root: bool,
    style: Option<StyleCapture>,
}

fn sanitize_svg_stream(
    input: &[u8],
    ctx: &mut RewriteContext<'_>,
) -> Result<Vec<u8>, SvgMalformed> {
    let mut reader = Reader::from_reader(input);
    let mut writer = Writer::new(Vec::with_capacity(input.len()));
    let mut buf = Vec::new();
    let mut state = SvgStreamState {
        xml_version: XmlVersion::Implicit1_0,
        open_depth: 0,
        skip_depth: 0,
        saw_root: false,
        style: None,
    };

    loop {
        buf.clear();
        let event = reader.read_event_into(&mut buf).map_err(|_| SvgMalformed)?;
        match event {
            Event::Decl(decl) => {
                state.xml_version = decl.xml_version().map_err(|_| SvgMalformed)?;
                if state.skip_depth == 0 && state.style.is_none() {
                    writer
                        .write_event(Event::Decl(decl))
                        .map_err(|_| SvgMalformed)?;
                }
            }
            Event::DocType(dt) => {
                let text = dt.decode().map_err(|_| SvgMalformed)?;
                for url in extract_doctype_external_urls(&text) {
                    ctx.record_resolved(
                        &url,
                        StaticResourceKind::Other,
                        StaticMissingReason::ExternalReferenceStripped,
                    );
                }
            }
            Event::PI(pi) => handle_pi(&pi, ctx)?,
            Event::Comment(_) => {}
            Event::Start(e) => handle_open_tag(&e, false, &mut state, &mut writer, ctx)?,
            Event::Empty(e) => handle_open_tag(&e, true, &mut state, &mut writer, ctx)?,
            Event::End(e) => handle_end_tag(&e, &mut state, &mut writer, ctx)?,
            Event::Text(t) => handle_text(&t, &mut state, &mut writer)?,
            Event::CData(cd) => {
                if state.skip_depth > 0 {
                    continue;
                }
                if state.open_depth == 0 {
                    return Err(SvgMalformed);
                }
                let text = cd
                    .xml_content(state.xml_version)
                    .map_err(|_| SvgMalformed)?;
                if let Some(style) = state.style.as_mut() {
                    style.css.push_str(&text);
                } else {
                    writer
                        .write_event(Event::Text(BytesText::new(&text)))
                        .map_err(|_| SvgMalformed)?;
                }
            }
            Event::GeneralRef(gref) => handle_general_ref(&gref, &mut state, &mut writer)?,
            Event::Eof => {
                if state.open_depth != 0
                    || state.skip_depth != 0
                    || state.style.is_some()
                    || !state.saw_root
                {
                    return Err(SvgMalformed);
                }
                break;
            }
        }
    }

    Ok(writer.into_inner())
}

fn handle_pi(pi: &BytesPI<'_>, ctx: &mut RewriteContext<'_>) -> Result<(), SvgMalformed> {
    let body = std::str::from_utf8(pi.as_ref()).map_err(|_| SvgMalformed)?;
    let target = std::str::from_utf8(pi.target()).map_err(|_| SvgMalformed)?;
    let is_stylesheet = target.eq_ignore_ascii_case("xml-stylesheet");
    if let Some(raw_href) = extract_pi_href(body) {
        let decoded = unescape(&raw_href).map_or_else(|_| raw_href.clone(), Cow::into_owned);
        let kind = if is_stylesheet {
            StaticResourceKind::Stylesheet
        } else {
            StaticResourceKind::Other
        };
        ctx.record_resolved(
            &decoded,
            kind,
            StaticMissingReason::ExternalReferenceStripped,
        );
    }
    Ok(())
}

fn handle_text(
    t: &BytesText<'_>,
    state: &mut SvgStreamState,
    writer: &mut Writer<Vec<u8>>,
) -> Result<(), SvgMalformed> {
    if state.skip_depth > 0 {
        return Ok(());
    }
    let text = t.xml_content(state.xml_version).map_err(|_| SvgMalformed)?;
    if state.open_depth == 0
        && !text
            .bytes()
            .all(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
    {
        return Err(SvgMalformed);
    }
    if let Some(style) = state.style.as_mut() {
        style.css.push_str(&text);
    } else {
        writer
            .write_event(Event::Text(BytesText::new(&text)))
            .map_err(|_| SvgMalformed)?;
    }
    Ok(())
}

fn handle_general_ref(
    gref: &BytesRef<'_>,
    state: &mut SvgStreamState,
    writer: &mut Writer<Vec<u8>>,
) -> Result<(), SvgMalformed> {
    if state.skip_depth > 0 {
        return Ok(());
    }
    if state.open_depth == 0 {
        return Err(SvgMalformed);
    }
    if gref.is_char_ref() {
        let ch = gref
            .resolve_char_ref()
            .map_err(|_| SvgMalformed)?
            .ok_or(SvgMalformed)?;
        if let Some(style) = state.style.as_mut() {
            style.css.push(ch);
        } else {
            writer
                .write_event(Event::GeneralRef(gref.borrow()))
                .map_err(|_| SvgMalformed)?;
        }
        return Ok(());
    }
    let name = gref.decode().map_err(|_| SvgMalformed)?;
    if let Some(resolved) = resolve_predefined_entity(&name) {
        if let Some(style) = state.style.as_mut() {
            style.css.push_str(resolved);
        } else {
            writer
                .write_event(Event::GeneralRef(gref.borrow()))
                .map_err(|_| SvgMalformed)?;
        }
    }
    Ok(())
}

fn handle_open_tag(
    e: &BytesStart<'_>,
    is_empty: bool,
    state: &mut SvgStreamState,
    writer: &mut Writer<Vec<u8>>,
    ctx: &mut RewriteContext<'_>,
) -> Result<(), SvgMalformed> {
    if !is_empty {
        state.open_depth += 1;
    }
    if state.skip_depth > 0 {
        if !is_empty {
            state.skip_depth += 1;
        }
        return Ok(());
    }
    if let Some(style) = state.style.as_mut() {
        if !is_empty {
            style.depth += 1;
        }
        return Ok(());
    }

    let tag_name = e.name();
    let qname = std::str::from_utf8(tag_name.as_ref()).map_err(|_| SvgMalformed)?;
    let lower = qname.to_ascii_lowercase();
    let local = xml_local_name(&lower);
    let attrs = parse_xml_attrs(e, state.xml_version)?;

    if should_strip_svg_element(local, &attrs, ctx) {
        if !is_empty {
            state.skip_depth = 1;
        }
        return Ok(());
    }

    state.saw_root = true;

    let out_tag = build_sanitized_tag(qname, local, &attrs, ctx);
    if local == "style" && !is_empty {
        state.style = Some(StyleCapture {
            start_tag: out_tag.into_owned(),
            depth: 1,
            css: String::new(),
        });
    } else if is_empty {
        writer
            .write_event(Event::Empty(out_tag))
            .map_err(|_| SvgMalformed)?;
    } else {
        writer
            .write_event(Event::Start(out_tag))
            .map_err(|_| SvgMalformed)?;
    }
    Ok(())
}

fn handle_end_tag(
    e: &BytesEnd<'_>,
    state: &mut SvgStreamState,
    writer: &mut Writer<Vec<u8>>,
    ctx: &mut RewriteContext<'_>,
) -> Result<(), SvgMalformed> {
    state.open_depth = state.open_depth.checked_sub(1).ok_or(SvgMalformed)?;
    if state.skip_depth > 0 {
        state.skip_depth -= 1;
        return Ok(());
    }
    if let Some(style) = state.style.as_mut() {
        style.depth -= 1;
        if style.depth == 0 {
            let Some(capture) = state.style.take() else {
                return Err(SvgMalformed);
            };
            let rewritten = ctx.rewrite_css(&capture.css);
            writer
                .write_event(Event::Start(capture.start_tag))
                .map_err(|_| SvgMalformed)?;
            if !rewritten.is_empty() {
                writer
                    .write_event(Event::Text(BytesText::new(&rewritten)))
                    .map_err(|_| SvgMalformed)?;
            }
            writer
                .write_event(Event::End(e.borrow()))
                .map_err(|_| SvgMalformed)?;
        }
        return Ok(());
    }
    writer
        .write_event(Event::End(e.borrow()))
        .map_err(|_| SvgMalformed)?;
    Ok(())
}

fn parse_xml_attrs(
    e: &BytesStart<'_>,
    version: XmlVersion,
) -> Result<Vec<(String, String)>, SvgMalformed> {
    let mut parsed = Vec::new();
    for attr_res in e.attributes() {
        let attr = attr_res.map_err(|_| SvgMalformed)?;
        let key = std::str::from_utf8(attr.key.as_ref())
            .map_err(|_| SvgMalformed)?
            .to_owned();
        let val = attr
            .normalized_value(version)
            .map_err(|_| SvgMalformed)?
            .into_owned();
        parsed.push((key, val));
    }
    Ok(parsed)
}

fn find_attr_local<'a>(attrs: &'a [(String, String)], local: &str) -> Option<&'a str> {
    attrs.iter().find_map(|(k, v)| {
        let lower = k.to_ascii_lowercase();
        (xml_local_name(&lower) == local).then_some(v.as_str())
    })
}

fn should_strip_svg_element(
    local: &str,
    attrs: &[(String, String)],
    ctx: &mut RewriteContext<'_>,
) -> bool {
    match local {
        "script" => {
            if let Some(raw) =
                find_attr_local(attrs, "src").or_else(|| find_attr_local(attrs, "href"))
            {
                ctx.record_resolved(
                    raw,
                    StaticResourceKind::ScriptStripped,
                    StaticMissingReason::ActiveCodeRemoved,
                );
            }
            true
        }
        "foreignobject" | "base" | "noscript" | "handler" | "listener" => true,
        "iframe" | "frame" => {
            if let Some(src) = find_attr_local(attrs, "src") {
                let _ = ctx.rewrite_ref(src, StaticResourceKind::Frame, false, false);
            }
            true
        }
        "meta" => {
            let is_refresh = find_attr_local(attrs, "http-equiv")
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("refresh"));
            if is_refresh {
                if let Some(content) = find_attr_local(attrs, "content")
                    && let Some(target) = extract_meta_refresh_url(content)
                {
                    ctx.record_resolved(
                        &target,
                        StaticResourceKind::Document,
                        StaticMissingReason::ExternalReferenceStripped,
                    );
                }
                true
            } else {
                false
            }
        }
        "link" => {
            if let Some(imagesrcset) = find_attr_local(attrs, "imagesrcset") {
                ctx.record_stripped_srcset(imagesrcset, StaticResourceKind::Image);
            }
            for (k, v) in attrs {
                let lower = k.to_ascii_lowercase();
                if xml_local_name(&lower) == "href" {
                    ctx.record_resolved(
                        v,
                        StaticResourceKind::Other,
                        StaticMissingReason::ExternalReferenceStripped,
                    );
                }
            }
            true
        }
        _ if is_object_element(local) => {
            if let Some(raw) = find_attr_local(attrs, "data")
                .or_else(|| find_attr_local(attrs, "src"))
                .or_else(|| find_attr_local(attrs, "codebase"))
            {
                ctx.record_resolved(
                    raw,
                    StaticResourceKind::Other,
                    StaticMissingReason::ActiveCodeRemoved,
                );
            }
            true
        }
        _ if is_smil_element(local) => {
            for (k, v) in attrs {
                let lower = k.to_ascii_lowercase();
                let attr_local = xml_local_name(&lower);
                if matches!(attr_local, "to" | "from" | "href")
                    && normalized_scheme(v.trim()).is_some()
                {
                    ctx.record_resolved(
                        v,
                        StaticResourceKind::Other,
                        StaticMissingReason::ActiveCodeRemoved,
                    );
                }
            }
            true
        }
        _ => false,
    }
}

fn build_sanitized_tag<'a>(
    qname: &'a str,
    local: &str,
    attrs: &[(String, String)],
    ctx: &mut RewriteContext<'_>,
) -> BytesStart<'a> {
    let mut out = BytesStart::new(qname);
    let mut markers = TagMarkers::default();

    for (k, v) in attrs {
        process_svg_attr(local, k, v, &mut out, &mut markers, ctx);
    }

    if let Some(ref url) = markers.missing_marker
        && !markers.has(MARKER_HAS_MISSING)
    {
        out.push_attribute(("data-goodfetch-missing", url.as_str()));
    }
    if markers.has(MARKER_ARIA_DISABLED) && !markers.has(MARKER_HAS_ARIA_DISABLED) {
        out.push_attribute(("aria-disabled", "true"));
    }
    if markers.has(MARKER_ACTIVE_STRIPPED) && !markers.has(MARKER_HAS_STRIPPED) {
        out.push_attribute(("data-goodfetch-stripped", "active"));
    }
    out
}

const MARKER_ACTIVE_STRIPPED: u8 = 1 << 0;
const MARKER_ARIA_DISABLED: u8 = 1 << 1;
const MARKER_HAS_MISSING: u8 = 1 << 2;
const MARKER_HAS_STRIPPED: u8 = 1 << 3;
const MARKER_HAS_ARIA_DISABLED: u8 = 1 << 4;

#[derive(Default)]
struct TagMarkers {
    missing_marker: Option<String>,
    flags: u8,
}

impl TagMarkers {
    fn set(&mut self, bit: u8) {
        self.flags |= bit;
    }

    const fn has(&self, bit: u8) -> bool {
        (self.flags & bit) != 0
    }
}

fn process_svg_attr(
    local: &str,
    k: &str,
    v: &str,
    out: &mut BytesStart<'_>,
    markers: &mut TagMarkers,
    ctx: &mut RewriteContext<'_>,
) {
    let lower = k.to_ascii_lowercase();
    let attr_local = xml_local_name(&lower);

    if is_universal_dropped_attr(attr_local) {
        return;
    }
    if attr_local == "ping" {
        for token in v.split_ascii_whitespace() {
            ctx.record_resolved(
                token,
                StaticResourceKind::Other,
                StaticMissingReason::ExternalReferenceStripped,
            );
        }
        return;
    }
    if attr_local == "attributionsrc" {
        ctx.record_resolved(
            v,
            StaticResourceKind::Other,
            StaticMissingReason::ExternalReferenceStripped,
        );
        return;
    }
    if attr_local == "style"
        || (SVG_PRESENTATION_URL_ATTRS.contains(&attr_local)
            && (v.contains('(') || v.contains('\\')))
    {
        let rewritten = ctx.rewrite_css(v);
        out.push_attribute((k, rewritten.as_str()));
        return;
    }
    if attr_local == "href" {
        rewrite_svg_href_attr(local, k, v, out, markers, ctx);
        return;
    }
    if matches!(attr_local, "src" | "poster" | "background") {
        let kind = if attr_local == "src" && matches!(local, "audio" | "video" | "source" | "track")
        {
            StaticResourceKind::Media
        } else {
            StaticResourceKind::Image
        };
        rewrite_svg_url_attr(k, v, kind, out, markers, ctx);
        return;
    }
    if attr_local == "srcset" {
        let kind = if local == "source" {
            StaticResourceKind::Media
        } else {
            StaticResourceKind::Image
        };
        let rewritten = ctx.rewrite_srcset(v, kind);
        if !rewritten.is_empty() {
            out.push_attribute((k, rewritten.as_str()));
        }
        return;
    }
    if matches!(attr_local, "action" | "formaction") {
        strip_svg_action_attr(k, v, out, markers, ctx);
        return;
    }

    if k == "data-goodfetch-missing" {
        markers.set(MARKER_HAS_MISSING);
    } else if k == "data-goodfetch-stripped" {
        markers.set(MARKER_HAS_STRIPPED);
    } else if k == "aria-disabled" {
        markers.set(MARKER_HAS_ARIA_DISABLED);
    }
    out.push_attribute((k, v));
}

fn rewrite_svg_href_attr(
    local: &str,
    k: &str,
    v: &str,
    out: &mut BytesStart<'_>,
    markers: &mut TagMarkers,
    ctx: &mut RewriteContext<'_>,
) {
    let is_anchor = matches!(local, "a" | "area");
    let kind = if is_anchor {
        StaticResourceKind::Document
    } else {
        StaticResourceKind::Image
    };
    match ctx.rewrite_ref(v, kind, is_anchor, true) {
        RefOutcome::Keep => out.push_attribute((k, v)),
        RefOutcome::Rewritten(rel) => out.push_attribute((k, rel.as_str())),
        RefOutcome::Missing(url) => {
            markers.missing_marker.get_or_insert(url);
            if is_anchor {
                markers.set(MARKER_ARIA_DISABLED);
            }
        }
        RefOutcome::ActiveRemoved => markers.set(MARKER_ACTIVE_STRIPPED),
    }
}

fn rewrite_svg_url_attr(
    k: &str,
    v: &str,
    kind: StaticResourceKind,
    out: &mut BytesStart<'_>,
    markers: &mut TagMarkers,
    ctx: &mut RewriteContext<'_>,
) {
    match ctx.rewrite_ref(v, kind, false, true) {
        RefOutcome::Keep => out.push_attribute((k, v)),
        RefOutcome::Rewritten(rel) => out.push_attribute((k, rel.as_str())),
        RefOutcome::Missing(url) => {
            markers.missing_marker.get_or_insert(url);
        }
        RefOutcome::ActiveRemoved => markers.set(MARKER_ACTIVE_STRIPPED),
    }
}

fn strip_svg_action_attr(
    k: &str,
    v: &str,
    out: &mut BytesStart<'_>,
    markers: &mut TagMarkers,
    ctx: &mut RewriteContext<'_>,
) {
    let trimmed = v.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        out.push_attribute((k, v));
        return;
    }
    let resolved =
        resolve_url(&ctx.effective_base, trimmed).map_or_else(|| trimmed.to_owned(), |(u, _)| u);
    let reason =
        if normalized_scheme(trimmed).is_some_and(|scheme| is_dangerous_scheme(&scheme, trimmed)) {
            StaticMissingReason::ActiveCodeRemoved
        } else {
            StaticMissingReason::ExternalReferenceStripped
        };
    ctx.record_missing(resolved.clone(), StaticResourceKind::Other, reason);
    markers.missing_marker.get_or_insert(resolved);
}
