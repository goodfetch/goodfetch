//! Bounded offline XML feed and node parser (spec #4755, #4857; ADR 0119).
//!
//! Strictly refuses `<!DOCTYPE`, `<!ENTITY`, XXE, external entity retrieval,
//! billion-laughs entity expansion, and excessive element nesting depth
//! (`ExpansionBudget::enter_depth` + hard [`MAX_XML_DEPTH`] ceiling).
//! Supports RSS (`<item>`), Atom (`<entry>`), XML sitemaps (`<url>` /
//! `<sitemap>`), generic XML, and explicit element/path node selectors,
//! preserving source order, nested XML nodes, attributes, CDATA, namespaces,
//! XML declaration encodings, and distinct sequential occurrence identity for
//! adjacent identical nodes.

use std::collections::BTreeMap;

use quick_xml::XmlVersion;
use quick_xml::events::{BytesRef, BytesStart, Event};
use quick_xml::reader::Reader;
use serde_json::{Map, Value};

use crate::bounded_io::{
    ExpansionBudget, decode_text_bytes_for, limit_exceeded_error, reject_xml_dtd_or_entity,
    unreadable_document_error,
};
use crate::convert_error::ConvertError;
use crate::feeds::render::{render_xml_markdown, render_xml_text};
use crate::feeds::{
    ATOM_CONTENT_TYPE, FeedDocument, FeedEncoding, FeedKind, FeedNodeSelector, FeedRowRecord,
    MAX_XML_DEPTH, RSS_CONTENT_TYPE, XML_CONTENT_TYPE, XmlOptions,
};

/// Maximum total XML elements accepted in one document.
const MAX_XML_ELEMENTS: usize = 250_000;
/// Maximum attributes accepted on a single XML element.
const MAX_XML_ATTRIBUTES: usize = 256;

#[derive(Debug)]
struct XmlNode {
    /// Qualified element name as written (e.g. `"dc:creator"`, `"item"`).
    name: String,
    /// Local element name with any namespace prefix stripped.
    local_name: String,
    /// Non-namespace attributes in document order (`(qname, normalized_value)`).
    attributes: Vec<(String, String)>,
    /// Direct text & CDATA segments concatenated in document order.
    text: String,
    /// Child elements in exact document order.
    children: Vec<Self>,
}

struct ParseState {
    elements_seen: usize,
}

pub(super) fn parse_xml_bytes(
    bytes: &[u8],
    options: &XmlOptions<'_>,
    budget: &mut ExpansionBudget,
) -> Result<FeedDocument, ConvertError> {
    // Defense-in-depth preflight #1: reject DTD / ENTITY on raw bytes (UTF-8 / ASCII / UTF-16).
    reject_xml_dtd_or_entity(bytes)?;

    let declared_ct = options.content_type.unwrap_or(XML_CONTENT_TYPE);
    let decoded = decode_text_bytes_for(
        bytes,
        declared_ct,
        options.forced_encoding,
        options.declared_charset,
    )?;
    let encoding = FeedEncoding::from_decoded(&decoded);

    if !decoded.text.is_empty() {
        budget.reserve_bytes(decoded.text.len())?;
    }

    // Defense-in-depth preflight #2: reject DTD / ENTITY after decoding legacy
    // encodings (e.g. Shift_JIS, Windows-1252, BOM-less UTF-16 with forced label).
    reject_xml_dtd_or_entity(decoded.text.as_bytes())?;

    let root = parse_xml_tree(&decoded.text, budget)?;
    let (kind, canonical_ct) = detect_xml_feed_kind(&root, options.content_type);
    let (title, description, lang) = extract_feed_metadata(&root, kind);

    let mut selected: Vec<(String, &XmlNode)> = Vec::new();
    collect_selected_nodes(&root, kind, &options.selector, &mut selected);

    let mut records = Vec::new();
    for (idx, (node_path, node)) in selected.into_iter().enumerate() {
        budget.reserve_entry()?;

        let source_order = u64::try_from(idx).unwrap_or(u64::MAX);
        let occurrence_index = source_order.saturating_add(1);
        let fields = node_to_record_fields(node, budget)?;
        let raw_text = collect_node_raw_text(node, budget)?;

        records.push(FeedRowRecord {
            occurrence_index,
            source_order,
            node_path: Some(node_path),
            fields,
            raw_text,
        });
    }

    let markdown = render_xml_markdown(title.as_deref(), &records, budget)?;
    let text = render_xml_text(title.as_deref(), &records, budget)?;

    Ok(FeedDocument {
        kind,
        content_type: canonical_ct.to_owned(),
        title,
        description,
        lang,
        columns: Vec::new(),
        records,
        text,
        markdown,
        tables: Vec::new(),
        encoding,
        omissions: Vec::new(),
    })
}

