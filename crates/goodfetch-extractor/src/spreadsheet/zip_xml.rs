//! Shared bounded ZIP container and strict XML helpers for OOXML (`.xlsx`,
//! `.pptx`) and `OpenDocument` (`.ods`, `.odp`) parsers (spec #4755, #4855).
//!
//! Enforces a single [`ExpansionBudget`] across every required package part,
//! sanitizes every archive path via [`sanitize_archive_path`], rejects
//! `<!DOCTYPE` / `<!ENTITY` via [`reject_xml_dtd_or_entity`], and refuses
//! encrypted containers and external relationships without network or disk I/O.

use std::collections::BTreeMap;
use std::io::Cursor;

use goodfetch_protocol::page::Metadata;
use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::{BytesRef, BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use zip::ZipArchive;
use zip::result::ZipError;

use crate::bounded_io::{
    ExpansionBudget, decode_text_bytes_for, limit_exceeded_error, read_bounded,
    reject_xml_dtd_or_entity, sanitize_archive_path, unreadable_document_error,
};
use crate::convert_error::ConvertError;
use crate::whitespace::collapsed;

/// Maximum spaces expanded for a single `OpenDocument` `<text:s text:c="N"/>` element.
const MAX_OPENDOCUMENT_SPACE_REPEAT: usize = 1_024;

/// Compound File Binary (OLE2) magic bytes — also used by password-encrypted
/// OOXML packages wrapped in an OLE2 `EncryptedPackage` container.
const CFB_MAGIC: &[u8; 8] = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1";

/// Bounded, read-only ZIP package over caller-supplied bytes.
pub(super) struct BoundedZipPackage<'a> {
    archive: ZipArchive<Cursor<&'a [u8]>>,
    exact_index: BTreeMap<String, usize>,
    lower_index: BTreeMap<String, usize>,
}

impl<'a> BoundedZipPackage<'a> {
    /// Opens a ZIP-based Office/OpenDocument package and validates every entry
    /// path against path traversal and `budget.limits().max_entries`.
    pub(super) fn open(bytes: &'a [u8], budget: &ExpansionBudget) -> Result<Self, ConvertError> {
        if bytes.starts_with(CFB_MAGIC) {
            return Err(unreadable_document_error(
                "document is wrapped in an encrypted or legacy OLE2 container and cannot be read without a password".to_owned(),
            ));
        }

        let archive = ZipArchive::new(Cursor::new(bytes)).map_err(map_zip_error)?;
        let count = archive.len();
        if count > budget.limits().max_entries {
            return Err(limit_exceeded_error(format!(
                "ZIP package entry count ({count}) exceeded limit ({})",
                budget.limits().max_entries
            )));
        }

        let mut exact_index = BTreeMap::new();
        let mut lower_index = BTreeMap::new();

        for idx in 0..count {
            let raw_name = match archive.name_for_index(idx) {
                Some(Ok(name)) => name,
                Some(Err(err)) => return Err(map_zip_error(err)),
                None => {
                    return Err(unreadable_document_error(format!(
                        "ZIP package entry at index {idx} has no readable name"
                    )));
                }
            };

            let is_dir = raw_name.ends_with('/') || raw_name.ends_with('\\');
            let trimmed = raw_name.trim_end_matches(['/', '\\']);
            let normalized = sanitize_archive_path(trimmed)?;
            if is_dir {
                continue;
            }

            let lower = normalized.to_ascii_lowercase();
            exact_index.entry(normalized).or_insert(idx);
            lower_index.entry(lower).or_insert(idx);
        }

        Ok(Self {
            archive,
            exact_index,
            lower_index,
        })
    }

