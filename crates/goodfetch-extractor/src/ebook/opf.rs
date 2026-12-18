//! EPUB `META-INF/container.xml` and OPF (`<package>`, `<metadata>`,
//! `<manifest>`, `<spine>`) bounded `quick-xml` parsers (spec #4755, #4859).

use std::collections::BTreeMap;

use goodfetch_protocol::page::Metadata;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};

use super::EbookFormat;
use super::path::resolve_opf_href;
use super::xhtml_text::{decode_xml_entities, resolve_named_or_char_ref};
use crate::bounded_io::{checked_capacity, limit_exceeded_error, unreadable_document_error};
use crate::convert_error::ConvertError;
use crate::whitespace;

const MAX_XML_DEPTH: usize = 128;

#[derive(Clone, Debug)]
pub(super) struct ManifestItem {
    pub href: String,
    pub media_type: String,
}

#[derive(Clone, Debug)]
pub(super) struct SpineItemRef {
    pub idref: String,
    pub linear: bool,
}

#[derive(Clone, Debug)]
pub(super) struct ParsedOpf {
    pub format: EbookFormat,
    pub metadata: Metadata,
    pub manifest: BTreeMap<String, ManifestItem>,
    pub spine: Vec<SpineItemRef>,
}

/// Extracts the primary OPF `full-path` from `META-INF/container.xml`.
pub(super) fn parse_container_rootfile(xml: &str) -> Result<String, ConvertError> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut depth = 0_usize;
    let mut fallback_path: Option<String> = None;

    loop {
        match reader.read_event().map_err(|err| {
            unreadable_document_error(format!("malformed `META-INF/container.xml`: {err}"))
        })? {
            Event::Start(start) => {
                depth += 1;
                if depth > MAX_XML_DEPTH {
                    return Err(limit_exceeded_error(
                        "EPUB container.xml nesting depth exceeded limit".to_owned(),
                    ));
                }
                if let Some(found) = inspect_rootfile(&start, &mut fallback_path) {
                    return Ok(found);
                }
            }
            Event::Empty(start) => {
                if let Some(found) = inspect_rootfile(&start, &mut fallback_path) {
                    return Ok(found);
                }
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
            }
            Event::Eof => break,
            _ => {}
        }
    }

    fallback_path.ok_or_else(|| {
        unreadable_document_error(
            "`META-INF/container.xml` does not declare a `<rootfile full-path=...>`".to_owned(),
        )
    })
}

fn inspect_rootfile(start: &BytesStart<'_>, fallback: &mut Option<String>) -> Option<String> {
    if !local_name_eq(start.name().as_ref(), b"rootfile") {
        return None;
    }
    let full_path = attr_value(start, b"full-path")?;
    let media_type = attr_value(start, b"media-type");
    if media_type.as_deref().is_some_and(|mt| {
        mt.trim()
            .eq_ignore_ascii_case("application/oebps-package+xml")
    }) {
        return Some(full_path);
    }
    if fallback.is_none() {
        *fallback = Some(full_path);
    }
    None
}