fn parse_xml_tree(text: &str, budget: &mut ExpansionBudget) -> Result<XmlNode, ConvertError> {
    let mut reader = Reader::from_str(text);
    reader.config_mut().check_end_names = true;
    reader.config_mut().check_comments = true;

    let mut state = ParseState { elements_seen: 0 };
    let mut root: Option<XmlNode> = None;

    loop {
        let event = reader
            .read_event()
            .map_err(|err| unreadable_document_error(format!("malformed XML document: {err}")))?;
        match event {
            Event::Decl(_) | Event::Comment(_) | Event::PI(_) => {}
            Event::DocType(_) => {
                return Err(unreadable_document_error(
                    "XML document contains a disallowed `<!DOCTYPE` declaration".to_owned(),
                ));
            }
            Event::Text(e) => {
                let content = decode_text_event(&e)?;
                if !content.trim().is_empty() {
                    return Err(unreadable_document_error(
                        "malformed XML: unexpected character data outside root element".to_owned(),
                    ));
                }
            }
            Event::CData(_) | Event::GeneralRef(_) => {
                return Err(unreadable_document_error(
                    "malformed XML: unexpected content outside root element".to_owned(),
                ));
            }
            Event::Start(start) => {
                if root.is_some() {
                    return Err(unreadable_document_error(
                        "malformed XML: multiple root elements are not permitted".to_owned(),
                    ));
                }
                root = Some(parse_element(
                    &mut reader,
                    &start,
                    false,
                    budget,
                    &mut state,
                )?);
            }
            Event::Empty(empty) => {
                if root.is_some() {
                    return Err(unreadable_document_error(
                        "malformed XML: multiple root elements are not permitted".to_owned(),
                    ));
                }
                root = Some(parse_element(
                    &mut reader,
                    &empty,
                    true,
                    budget,
                    &mut state,
                )?);
            }
            Event::End(_) => {
                return Err(unreadable_document_error(
                    "malformed XML: unexpected closing tag outside root element".to_owned(),
                ));
            }
            Event::Eof => break,
        }
    }

    root.ok_or_else(|| {
        unreadable_document_error("malformed XML: document contains no root element".to_owned())
    })
}

