//! Shared bounded ZIP container, strict XML event/depth/entity guards, OOXML
//! relationship resolution, `OpenDocument` encryption refusal, and Dublin Core
//! metadata extraction for `.xlsx`, `.pptx`, `.ods`, `.odp`, `.docx`, `.odt`,
//! and `.epub` parsers (spec #4755, #4854, #4855, #4859).
//!
//! Enforces a single [`ExpansionBudget`] across every inspected entry and
//! decompressed part, sanitizes every archive path via [`sanitize_archive_path`],
//! rejects encrypted ZIP entries upfront, rejects `<!DOCTYPE` / `<!ENTITY` via
//! [`reject_xml_dtd_or_entity`], and refuses external relationships without
//! network or disk I/O.

use std::collections::BTreeMap;
use std::io::Cursor;

use goodfetch_protocol::page::Metadata;
use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::{BytesRef, BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use zip::ZipArchive;
use zip::result::ZipError;

use crate::bounded_io::cfb::CFB_MAGIC;
#[cfg(doc)]
use crate::bounded_io::reject_xml_dtd_or_entity;
use crate::bounded_io::{
    DecodedText, ExpansionBudget, decode_xml_bounded, limit_exceeded_error, read_bounded,
    sanitize_archive_path, unreadable_document_error,
};
use crate::convert_error::ConvertError;
use crate::whitespace::collapsed;

/// Maximum spaces expanded for a single `OpenDocument` `<text:s text:c="N"/>` element.
const MAX_OPENDOCUMENT_SPACE_REPEAT: usize = 1_024;

/// Bounded, read-only ZIP package over caller-supplied bytes.
pub(crate) struct BoundedZipPackage<'a> {
    archive: ZipArchive<Cursor<&'a [u8]>>,
    exact_index: BTreeMap<String, usize>,
    lower_index: BTreeMap<String, usize>,
}