    /// Reads raw bytes for `path` (if present in the package) under `budget`.
    pub(super) fn read_part_bytes(
        &mut self,
        path: &str,
        budget: &mut ExpansionBudget,
    ) -> Result<Option<Vec<u8>>, ConvertError> {
        let normalized = sanitize_archive_path(path)?;
        let Some(&idx) = self
            .exact_index
            .get(&normalized)
            .or_else(|| self.lower_index.get(&normalized.to_ascii_lowercase()))
        else {
            return Ok(None);
        };

        budget.reserve_entry()?;
        let entry = self.archive.by_index(idx).map_err(map_zip_error)?;
        if entry.encrypted() {
            return Err(unreadable_document_error(format!(
                "ZIP package member `{normalized}` is encrypted and cannot be read without a password"
            )));
        }

        let bytes = read_bounded(entry, budget.limits().max_member_bytes, budget)?;
        Ok(Some(bytes))
    }

    /// Reads an XML member under `budget`, rejecting any `<!DOCTYPE` or
    /// `<!ENTITY` declaration before decoding text strictly per ADR 0119.
    pub(super) fn read_xml_part(
        &mut self,
        path: &str,
        budget: &mut ExpansionBudget,
    ) -> Result<Option<String>, ConvertError> {
        let Some(raw) = self.read_part_bytes(path, budget)? else {
            return Ok(None);
        };
        reject_xml_dtd_or_entity(&raw)?;
        let decoded = decode_text_bytes_for(&raw, "application/xml", None, None)?;
        Ok(Some(decoded.text))
    }
}

fn map_zip_error(err: ZipError) -> ConvertError {
    match err {
        ZipError::UnsupportedArchive(msg) if msg.to_ascii_lowercase().contains("password") => {
            unreadable_document_error(
                "ZIP package contains an encrypted member that cannot be read without a password"
                    .to_owned(),
            )
        }
        other => unreadable_document_error(format!("invalid or unreadable ZIP package: {other}")),
    }
}

/// Strict XML event and nesting-depth guard enforcing `O(N)` scanning bounds.
pub(super) struct XmlGuard {
    events_seen: usize,
    max_events: usize,
    depth: usize,
    max_depth: usize,
}

impl XmlGuard {
    /// Creates a new guard with the configured event and nesting-depth ceilings.
    pub(super) const fn new(max_events: usize, max_depth: usize) -> Self {
        Self {
            events_seen: 0,
            max_events,
            depth: 0,
            max_depth,
        }
    }

    /// Charges one XML event against `max_events`.
    pub(super) fn tick(&mut self) -> Result<(), ConvertError> {
        self.events_seen = self.events_seen.saturating_add(1);
        if self.events_seen > self.max_events {
            return Err(limit_exceeded_error(format!(
                "XML event count exceeded safety limit ({})",
                self.max_events
            )));
        }
        Ok(())
    }

    /// Enters one XML element nesting level.
    pub(super) fn enter(&mut self) -> Result<(), ConvertError> {
        self.depth = self.depth.saturating_add(1);
        if self.depth > self.max_depth {
            return Err(limit_exceeded_error(format!(
                "XML nesting depth ({}) exceeded safety limit ({})",
                self.depth, self.max_depth
            )));
        }
        Ok(())
    }

    /// Leaves one XML element nesting level.
    pub(super) fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }
}

/// Builds a strict `quick_xml::Reader` over decoded XML text.
pub(super) fn xml_reader(xml: &str) -> Reader<&[u8]> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().check_end_names = true;
    reader
}

/// Reads the next XML event while charging `guard` and mapping malformed XML
/// to [`ConvertError::Invalid`] (`UnreadableDocument`).
pub(super) fn next_xml_event<'a>(
    reader: &mut Reader<&'a [u8]>,
    guard: &mut XmlGuard,
) -> Result<Event<'a>, ConvertError> {
    guard.tick()?;
    let event = reader
        .read_event()
        .map_err(|err| unreadable_document_error(format!("malformed XML content: {err}")))?;
    match &event {
        Event::Start(_) => guard.enter()?,
        Event::End(_) => guard.leave(),
        Event::DocType(_) => {
            return Err(unreadable_document_error(
                "XML document contains a disallowed `<!DOCTYPE` declaration".to_owned(),
            ));
        }
        _ => {}
    }
    Ok(event)
}