fn parse_element(
    reader: &mut Reader<&[u8]>,
    start: &BytesStart<'_>,
    is_empty: bool,
    budget: &mut ExpansionBudget,
    state: &mut ParseState,
) -> Result<XmlNode, ConvertError> {
    if budget.depth() >= MAX_XML_DEPTH {
        return Err(limit_exceeded_error(format!(
            "XML nesting depth exceeded safety ceiling ({MAX_XML_DEPTH})"
        )));
    }
    let mut depth_guard = budget.enter_depth()?;

    state.elements_seen = state.elements_seen.saturating_add(1);
    if state.elements_seen > MAX_XML_ELEMENTS {
        return Err(limit_exceeded_error(format!(
            "XML element count ({}) exceeded limit ({MAX_XML_ELEMENTS})",
            state.elements_seen
        )));
    }

    let qname_bytes = start.name();
    let name = std::str::from_utf8(qname_bytes.as_ref())
        .map_err(|err| unreadable_document_error(format!("invalid UTF-8 XML element name: {err}")))?
        .to_owned();
    let local_name = strip_ns_prefix(&name).to_owned();
    depth_guard.reserve_bytes(name.len().saturating_add(1))?;

    let attributes = parse_attributes(start, reader, &mut depth_guard)?;
    let mut text = String::new();
    let mut children = Vec::new();

    if is_empty {
        return Ok(XmlNode {
            name,
            local_name,
            attributes,
            text,
            children,
        });
    }

    let max_member_bytes = depth_guard.limits().max_member_bytes;

    loop {
        let event = reader.read_event().map_err(|err| {
            unreadable_document_error(format!("malformed XML inside `<{name}>`: {err}"))
        })?;
        match event {
            Event::Start(child_start) => {
                let child = parse_element(reader, &child_start, false, &mut depth_guard, state)?;
                children.push(child);
            }
            Event::Empty(child_empty) => {
                let child = parse_element(reader, &child_empty, true, &mut depth_guard, state)?;
                children.push(child);
            }
            Event::Text(e) => {
                let piece = decode_text_event(&e)?;
                append_xml_text(&mut text, &piece, max_member_bytes, &mut depth_guard)?;
            }
            Event::CData(e) => {
                let piece = e
                    .xml_content(XmlVersion::default())
                    .map_err(|err| unreadable_document_error(format!("invalid CDATA: {err}")))?;
                append_xml_text(&mut text, &piece, max_member_bytes, &mut depth_guard)?;
            }
            Event::GeneralRef(e) => {
                let resolved = resolve_safe_general_ref(&e)?;
                let mut utf8_buf = [0_u8; 4];
                let piece = resolved.encode_utf8(&mut utf8_buf);
                append_xml_text(&mut text, piece, max_member_bytes, &mut depth_guard)?;
            }
            Event::DocType(_) => {
                return Err(unreadable_document_error(
                    "XML document contains a disallowed `<!DOCTYPE` declaration".to_owned(),
                ));
            }
            Event::Decl(_) => {
                return Err(unreadable_document_error(format!(
                    "malformed XML: unexpected XML declaration inside `<{name}>`"
                )));
            }
            Event::Comment(_) | Event::PI(_) => {}
            Event::End(_) => break,
            Event::Eof => {
                return Err(unreadable_document_error(format!(
                    "malformed XML: unclosed `<{name}>` element at end of input"
                )));
            }
        }
    }

    Ok(XmlNode {
        name,
        local_name,
        attributes,
        text,
        children,
    })
}

fn parse_attributes(
    start: &BytesStart<'_>,
    reader: &Reader<&[u8]>,
    budget: &mut ExpansionBudget,
) -> Result<Vec<(String, String)>, ConvertError> {
    let mut attrs = Vec::new();
    let max_member_bytes = budget.limits().max_member_bytes;

    for raw_attr in start.attributes() {
        let attr = raw_attr
            .map_err(|err| unreadable_document_error(format!("malformed XML attribute: {err}")))?;
        let key = std::str::from_utf8(attr.key.as_ref()).map_err(|err| {
            unreadable_document_error(format!("invalid UTF-8 XML attribute name: {err}"))
        })?;

        // Skip XML namespace declarations (`xmlns`, `xmlns:*`) from data fields.
        if key == "xmlns" || key.starts_with("xmlns:") {
            continue;
        }

        if attrs.len() >= MAX_XML_ATTRIBUTES {
            return Err(limit_exceeded_error(format!(
                "XML element attribute count exceeded limit ({MAX_XML_ATTRIBUTES})"
            )));
        }

        // `decoded_and_normalized_value` only expands the 5 predefined XML
        // entities and numeric character references at depth 1; any custom or
        // external entity reference fails closed.
        let value = attr
            .decoded_and_normalized_value(XmlVersion::default(), reader.decoder())
            .map_err(|err| {
                unreadable_document_error(format!(
                    "disallowed entity or invalid XML attribute `{key}`: {err}"
                ))
            })?;

        if value.len() > max_member_bytes {
            return Err(limit_exceeded_error(format!(
                "XML attribute `{key}` length ({} bytes) exceeded per-member limit ({max_member_bytes} bytes)",
                value.len()
            )));
        }

        budget.reserve_bytes(key.len().saturating_add(value.len()).saturating_add(1))?;
        attrs.push((key.to_owned(), value.into_owned()));
    }

    Ok(attrs)
}