impl<'a> BoundedZipPackage<'a> {
    /// Opens a ZIP-based container, charging every central-directory entry
    /// against `budget`, rejecting ZIP-encrypted entries upfront, and
    /// sanitizing every entry path against traversal.
    pub(crate) fn open(
        bytes: &'a [u8],
        budget: &mut ExpansionBudget,
    ) -> Result<Self, ConvertError> {
        if bytes.starts_with(CFB_MAGIC) {
            return Err(unreadable_document_error(
                "document is wrapped in an encrypted or legacy OLE2 container and cannot be read without a password".to_owned(),
            ));
        }

        let mut archive = ZipArchive::new(Cursor::new(bytes)).map_err(map_zip_error)?;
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
            budget.reserve_entry()?;
            let entry = archive.by_index_raw(idx).map_err(map_zip_error)?;
            let raw_name = entry.name().map_err(map_zip_error)?.into_owned();
            if entry.encrypted() {
                return Err(unreadable_document_error(format!(
                    "ZIP package member `{raw_name}` is encrypted and cannot be read without a password"
                )));
            }
            let is_dir = entry.is_dir() || raw_name.ends_with('/') || raw_name.ends_with('\\');
            drop(entry);

            if is_dir {
                if raw_name.starts_with(['/', '\\']) {
                    let _ = sanitize_archive_path(&raw_name)?;
                }
                let trimmed = raw_name.trim_end_matches(['/', '\\']);
                if !trimmed.is_empty() {
                    let _ = sanitize_archive_path(trimmed)?;
                }
                continue;
            }

            let normalized = sanitize_archive_path(&raw_name)?;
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

    fn lookup_index(&self, normalized: &str) -> Option<usize> {
        self.exact_index
            .get(normalized)
            .or_else(|| self.lower_index.get(&normalized.to_ascii_lowercase()))
            .copied()
    }

    /// Returns whether the package holds a member at `path` (matching exact
    /// normalized path first, then ASCII case-insensitively).
    pub(crate) fn contains(&self, path: &str) -> Result<bool, ConvertError> {
        let normalized = sanitize_archive_path(path)?;
        Ok(self.lookup_index(&normalized).is_some())
    }

    /// Reads raw bytes for `path` (if present in the package) under `budget`.
    pub(crate) fn read_part_bytes(
        &mut self,
        path: &str,
        budget: &mut ExpansionBudget,
    ) -> Result<Option<Vec<u8>>, ConvertError> {
        let normalized = sanitize_archive_path(path)?;
        let Some(idx) = self.lookup_index(&normalized) else {
            return Ok(None);
        };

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
    /// `<!ENTITY` declaration before decoding text strictly per ADR 0119 and
    /// preserving resolved encoding metadata.
    pub(crate) fn read_xml_decoded(
        &mut self,
        path: &str,
        budget: &mut ExpansionBudget,
    ) -> Result<Option<DecodedText>, ConvertError> {
        let Some(raw) = self.read_part_bytes(path, budget)? else {
            return Ok(None);
        };
        Ok(Some(decode_xml_bounded(&raw)?))
    }

    /// Reads an XML member's decoded UTF-8 text under `budget`.
    pub(crate) fn read_xml_part(
        &mut self,
        path: &str,
        budget: &mut ExpansionBudget,
    ) -> Result<Option<String>, ConvertError> {
        Ok(self
            .read_xml_decoded(path, budget)?
            .map(|decoded| decoded.text))
    }
}

fn map_zip_error(err: ZipError) -> ConvertError {
    match err {
        ZipError::UnsupportedArchive(msg)
            if msg.to_ascii_lowercase().contains("password")
                || msg.to_ascii_lowercase().contains("encrypt") =>
        {
            unreadable_document_error(
                "ZIP package contains an encrypted member that cannot be read without a password"
                    .to_owned(),
            )
        }
        other => unreadable_document_error(format!("invalid or unreadable ZIP package: {other}")),
    }
}

/// Strict XML event and nesting-depth guard enforcing `O(N)` scanning bounds.
pub(crate) struct XmlGuard {
    events_seen: usize,
    max_events: usize,
    depth: usize,
    max_depth: usize,
}

impl XmlGuard {
    /// Creates a new guard with the configured event and nesting-depth ceilings.
    pub(crate) const fn new(max_events: usize, max_depth: usize) -> Self {
        Self {
            events_seen: 0,
            max_events,
            depth: 0,
            max_depth,
        }
    }

    /// Charges one XML event against `max_events`.
    pub(crate) fn tick(&mut self) -> Result<(), ConvertError> {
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
    pub(crate) fn enter(&mut self) -> Result<(), ConvertError> {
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
    pub(crate) fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }
}

/// Builds a strict `quick_xml::Reader` over decoded XML text.
pub(crate) fn xml_reader(xml: &str) -> Reader<&[u8]> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().check_end_names = true;
    reader
}

/// Reads the next XML event while charging `guard` and mapping malformed XML
/// to [`ConvertError::Invalid`] (`UnreadableDocument`).
pub(crate) fn next_xml_event<'a>(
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
/// directly into `out` without permitting custom/external entities.
pub(crate) fn push_xml_ref(out: &mut String, reference: &BytesRef<'_>) -> Result<(), ConvertError> {
    if let Some(ch) = reference
        .resolve_char_ref()
        .map_err(|err| unreadable_document_error(format!("invalid XML character ref: {err}")))?
    {
        out.push(ch);
        return Ok(());
    }
    let name = reference
        .decode()
        .map_err(|err| unreadable_document_error(format!("invalid XML entity name: {err}")))?;
    let resolved = resolve_predefined_entity(&name).ok_or_else(|| {
        unreadable_document_error(format!(
            "XML document uses disallowed or undeclared entity `&{name};`"
        ))
    })?;
    out.push_str(resolved);
    Ok(())
}

/// Appends decoded XML text, CDATA, or predefined/character entity reference to `out`.
pub(crate) fn append_xml_text_event(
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
            push_xml_ref(out, reference)?;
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
pub(crate) fn attr_local(
    element: &BytesStart<'_>,
    local: &[u8],
) -> Result<Option<String>, ConvertError> {
    attr_matching(element, |key| key.local_name().as_ref() == local)
}

/// Resolves an OOXML relationship identifier attribute (`r:id`, or any
/// namespace-prefixed `*:id`, lazily falling back to unprefixed `id`).
pub(crate) fn attr_rel_id(element: &BytesStart<'_>) -> Result<Option<String>, ConvertError> {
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
pub(crate) fn append_opendocument_spaces(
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
pub(crate) struct OoxmlRel {
    /// Relationship identifier (`r:id`, e.g., `rId1`).
    pub(crate) id: String,
    /// Relationship type URI.
    pub(crate) rel_type: String,
    /// Sanitized package-relative target path (never external).
    pub(crate) target: String,
}

/// Parses an OOXML `.rels` XML document, resolving internal targets relative to
/// `owner_part` and dropping any `TargetMode="External"` relationships.
pub(crate) fn parse_ooxml_relationships(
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
pub(crate) fn resolve_ooxml_target(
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
pub(crate) fn reject_opendocument_encryption(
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

/// Extracts optional Dublin Core metadata from OOXML `docProps/core.xml` or
/// `OpenDocument` `meta.xml` under `budget`.
pub(crate) fn read_package_metadata(
    package: &mut BoundedZipPackage<'_>,
    path: &str,
    budget: &mut ExpansionBudget,
    max_events: usize,
    max_depth: usize,
) -> Result<Metadata, ConvertError> {
    let Some(xml) = package.read_xml_part(path, budget)? else {
        return Ok(Metadata::default());
    };
    parse_dc_metadata_xml(&xml, max_events, max_depth)
}

/// Parses Dublin Core / Office metadata XML (`docProps/core.xml` or `meta.xml`).
pub(crate) fn parse_dc_metadata_xml(
    xml: &str,
    max_events: usize,
    max_depth: usize,
) -> Result<Metadata, ConvertError> {
    let mut metadata = Metadata::default();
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