/// Resolves an XML general or character reference (`&amp;`, `&#10;`, etc.)
/// without permitting custom/external entities.
pub(super) fn decode_xml_ref(reference: &BytesRef<'_>) -> Result<String, ConvertError> {
    if let Some(ch) = reference
        .resolve_char_ref()
        .map_err(|err| unreadable_document_error(format!("invalid XML character ref: {err}")))?
    {
        return Ok(ch.to_string());
    }
    let name = reference
        .decode()
        .map_err(|err| unreadable_document_error(format!("invalid XML entity name: {err}")))?;
    let resolved = resolve_predefined_entity(&name).ok_or_else(|| {
        unreadable_document_error(format!(
            "XML document uses disallowed or undeclared entity `&{name};`"
        ))
    })?;
    Ok(resolved.to_owned())
}

/// Appends decoded XML text, CDATA, or predefined/character entity reference to `out`.
pub(super) fn append_xml_text_event(
    event: &Event<'_>,
    out: &mut String,
) -> Result<bool, ConvertError> {
    match event {
        Event::Text(text) => {
            let decoded = text
                .decode()
                .map_err(|err| unreadable_document_error(format!("invalid XML text: {err}")))?;
            out.push_str(&decoded);
            Ok(true)
        }
        Event::CData(cdata) => {
            let decoded = cdata
                .decode()
                .map_err(|err| unreadable_document_error(format!("invalid XML CDATA: {err}")))?;
            out.push_str(&decoded);
            Ok(true)
        }
        Event::GeneralRef(reference) => {
            out.push_str(&decode_xml_ref(reference)?);
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn attr_matching(
    element: &BytesStart<'_>,
    mut predicate: impl FnMut(quick_xml::name::QName<'_>) -> bool,
) -> Result<Option<String>, ConvertError> {
    for attr in element.attributes() {
        let attr = attr
            .map_err(|err| unreadable_document_error(format!("malformed XML attribute: {err}")))?;
        if predicate(attr.key) {
            let value = attr
                .normalized_value(XmlVersion::Explicit1_0)
                .map_err(|err| {
                    unreadable_document_error(format!("malformed XML attribute value: {err}"))
                })?;
            return Ok(Some(value.into_owned()));
        }
    }
    Ok(None)
}

/// Returns the first attribute whose local name equals `local`.
pub(super) fn attr_local(
    element: &BytesStart<'_>,
    local: &[u8],
) -> Result<Option<String>, ConvertError> {
    attr_matching(element, |key| key.local_name().as_ref() == local)
}

/// Resolves an OOXML relationship identifier attribute (`r:id`, or any
/// namespace-prefixed `*:id`, lazily falling back to unprefixed `id`).
pub(super) fn attr_rel_id(element: &BytesStart<'_>) -> Result<Option<String>, ConvertError> {
    attr_matching(element, |key| key.as_ref() == b"r:id")?
        .map_or_else(
            || {
                attr_matching(element, |key| {
                    key.as_ref() != b"id" && key.local_name().as_ref() == b"id"
                })
            },
            |id| Ok(Some(id)),
        )?
        .map_or_else(|| attr_local(element, b"id"), |id| Ok(Some(id)))
}

/// Expands an `OpenDocument` `<text:s text:c="N"/>` element into `out` under a
/// strict space-repeat cap.
pub(super) fn append_opendocument_spaces(
    e: &BytesStart<'_>,
    out: &mut String,
) -> Result<(), ConvertError> {
    let count: usize = match attr_local(e, b"c")? {
        Some(raw) => raw.trim().parse().map_err(|_| {
            unreadable_document_error(format!("OpenDocument `<text:s c=\"{raw}\">` is invalid"))
        })?,
        None => 1,
    };
    if count > MAX_OPENDOCUMENT_SPACE_REPEAT {
        return Err(limit_exceeded_error(format!(
            "OpenDocument `<text:s c=\"{count}\">` exceeded space-repeat limit ({MAX_OPENDOCUMENT_SPACE_REPEAT})"
        )));
    }
    for _ in 0..count {
        out.push(' ');
    }
    Ok(())
}

/// A sanitized internal OOXML relationship entry from a `.rels` part.
#[derive(Clone, Debug)]
pub(super) struct OoxmlRel {
    /// Relationship identifier (`r:id`, e.g., `rId1`).
    pub(super) id: String,
    /// Relationship type URI.
    pub(super) rel_type: String,
    /// Sanitized package-relative target path (never external).
    pub(super) target: String,
}

/// Parses an OOXML `.rels` XML document, resolving internal targets relative to
/// `owner_part` and dropping any `TargetMode="External"` relationships.
pub(super) fn parse_ooxml_relationships(
    xml: &str,
    owner_part: &str,
    max_events: usize,
    max_depth: usize,
) -> Result<Vec<OoxmlRel>, ConvertError> {
    let mut reader = xml_reader(xml);
    let mut guard = XmlGuard::new(max_events, max_depth);
    let mut rels = Vec::new();

    loop {
        match next_xml_event(&mut reader, &mut guard)? {
            Event::Start(ref e) | Event::Empty(ref e)
                if e.local_name().as_ref() == b"Relationship" =>
            {
                let target_mode = attr_local(e, b"TargetMode")?;
                if target_mode
                    .as_deref()
                    .is_some_and(|mode| mode.eq_ignore_ascii_case("External"))
                {
                    continue;
                }
                let Some(id) = attr_local(e, b"Id")? else {
                    continue;
                };
                let Some(raw_target) = attr_local(e, b"Target")? else {
                    continue;
                };
                if looks_like_external_uri(&raw_target) {
                    continue;
                }
                let rel_type = attr_local(e, b"Type")?.unwrap_or_default();
                let target = resolve_ooxml_target(owner_part, &raw_target)?;
                rels.push(OoxmlRel {
                    id,
                    rel_type,
                    target,
                });
            }
            Event::Eof => break,
            _ => {}
        }
    }

    Ok(rels)
}

fn looks_like_external_uri(target: &str) -> bool {
    let trimmed = target.trim();
    if let Some((scheme, rest)) = trimmed.split_once(':')
        && rest.starts_with("//")
        && !scheme.is_empty()
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return true;
    }
    trimmed.to_ascii_lowercase().starts_with("mailto:")
}

/// Resolves an OOXML relationship `raw_target` relative to `owner_part` (for
/// example `owner_part = "ppt/slides/slide1.xml"`, `raw_target =
/// "../notesSlides/notesSlide1.xml"` -> `"ppt/notesSlides/notesSlide1.xml"`),
/// rejecting package-root escapes, drive prefixes, and NUL bytes.
pub(super) fn resolve_ooxml_target(
    owner_part: &str,
    raw_target: &str,
) -> Result<String, ConvertError> {
    if raw_target.is_empty() || raw_target.contains('\0') {
        return Err(unreadable_document_error(
            "OOXML relationship target is empty or contains a NUL byte".to_owned(),
        ));
    }

    if let Some(root_rel) = raw_target.strip_prefix(['/', '\\']) {
        return sanitize_archive_path(root_rel);
    }

    if let [drive, b':', ..] = raw_target.as_bytes()
        && drive.is_ascii_alphabetic()
    {
        return Err(unreadable_document_error(format!(
            "OOXML relationship target `{raw_target}` contains a drive prefix"
        )));
    }

    let mut stack: Vec<&str> = match owner_part.rsplit_once('/') {
        Some((dir, _)) if !dir.is_empty() => dir.split('/').collect(),
        _ => Vec::new(),
    };

    for seg in raw_target.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                if stack.pop().is_none() {
                    return Err(unreadable_document_error(format!(
                        "OOXML relationship target `{raw_target}` escapes package root"
                    )));
                }
            }
            part => stack.push(part),
        }
    }

    let joined = stack.join("/");
    sanitize_archive_path(&joined)
}