fn decode_text_event<'a>(
    e: &'a quick_xml::events::BytesText<'a>,
) -> Result<std::borrow::Cow<'a, str>, ConvertError> {
    e.xml_content(XmlVersion::default())
        .map_err(|err| unreadable_document_error(format!("invalid XML text: {err}")))
}

fn append_xml_text(
    target: &mut String,
    piece: &str,
    max_member_bytes: usize,
    budget: &mut ExpansionBudget,
) -> Result<(), ConvertError> {
    if piece.is_empty() {
        return Ok(());
    }
    let next_len = target.len().saturating_add(piece.len());
    if next_len > max_member_bytes {
        return Err(limit_exceeded_error(format!(
            "XML element text size ({next_len} bytes) exceeded per-member limit ({max_member_bytes} bytes)"
        )));
    }
    budget.reserve_bytes(piece.len())?;
    target.push_str(piece);
    Ok(())
}

/// Resolves ONLY numeric character references (`&#...;` / `&#x...;`) and the
/// 5 predefined XML 1.0 built-in entities (`amp`, `lt`, `gt`, `quot`, `apos`).
/// Refuses every custom, parameter, or external entity reference.
fn resolve_safe_general_ref(entity: &BytesRef<'_>) -> Result<char, ConvertError> {
    if entity.is_char_ref() {
        return entity
            .resolve_char_ref()
            .map_err(|err| {
                unreadable_document_error(format!("invalid XML character reference: {err}"))
            })?
            .ok_or_else(|| {
                unreadable_document_error("invalid XML character reference".to_owned())
            });
    }

    let raw: &[u8] = entity;
    match raw {
        b"amp" => Ok('&'),
        b"lt" => Ok('<'),
        b"gt" => Ok('>'),
        b"quot" => Ok('"'),
        b"apos" => Ok('\''),
        other => {
            let name = String::from_utf8_lossy(other);
            Err(unreadable_document_error(format!(
                "XML document references disallowed or unrecognized entity `&{name};`"
            )))
        }
    }
}

fn detect_xml_feed_kind(root: &XmlNode, declared_ct: Option<&str>) -> (FeedKind, &'static str) {
    match root.local_name.as_str() {
        "rss" => (FeedKind::XmlRss, RSS_CONTENT_TYPE),
        "RDF" if has_descendant_local_name(root, "item") => (FeedKind::XmlRss, RSS_CONTENT_TYPE),
        "feed" => (FeedKind::XmlAtom, ATOM_CONTENT_TYPE),
        "urlset" | "sitemapindex" => (FeedKind::XmlSitemap, XML_CONTENT_TYPE),
        _ => match declared_ct {
            Some("application/rss+xml" | "text/rss+xml") => (FeedKind::XmlRss, RSS_CONTENT_TYPE),
            Some("application/atom+xml") => (FeedKind::XmlAtom, ATOM_CONTENT_TYPE),
            _ => (FeedKind::XmlGeneric, XML_CONTENT_TYPE),
        },
    }
}

fn has_descendant_local_name(node: &XmlNode, target: &str) -> bool {
    node.children
        .iter()
        .any(|child| child.local_name == target || has_descendant_local_name(child, target))
}