/// Parses an OPF 2.x or 3.x package document in a single bounded `O(N)` pass.
pub(super) fn parse_opf_document(
    xml: &str,
    opf_dir: &str,
    max_entries: usize,
) -> Result<ParsedOpf, ConvertError> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);

    let mut state = OpfParserState {
        format: EbookFormat::Epub2,
        metadata: empty_metadata(),
        manifest: BTreeMap::new(),
        spine: Vec::with_capacity(checked_capacity(32, max_entries)),
        in_metadata: false,
        in_manifest: false,
        in_spine: false,
        current_meta_tag: None,
        current_meta_buf: String::new(),
    };
    let mut depth = 0_usize;

    loop {
        match reader.read_event().map_err(|err| {
            unreadable_document_error(format!("malformed EPUB OPF package document: {err}"))
        })? {
            Event::Start(start) => {
                depth += 1;
                if depth > MAX_XML_DEPTH {
                    return Err(limit_exceeded_error(
                        "EPUB OPF XML nesting depth exceeded limit".to_owned(),
                    ));
                }
                state.handle_start(&start, opf_dir, max_entries, false)?;
            }
            Event::Empty(start) => {
                state.handle_start(&start, opf_dir, max_entries, true)?;
            }
            Event::Text(text) => {
                if state.current_meta_tag.is_some()
                    && let Ok(decoded) = text.decode()
                {
                    state
                        .current_meta_buf
                        .push_str(&decode_xml_entities(&decoded));
                }
            }
            Event::CData(cdata) => {
                if state.current_meta_tag.is_some()
                    && let Ok(raw) = std::str::from_utf8(cdata.as_ref())
                {
                    state.current_meta_buf.push_str(raw);
                }
            }
            Event::GeneralRef(entity) => {
                if state.current_meta_tag.is_some()
                    && let Ok(name) = entity.decode()
                    && let Some(resolved) = resolve_named_or_char_ref(&name)
                {
                    state.current_meta_buf.push_str(&resolved);
                }
            }
            Event::End(end) => {
                depth = depth.saturating_sub(1);
                let local = local_name_string(end.name().as_ref());
                if local == "metadata" {
                    state.in_metadata = false;
                } else if local == "manifest" {
                    state.in_manifest = false;
                } else if local == "spine" {
                    state.in_spine = false;
                }
                if let Some(meta_key) = state.current_meta_tag.take() {
                    record_metadata_value(&mut state.metadata, &meta_key, &state.current_meta_buf);
                    state.current_meta_buf.clear();
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }

    Ok(ParsedOpf {
        format: state.format,
        metadata: state.metadata,
        manifest: state.manifest,
        spine: state.spine,
    })
}

struct OpfParserState {
    format: EbookFormat,
    metadata: Metadata,
    manifest: BTreeMap<String, ManifestItem>,
    spine: Vec<SpineItemRef>,
    in_metadata: bool,
    in_manifest: bool,
    in_spine: bool,
    current_meta_tag: Option<String>,
    current_meta_buf: String,
}

impl OpfParserState {
    fn handle_start(
        &mut self,
        start: &BytesStart<'_>,
        opf_dir: &str,
        max_entries: usize,
        is_empty: bool,
    ) -> Result<(), ConvertError> {
        let local = local_name_string(start.name().as_ref());
        match local.as_str() {
            "package" => {
                if let Some(version) = attr_value(start, b"version") {
                    let trimmed = version.trim();
                    if trimmed.starts_with("3.") || trimmed == "3" {
                        self.format = EbookFormat::Epub3;
                    } else {
                        self.format = EbookFormat::Epub2;
                    }
                    if !trimmed.is_empty() {
                        self.metadata
                            .meta
                            .entry("epub_version".to_owned())
                            .or_insert_with(|| trimmed.to_owned());
                    }
                }
            }
            "metadata" if !is_empty => self.in_metadata = true,
            "manifest" if !is_empty => self.in_manifest = true,
            "spine" if !is_empty => self.in_spine = true,
            "meta" if self.in_metadata => {
                if let (Some(name), Some(content)) =
                    (attr_value(start, b"name"), attr_value(start, b"content"))
                {
                    record_metadata_value(&mut self.metadata, &name.to_ascii_lowercase(), &content);
                } else if !is_empty && let Some(prop) = attr_value(start, b"property") {
                    self.current_meta_tag = Some(prop.to_ascii_lowercase());
                    self.current_meta_buf.clear();
                }
            }
            tag if self.in_metadata && !is_empty => {
                if matches!(
                    tag,
                    "title"
                        | "creator"
                        | "language"
                        | "description"
                        | "publisher"
                        | "identifier"
                        | "date"
                        | "rights"
                        | "subject"
                ) {
                    self.current_meta_tag = Some(tag.to_owned());
                    self.current_meta_buf.clear();
                }
            }
            "item" if self.in_manifest => {
                if self.manifest.len() >= max_entries {
                    return Err(limit_exceeded_error(format!(
                        "EPUB manifest item count exceeded limit ({max_entries})"
                    )));
                }
                if let (Some(id), Some(raw_href)) =
                    (attr_value(start, b"id"), attr_value(start, b"href"))
                {
                    let resolved_href = resolve_opf_href(opf_dir, &raw_href)?;
                    let media_type = attr_value(start, b"media-type")
                        .unwrap_or_default()
                        .trim()
                        .to_ascii_lowercase();
                    self.manifest.insert(
                        id,
                        ManifestItem {
                            href: resolved_href,
                            media_type,
                        },
                    );
                }
            }
            "itemref" if self.in_spine => {
                if self.spine.len() >= max_entries {
                    return Err(limit_exceeded_error(format!(
                        "EPUB spine chapter count exceeded limit ({max_entries})"
                    )));
                }
                if let Some(idref) = attr_value(start, b"idref") {
                    let linear = !attr_value(start, b"linear")
                        .is_some_and(|v| v.trim().eq_ignore_ascii_case("no"));
                    self.spine.push(SpineItemRef { idref, linear });
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn record_metadata_value(metadata: &mut Metadata, key: &str, raw_value: &str) {
    let cleaned = whitespace::collapsed(raw_value);
    if cleaned.is_empty() {
        return;
    }
    match key {
        "title" if metadata.title.is_none() => metadata.title = Some(cleaned),
        "description" if metadata.description.is_none() => metadata.description = Some(cleaned),
        "language" if metadata.lang.is_none() => metadata.lang = Some(cleaned),
        other => {
            metadata.meta.entry(other.to_owned()).or_insert(cleaned);
        }
    }
}

fn local_name_eq(raw: &[u8], expected: &[u8]) -> bool {
    let slice = raw
        .iter()
        .rposition(|&b| b == b':')
        .map_or(raw, |pos| &raw[pos + 1..]);
    slice.eq_ignore_ascii_case(expected)
}

fn local_name_string(raw: &[u8]) -> String {
    let slice = raw
        .iter()
        .rposition(|&b| b == b':')
        .map_or(raw, |pos| &raw[pos + 1..]);
    String::from_utf8_lossy(slice).to_ascii_lowercase()
}

fn attr_value(start: &BytesStart<'_>, expected: &[u8]) -> Option<String> {
    for attr in start.attributes().flatten() {
        if local_name_eq(attr.key.as_ref(), expected) {
            let raw = attr
                .normalized_value(XmlVersion::Implicit1_0)
                .ok()
                .map_or_else(
                    || String::from_utf8_lossy(attr.value.as_ref()).into_owned(),
                    std::borrow::Cow::into_owned,
                );
            return Some(decode_xml_entities(&raw));
        }
    }
    None
}

fn empty_metadata() -> Metadata {
    Metadata {
        title: None,
        description: None,
        canonical: None,
        lang: None,
        open_graph: Vec::new(),
        twitter: Vec::new(),
        json_ld: Vec::new(),
        microdata: Vec::new(),
        meta: BTreeMap::new(),
    }
}
