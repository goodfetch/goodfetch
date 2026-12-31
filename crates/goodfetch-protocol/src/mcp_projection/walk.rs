//! Draft 2020-12 JSON Schema traversal, local `$defs` reference decoding, and
//! shared structural predicates for MCP `inputSchema` projection passes.
//!
//! Leaf submodule with zero dependencies on sibling projection passes so
//! `cycles`, `dedup`, `hoist`, `nullable`, and `schema` form a strict DAG.

use std::collections::BTreeSet;

use serde_json::{Map, Value};

/// Draft 2020-12 keywords whose values are maps of subschemas (excluding
/// `"$defs"`, which walkers handle explicitly according to container scope).
pub(super) const SUBSCHEMA_MAP_KEYWORDS: &[&str] =
    &["properties", "patternProperties", "dependentSchemas"];

/// Draft 2020-12 keywords whose values are single subschemas.
pub(super) const SUBSCHEMA_VALUE_KEYWORDS: &[&str] = &[
    "items",
    "additionalProperties",
    "not",
    "propertyNames",
    "contains",
    "if",
    "then",
    "else",
    "unevaluatedProperties",
    "unevaluatedItems",
    "contentSchema",
];

/// Draft 2020-12 keywords whose values are arrays of subschemas.
pub(super) const SUBSCHEMA_ARRAY_KEYWORDS: &[&str] = &["oneOf", "anyOf", "allOf", "prefixItems"];

/// Outer keywords that do not interact semantically with a single `oneOf` or
/// nullable `anyOf` branch when unwrapping/collapsing into its parent object.
pub(super) const NON_INTERACTING_ONE_OF_SIBLINGS: &[&str] = &[
    "$defs",
    "$schema",
    "title",
    "description",
    "deprecated",
    "default",
    "examples",
    "$comment",
];

/// Draft 2020-12 resource, anchor, and dynamic-scope keywords that disqualify
/// a single-use `$defs` entry from being inlined into its call site.
pub(super) const SINGLE_USE_DEF_FORBIDDEN_KEYWORDS: &[&str] = &[
    "$id",
    "$schema",
    "$anchor",
    "$dynamicAnchor",
    "$dynamicRef",
    "$defs",
    "$vocabulary",
];

pub(super) fn is_annotation_only_key(key: &str) -> bool {
    matches!(
        key,
        "title"
            | "description"
            | "default"
            | "deprecated"
            | "readOnly"
            | "writeOnly"
            | "examples"
            | "$comment"
    )
}

pub(super) fn def_has_forbidden_single_use_keyword(def: &Map<String, Value>) -> bool {
    let mut forbidden = false;
    walk_subschemas(def, true, &mut |sub| {
        if SINGLE_USE_DEF_FORBIDDEN_KEYWORDS
            .iter()
            .any(|&key| sub.contains_key(key))
        {
            forbidden = true;
        }
    });
    forbidden
}