fn extract_feed_metadata(
    root: &XmlNode,
    kind: FeedKind,
) -> (Option<String>, Option<String>, Option<String>) {
    let container = match kind {
        FeedKind::XmlRss => root
            .children
            .iter()
            .find(|child| child.local_name == "channel")
            .unwrap_or(root),
        FeedKind::XmlAtom | FeedKind::XmlSitemap | FeedKind::XmlGeneric => root,
        FeedKind::Csv | FeedKind::Tsv => return (None, None, None),
    };

    let title = direct_child_text(container, "title");
    let description = direct_child_text(container, "description")
        .or_else(|| direct_child_text(container, "subtitle"));
    let lang = direct_child_text(container, "language")
        .or_else(|| attr_value(root, "xml:lang"))
        .or_else(|| attr_value(container, "xml:lang"));

    (title, description, lang)
}

fn direct_child_text(node: &XmlNode, local_name: &str) -> Option<String> {
    node.children
        .iter()
        .find(|child| child.local_name == local_name)
        .map(|child| child.text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

fn attr_value(node: &XmlNode, key: &str) -> Option<String> {
    node.attributes
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn collect_selected_nodes<'a>(
    root: &'a XmlNode,
    kind: FeedKind,
    selector: &FeedNodeSelector,
    out: &mut Vec<(String, &'a XmlNode)>,
) {
    match selector {
        FeedNodeSelector::Auto => match kind {
            FeedKind::XmlRss => {
                if root.local_name == "rss" {
                    for channel in root
                        .children
                        .iter()
                        .filter(|child| child.local_name == "channel")
                    {
                        for item in channel
                            .children
                            .iter()
                            .filter(|child| child.local_name == "item")
                        {
                            out.push((
                                format!("{}/{}/{}", root.name, channel.name, item.name),
                                item,
                            ));
                        }
                    }
                } else {
                    // RSS 1.0 (`<RDF>`) places `<item>` directly under `<RDF>` (or under `<channel>`).
                    for child in &root.children {
                        if child.local_name == "item" {
                            out.push((format!("{}/{}", root.name, child.name), child));
                        } else if child.local_name == "channel" {
                            for item in child
                                .children
                                .iter()
                                .filter(|grand| grand.local_name == "item")
                            {
                                out.push((
                                    format!("{}/{}/{}", root.name, child.name, item.name),
                                    item,
                                ));
                            }
                        }
                    }
                }
            }
            FeedKind::XmlAtom => {
                for entry in root
                    .children
                    .iter()
                    .filter(|child| child.local_name == "entry")
                {
                    out.push((format!("{}/{}", root.name, entry.name), entry));
                }
            }
            FeedKind::XmlSitemap => {
                let target = if root.local_name == "sitemapindex" {
                    "sitemap"
                } else {
                    "url"
                };
                for child in root
                    .children
                    .iter()
                    .filter(|child| child.local_name == target)
                {
                    out.push((format!("{}/{}", root.name, child.name), child));
                }
            }
            FeedKind::XmlGeneric => {
                if root.children.is_empty() {
                    out.push((root.name.clone(), root));
                } else {
                    for child in &root.children {
                        out.push((format!("{}/{}", root.name, child.name), child));
                    }
                }
            }
            FeedKind::Csv | FeedKind::Tsv => {}
        },
        FeedNodeSelector::ElementName(target) => {
            let mut path = Vec::new();
            collect_by_element_name(root, target, &mut path, out);
        }
        FeedNodeSelector::Path(segments) => {
            if segments.is_empty() {
                return;
            }
            let mut path = Vec::new();
            collect_by_path(root, segments, &mut path, out);
        }
    }
}

fn collect_by_element_name<'a>(
    node: &'a XmlNode,
    target: &str,
    path: &mut Vec<&'a str>,
    out: &mut Vec<(String, &'a XmlNode)>,
) {
    path.push(node.name.as_str());
    if node_matches_segment(node, target) {
        out.push((path.join("/"), node));
    } else {
        for child in &node.children {
            collect_by_element_name(child, target, path, out);
        }
    }
    let _ = path.pop();
}

fn collect_by_path<'a>(
    node: &'a XmlNode,
    segments: &[String],
    path: &mut Vec<&'a str>,
    out: &mut Vec<(String, &'a XmlNode)>,
) {
    let depth = path.len();
    let Some(expected) = segments.get(depth) else {
        return;
    };
    if !node_matches_segment(node, expected) {
        return;
    }

    path.push(node.name.as_str());
    if path.len() == segments.len() {
        out.push((path.join("/"), node));
    } else {
        for child in &node.children {
            collect_by_path(child, segments, path, out);
        }
    }
    let _ = path.pop();
}

fn node_matches_segment(node: &XmlNode, segment: &str) -> bool {
    if segment.contains(':') {
        node.name == segment
    } else {
        node.local_name == segment
    }
}

fn node_to_record_fields(
    node: &XmlNode,
    budget: &mut ExpansionBudget,
) -> Result<BTreeMap<String, Value>, ConvertError> {
    let mut fields = BTreeMap::new();

    for (key, value) in &node.attributes {
        let attr_key = format!("@{key}");
        budget.reserve_bytes(attr_key.len().saturating_add(value.len()))?;
        fields.insert(attr_key, Value::String(value.clone()));
    }

    for child in &node.children {
        let child_val = node_to_json_value(child, budget)?;
        insert_or_promote_array(&mut fields, &child.name, child_val, budget)?;
    }

    let trimmed = node.text.trim();
    if !trimmed.is_empty() || fields.is_empty() {
        budget.reserve_bytes(trimmed.len())?;
        fields.insert("#text".to_owned(), Value::String(trimmed.to_owned()));
    }

    Ok(fields)
}

fn node_to_json_value(node: &XmlNode, budget: &mut ExpansionBudget) -> Result<Value, ConvertError> {
    let trimmed = node.text.trim();
    if node.attributes.is_empty() && node.children.is_empty() {
        budget.reserve_bytes(trimmed.len())?;
        return Ok(Value::String(trimmed.to_owned()));
    }

    let mut map_entries = BTreeMap::new();
    for (key, value) in &node.attributes {
        let attr_key = format!("@{key}");
        budget.reserve_bytes(attr_key.len().saturating_add(value.len()))?;
        map_entries.insert(attr_key, Value::String(value.clone()));
    }
    for child in &node.children {
        let child_val = node_to_json_value(child, budget)?;
        insert_or_promote_array(&mut map_entries, &child.name, child_val, budget)?;
    }
    if !trimmed.is_empty() {
        budget.reserve_bytes(trimmed.len())?;
        map_entries.insert("#text".to_owned(), Value::String(trimmed.to_owned()));
    }

    let mut json_map = Map::new();
    for (k, v) in map_entries {
        json_map.insert(k, v);
    }
    Ok(Value::Object(json_map))
}

fn insert_or_promote_array(
    map: &mut BTreeMap<String, Value>,
    key: &str,
    value: Value,
    budget: &mut ExpansionBudget,
) -> Result<(), ConvertError> {
    match map.get_mut(key) {
        None => {
            budget.reserve_bytes(key.len())?;
            map.insert(key.to_owned(), value);
        }
        Some(Value::Array(items)) => {
            items.push(value);
        }
        Some(existing) => {
            let previous = std::mem::replace(existing, Value::Null);
            *existing = Value::Array(vec![previous, value]);
        }
    }
    Ok(())
}

fn collect_node_raw_text(
    node: &XmlNode,
    budget: &mut ExpansionBudget,
) -> Result<String, ConvertError> {
    let mut parts = Vec::new();
    gather_text_parts(node, &mut parts);
    let joined = parts.join("\n");
    if !joined.is_empty() {
        budget.reserve_bytes(joined.len())?;
    }
    Ok(joined)
}

fn gather_text_parts<'a>(node: &'a XmlNode, parts: &mut Vec<&'a str>) {
    let trimmed = node.text.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed);
    }
    for child in &node.children {
        gather_text_parts(child, parts);
    }
}

fn strip_ns_prefix(qname: &str) -> &str {
    qname.rsplit_once(':').map_or(qname, |(_, local)| local)
}