/// Checks `OpenDocument` `META-INF/manifest.xml` (when present) and refuses
/// encrypted `OpenDocument` archives cleanly.
pub(super) fn reject_opendocument_encryption(
    package: &mut BoundedZipPackage<'_>,
    budget: &mut ExpansionBudget,
    max_events: usize,
    max_depth: usize,
) -> Result<(), ConvertError> {
    let Some(xml) = package.read_xml_part("META-INF/manifest.xml", budget)? else {
        return Ok(());
    };
    let mut reader = xml_reader(&xml);
    let mut guard = XmlGuard::new(max_events, max_depth);
    loop {
        match next_xml_event(&mut reader, &mut guard)? {
            Event::Start(ref e) | Event::Empty(ref e)
                if e.local_name().as_ref() == b"encryption-data" =>
            {
                return Err(unreadable_document_error(
                    "OpenDocument package is encrypted and cannot be read without a password"
                        .to_owned(),
                ));
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(())
}

/// Returns an empty protocol [`Metadata`] value.
pub(super) fn empty_metadata() -> Metadata {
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

/// Extracts optional Dublin Core metadata from OOXML `docProps/core.xml` or
/// `OpenDocument` `meta.xml` under `budget`.
pub(super) fn read_package_metadata(
    package: &mut BoundedZipPackage<'_>,
    path: &str,
    budget: &mut ExpansionBudget,
    max_events: usize,
    max_depth: usize,
) -> Result<Metadata, ConvertError> {
    let Some(xml) = package.read_xml_part(path, budget)? else {
        return Ok(empty_metadata());
    };
    parse_dc_metadata_xml(&xml, max_events, max_depth)
}

fn parse_dc_metadata_xml(
    xml: &str,
    max_events: usize,
    max_depth: usize,
) -> Result<Metadata, ConvertError> {
    let mut metadata = empty_metadata();
    let mut reader = xml_reader(xml);
    let mut guard = XmlGuard::new(max_events, max_depth);
    let mut active_tag: Option<String> = None;
    let mut buf = String::new();

    loop {
        let event = next_xml_event(&mut reader, &mut guard)?;
        match &event {
            Event::Start(e) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                if matches!(
                    name.as_str(),
                    "title"
                        | "description"
                        | "language"
                        | "creator"
                        | "initial-creator"
                        | "subject"
                        | "keywords"
                        | "keyword"
                ) {
                    active_tag = Some(name);
                    buf.clear();
                }
            }
            Event::End(_) => {
                if let Some(tag) = active_tag.take() {
                    let value = collapsed(&buf);
                    if !value.is_empty() {
                        match tag.as_str() {
                            "title" if metadata.title.is_none() => metadata.title = Some(value),
                            "description" if metadata.description.is_none() => {
                                metadata.description = Some(value);
                            }
                            "language" if metadata.lang.is_none() => metadata.lang = Some(value),
                            "creator" | "initial-creator" => {
                                metadata.meta.entry("author".to_owned()).or_insert(value);
                            }
                            "subject" => {
                                metadata.meta.entry("subject".to_owned()).or_insert(value);
                            }
                            "keywords" | "keyword" => {
                                metadata.meta.entry("keywords".to_owned()).or_insert(value);
                            }
                            _ => {}
                        }
                    }
                    buf.clear();
                }
            }
            Event::Eof => break,
            _ if active_tag.is_some() => {
                let _ = append_xml_text_event(&event, &mut buf)?;
            }
            _ => {}
        }
    }

    Ok(metadata)
}