/// Decodes a local Draft 2020-12 `$defs` reference (`#/$defs/<token>`) per
/// RFC 3986 percent-decoding and RFC 6901 §6 JSON Pointer fragment syntax.
///
/// Rejects non-local references, invalid percent escapes or UTF-8, empty or
/// multi-segment pointers, and malformed `~` escapes. Unescapes `~1` -> `/`
/// and `~0` -> `~` in a single pass so `~01` decodes to `~1`.
pub(super) fn decode_defs_ref(reference: &str) -> Option<String> {
    let fragment = reference.strip_prefix('#')?;
    let pointer = percent_decode_utf8(fragment)?;
    let token = pointer.strip_prefix("/$defs/")?;
    if token.is_empty() || token.contains('/') {
        return None;
    }
    let mut decoded = String::with_capacity(token.len());
    let mut chars = token.chars();
    while let Some(ch) = chars.next() {
        if ch == '~' {
            match chars.next()? {
                '0' => decoded.push('~'),
                '1' => decoded.push('/'),
                _ => return None,
            }
        } else {
            decoded.push(ch);
        }
    }
    Some(decoded)
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = hex_nibble(*bytes.get(i + 1)?)?;
            let lo = hex_nibble(*bytes.get(i + 2)?)?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Visits direct child subschema objects in Draft 2020-12 schema positions,
/// never descending into literal JSON value keywords (`const`, `enum`,
/// `default`, `examples`, `required`, `dependentRequired`).
pub(super) fn visit_child_subschemas(
    map: &Map<String, Value>,
    include_defs: bool,
    f: &mut impl FnMut(&Map<String, Value>),
) {
    for &key in SUBSCHEMA_MAP_KEYWORDS {
        if let Some(Value::Object(entries)) = map.get(key) {
            for sub in entries.values() {
                if let Some(sub_map) = sub.as_object() {
                    f(sub_map);
                }
            }
        }
    }
    if include_defs && let Some(Value::Object(defs)) = map.get("$defs") {
        for sub in defs.values() {
            if let Some(sub_map) = sub.as_object() {
                f(sub_map);
            }
        }
    }
    for &key in SUBSCHEMA_VALUE_KEYWORDS {
        if let Some(Value::Object(sub_map)) = map.get(key) {
            f(sub_map);
        }
    }
    for &key in SUBSCHEMA_ARRAY_KEYWORDS {
        if let Some(Value::Array(items)) = map.get(key) {
            for sub in items {
                if let Some(sub_map) = sub.as_object() {
                    f(sub_map);
                }
            }
        }
    }
}

pub(super) fn visit_child_subschemas_mut(
    map: &mut Map<String, Value>,
    include_defs: bool,
    f: &mut impl FnMut(&mut Map<String, Value>),
) {
    for &key in SUBSCHEMA_MAP_KEYWORDS {
        if let Some(Value::Object(entries)) = map.get_mut(key) {
            for sub in entries.values_mut() {
                if let Some(sub_map) = sub.as_object_mut() {
                    f(sub_map);
                }
            }
        }
    }
    if include_defs && let Some(Value::Object(defs)) = map.get_mut("$defs") {
        for sub in defs.values_mut() {
            if let Some(sub_map) = sub.as_object_mut() {
                f(sub_map);
            }
        }
    }
    for &key in SUBSCHEMA_VALUE_KEYWORDS {
        if let Some(Value::Object(sub_map)) = map.get_mut(key) {
            f(sub_map);
        }
    }
    for &key in SUBSCHEMA_ARRAY_KEYWORDS {
        if let Some(Value::Array(items)) = map.get_mut(key) {
            for sub in items {
                if let Some(sub_map) = sub.as_object_mut() {
                    f(sub_map);
                }
            }
        }
    }
}

pub(super) fn walk_subschemas(
    map: &Map<String, Value>,
    include_defs: bool,
    f: &mut impl FnMut(&Map<String, Value>),
) {
    f(map);
    visit_child_subschemas(map, include_defs, &mut |child| {
        walk_subschemas(child, include_defs, f);
    });
}

pub(super) fn walk_subschemas_mut(
    map: &mut Map<String, Value>,
    include_defs: bool,
    f: &mut impl FnMut(&mut Map<String, Value>),
) {
    f(map);
    visit_child_subschemas_mut(map, include_defs, &mut |child| {
        walk_subschemas_mut(child, include_defs, f);
    });
}

/// Walks subschemas within the current Draft 2020-12 schema resource, stopping
/// before any non-root child subschema that declares `"$id"` (an embedded
/// schema resource whose fragment `$ref`s resolve against its own base URI).
pub(super) fn walk_resource_subschemas(
    map: &Map<String, Value>,
    include_defs: bool,
    f: &mut impl FnMut(&Map<String, Value>),
) {
    f(map);
    visit_child_subschemas(map, include_defs, &mut |child| {
        if !child.contains_key("$id") {
            walk_resource_subschemas(child, include_defs, f);
        }
    });
}

pub(super) fn walk_resource_subschemas_mut(
    map: &mut Map<String, Value>,
    include_defs: bool,
    f: &mut impl FnMut(&mut Map<String, Value>),
) {
    f(map);
    visit_child_subschemas_mut(map, include_defs, &mut |child| {
        if !child.contains_key("$id") {
            walk_resource_subschemas_mut(child, include_defs, f);
        }
    });
}

/// Returns `true` when the root schema has no `$id`, every `$ref` in the root
/// schema resource is a simple single-segment `#/$defs/<key>` pointer, and no
/// anchor or dynamic scope keywords appear, allowing lossless `$defs` rewrites
/// without breaking deep JSON Pointers, anchors, or URI references.
pub(super) fn resource_allows_def_rewrites(schema: &Map<String, Value>) -> bool {
    if schema.contains_key("$id") {
        return false;
    }
    let mut allowed = true;
    walk_resource_subschemas(schema, true, &mut |sub| {
        if sub.contains_key("$anchor")
            || sub.contains_key("$dynamicAnchor")
            || sub.contains_key("$dynamicRef")
        {
            allowed = false;
        }
        if let Some(raw_ref) = sub.get("$ref").and_then(Value::as_str)
            && decode_defs_ref(raw_ref).is_none()
        {
            allowed = false;
        }
    });
    allowed
}

pub(super) fn collect_refs(map: &Map<String, Value>, out: &mut Vec<String>) {
    walk_resource_subschemas(map, false, &mut |sub| {
        if let Some(def_name) = sub
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(decode_defs_ref)
        {
            out.push(def_name);
        }
    });
}

pub(super) fn def_reaches_self(start: &str, defs: &Map<String, Value>) -> bool {
    let Some(Value::Object(start_map)) = defs.get(start) else {
        return false;
    };
    if start_map.contains_key("$id") {
        return false;
    }
    let mut worklist = Vec::new();
    collect_refs(start_map, &mut worklist);
    let mut visited = BTreeSet::new();
    while let Some(name) = worklist.pop() {
        if name == start {
            return true;
        }
        if visited.insert(name.clone())
            && let Some(Value::Object(def_map)) = defs.get(&name)
            && !def_map.contains_key("$id")
        {
            collect_refs(def_map, &mut worklist);
        }
    }
    false
}

fn extract_string_discriminator_values(
    branch: &Map<String, Value>,
    key: &str,
) -> Option<BTreeSet<String>> {
    let prop = branch
        .get("properties")
        .and_then(Value::as_object)?
        .get(key)?
        .as_object()?;
    if let Some(constant) = prop.get("const").and_then(Value::as_str) {
        let mut set = BTreeSet::new();
        set.insert(constant.to_owned());
        return Some(set);
    }
    let variants = prop.get("enum").and_then(Value::as_array)?;
    if variants.is_empty() {
        return None;
    }
    let mut set = BTreeSet::new();
    for item in variants {
        let value = item.as_str()?;
        set.insert(value.to_owned());
    }
    Some(set)
}

pub(super) fn object_branches_have_disjoint_required_discriminator(
    branches: &[&Map<String, Value>],
) -> bool {
    object_branches_have_disjoint_required_discriminator_with_parent(&BTreeSet::new(), branches)
}

pub(super) fn object_branches_have_disjoint_required_discriminator_with_parent(
    parent_required: &BTreeSet<&str>,
    branches: &[&Map<String, Value>],
) -> bool {
    let mut common_required: Option<BTreeSet<&str>> = None;
    for branch in branches {
        let mut keys = parent_required.clone();
        if let Some(req) = branch.get("required").and_then(Value::as_array) {
            for item in req {
                let Some(name) = item.as_str() else {
                    return false;
                };
                keys.insert(name);
            }
        }
        if keys.is_empty() {
            return false;
        }
        common_required = Some(match common_required {
            None => keys,
            Some(prev) => prev.intersection(&keys).copied().collect(),
        });
    }
    let Some(candidates) = common_required else {
        return false;
    };
    for disc_key in candidates {
        let mut seen = BTreeSet::new();
        let mut disjoint = true;
        for branch in branches {
            let Some(values) = extract_string_discriminator_values(branch, disc_key) else {
                disjoint = false;
                break;
            };
            if values.iter().any(|val| !seen.insert(val.clone())) {
                disjoint = false;
                break;
            }
        }
        if disjoint {
            return true;
        }
    }
    false
}
