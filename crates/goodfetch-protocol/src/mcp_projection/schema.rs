//! MCP `inputSchema` generation, cycle breaking, and lossless JSON Schema
//! 2020-12 compaction (ADRs 0011, 0065, 0070, 0099; spec #608).

use std::collections::{BTreeMap, BTreeSet};

use schemars::generate::SchemaSettings;
use serde_json::{Map, Value};

use super::cycles::break_ref_cycles;
use super::dedup::{factor_repeated_subschemas, shorten_def_names};
use super::hoist::{
    hoist_common_additional_properties, hoist_common_object_type, hoist_common_properties,
    hoist_common_required,
};
use super::nullable::{
    NON_INTERACTING_ONE_OF_SIBLINGS, collapse_nullable_any_of, collapse_nullable_ref_any_of,
    collapse_nullable_tagged_object_one_of, collapse_single_element_enum,
    def_has_forbidden_single_use_keyword, flatten_nested_any_of, fold_null_const_in_multi_any_of,
    is_annotation_only_key, widen_mixed_nullable_object_defs,
};
use super::{OMITTED_GRANTING_PARAMS, OMITTED_HANDLER_PARAMS};
use crate::catalog::Operation;

/// Goodfetch-internal `#[schemars(extend(...))]` keywords used by SDK and doc
/// codegen, never part of MCP JSON Schema.
const INTERNAL_EXTENSION_KEYS: &[&str] = &[
    "arrived_in",
    "catalog_only",
    "json_value",
    "open",
    "positional",
    "setting",
    "typed_by",
];

/// `schemars` Rust numeric-width `format` hints that are not JSON Schema
/// 2020-12 formats (constraints like `minimum: 0` stay intact).
const RUST_NUMERIC_FORMATS: &[&str] = &[
    "int8", "int16", "int32", "int64", "uint8", "uint16", "uint32", "uint64", "float", "double",
];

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

/// Standalone Draft 2020-12 keywords permitted in a leaf `$defs` entry eligible
/// for byte-shrinking inlining. Explicitly excludes subschema applicators,
/// sibling-interacting keywords (`minContains`, `maxContains`, `contentSchema`),
/// and resource/anchor identifiers (`$id`, `$schema`, `$anchor`, `$dynamicAnchor`).
const LEAF_DEF_ALLOWED_KEYWORDS: &[&str] = &[
    "type",
    "enum",
    "const",
    "multipleOf",
    "maximum",
    "exclusiveMaximum",
    "minimum",
    "exclusiveMinimum",
    "maxLength",
    "minLength",
    "pattern",
    "format",
    "contentEncoding",
    "contentMediaType",
    "maxItems",
    "minItems",
    "uniqueItems",
    "maxProperties",
    "minProperties",
    "required",
    "dependentRequired",
    "title",
    "description",
    "default",
    "deprecated",
    "readOnly",
    "writeOnly",
    "examples",
    "$comment",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum SchemaScope {
    Root,
    RootProperty,
    Def,
}

/// Builds the JSON Schema object for an operation's `inputSchema`.
///
/// The root is always an object schema (`"type": "object"`) with any referenced
/// definitions carried in `"$defs"`. Granting and handler parameters excluded
/// from agent surfaces are stripped, recursive `$ref` cycles are broken,
/// codegen-only extensions and unreachable `$defs` are removed, equivalent
/// string-enum and tagged-object `oneOf` unions are compacted, and deprecated
/// operations carry `"deprecated": true`.
#[must_use]
pub fn input_schema_for(operation: &Operation) -> Map<String, Value> {
    let mut object = base_input_schema(operation);
    compact_schema(&mut object);
    object
}

fn base_input_schema(operation: &Operation) -> Map<String, Value> {
    let mut generator = SchemaSettings::draft2020_12().into_generator();
    let root_schema = (operation.params)(&mut generator);
    let defs = generator.definitions().clone();
    let mut object = resolve_root_object(root_schema.to_value(), &defs);

    if !defs.is_empty() && !object.contains_key("$defs") {
        object.insert("$defs".to_owned(), Value::Object(defs));
    }

    for &(op_name, param) in OMITTED_GRANTING_PARAMS
        .iter()
        .chain(OMITTED_HANDLER_PARAMS.iter())
    {
        if operation.name == op_name {
            strip_property(&mut object, param);
        }
    }

    break_ref_cycles(&mut object);

    if operation.deprecated.is_some() {
        object.insert("deprecated".to_owned(), Value::Bool(true));
    }

    if !object.contains_key("type") {
        object.insert("type".to_owned(), Value::String("object".to_owned()));
    }
    if !object.contains_key("properties") {
        object.insert("properties".to_owned(), Value::Object(Map::new()));
    }

    object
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
fn visit_child_subschemas(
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

/// Walks every subschema strictly below the root and its direct root
/// `properties` entries (including all `$defs` entries and nested subschemas
/// inside root properties), respecting embedded `$id` resource boundaries.
fn walk_nested_subschemas_mut(
    root: &mut Map<String, Value>,
    f: &mut impl FnMut(&mut Map<String, Value>),
) {
    for &key in SUBSCHEMA_MAP_KEYWORDS {
        if let Some(Value::Object(entries)) = root.get_mut(key) {
            for sub in entries.values_mut() {
                if let Some(sub_map) = sub.as_object_mut()
                    && !sub_map.contains_key("$id")
                {
                    if key == "properties" {
                        visit_child_subschemas_mut(sub_map, false, &mut |child| {
                            if !child.contains_key("$id") {
                                walk_resource_subschemas_mut(child, false, f);
                            }
                        });
                    } else {
                        walk_resource_subschemas_mut(sub_map, false, f);
                    }
                }
            }
        }
    }
    if let Some(Value::Object(defs)) = root.get_mut("$defs") {
        for sub in defs.values_mut() {
            if let Some(sub_map) = sub.as_object_mut()
                && !sub_map.contains_key("$id")
            {
                walk_resource_subschemas_mut(sub_map, false, f);
            }
        }
    }
    for &key in SUBSCHEMA_VALUE_KEYWORDS {
        if let Some(Value::Object(sub_map)) = root.get_mut(key)
            && !sub_map.contains_key("$id")
        {
            walk_resource_subschemas_mut(sub_map, false, f);
        }
    }
    for &key in SUBSCHEMA_ARRAY_KEYWORDS {
        if let Some(Value::Array(items)) = root.get_mut(key) {
            for sub in items {
                if let Some(sub_map) = sub.as_object_mut()
                    && !sub_map.contains_key("$id")
                {
                    walk_resource_subschemas_mut(sub_map, false, f);
                }
            }
        }
    }
}

/// Resolves a `$ref` root schema against `$defs` into an inline object schema
/// so every MCP client and framework adapter receives a top-level
/// `"type": "object"` schema.
fn resolve_root_object(root: Value, defs: &Map<String, Value>) -> Map<String, Value> {
    let Value::Object(mut map) = root else {
        return Map::new();
    };
    if let Some(reference) = map.get("$ref").and_then(Value::as_str)
        && let Some(def_name) = decode_defs_ref(reference)
        && let Some(Value::Object(resolved)) = defs.get(&def_name)
    {
        let mut merged = resolved.clone();
        for (key, value) in map {
            if key != "$ref" {
                merged.insert(key, value);
            }
        }
        map = merged;
    }
    map
}

/// Removes `param` from `properties` and `required` of an object schema.
fn strip_property(schema: &mut Map<String, Value>, param: &str) {
    if let Some(Value::Object(properties)) = schema.get_mut("properties") {
        properties.remove(param);
    }
    if let Some(Value::Array(required)) = schema.get_mut("required") {
        required.retain(|item| item.as_str() != Some(param));
        if required.is_empty() {
            schema.remove("required");
        }
    }
}

/// Applies lossless JSON Schema 2020-12 compaction to an MCP tool `inputSchema`:
/// strips codegen-only extensions and Rust integer-width `format` hints, drops
/// the root description and all `$defs` descriptions while keeping root
/// property descriptions, collapses single-element `enum`s to `const` and pure
/// string-`const` `oneOf` unions to `enum`, merges structurally identical
/// tagged-object `oneOf` branches, collapses nullable `anyOf` unions (including
/// `const` branches, nested multi-branch nullable `const`s, and
/// exclusively-nullable multi-use `oneOf` `$defs`), flattens pure nested
/// `anyOf` unions, hoists shared `"type": "object"`, `"required"`,
/// `"additionalProperties": false` (into `"unevaluatedProperties": false` on
/// mutually exclusive unions), and identical union `"properties"`, factors
/// repeated subschemas, shortens multi-use `$defs` keys, widens mixed-nullable
/// object `$defs` when byte-shrinking, prunes unreachable `$defs`, and inlines
/// byte-shrinking leaf `$defs` and single-use non-cyclic `$defs`.
fn compact_schema(schema: &mut Map<String, Value>) {
    normalize_schema_map(schema, SchemaScope::Root);
    prune_unreachable_defs(schema);
    inline_eligible_defs(schema);
    walk_subschemas_mut(schema, true, &mut collapse_nullable_any_of);
    collapse_nullable_ref_any_of(schema);
    prune_unreachable_defs(schema);
    walk_subschemas_mut(schema, true, &mut flatten_nested_any_of);
    walk_nested_subschemas_mut(schema, &mut fold_null_const_in_multi_any_of);
    walk_subschemas_mut(schema, true, &mut hoist_common_object_type);
    walk_subschemas_mut(schema, true, &mut collapse_nullable_tagged_object_one_of);
    walk_subschemas_mut(schema, true, &mut hoist_common_required);
    walk_subschemas_mut(schema, true, &mut hoist_common_additional_properties);
    walk_subschemas_mut(schema, true, &mut hoist_common_properties);
    shorten_def_names(schema);
    factor_repeated_subschemas(schema);
    widen_mixed_nullable_object_defs(schema);
    inline_eligible_defs(schema);
    shorten_def_names(schema);
}

fn normalize_schema_map(map: &mut Map<String, Value>, scope: SchemaScope) {
    for &key in INTERNAL_EXTENSION_KEYS {
        map.remove(key);
    }
    if map
        .get("format")
        .and_then(Value::as_str)
        .is_some_and(|fmt| RUST_NUMERIC_FORMATS.contains(&fmt))
    {
        map.remove("format");
    }
    map.remove("title");
    map.remove("default");
    if matches!(scope, SchemaScope::Root | SchemaScope::Def) {
        map.remove("description");
    } else if let Some(Value::String(desc)) = map.get_mut("description")
        && desc.contains('\n')
    {
        *desc = desc.split_whitespace().collect::<Vec<_>>().join(" ");
    }

    let child_scope = match scope {
        SchemaScope::Root => SchemaScope::RootProperty,
        SchemaScope::RootProperty | SchemaScope::Def => SchemaScope::Def,
    };

    rewrite_bare_true_subschemas(map);

    visit_child_subschemas_mut(map, false, &mut |child| {
        normalize_schema_map(child, child_scope);
    });
    if let Some(Value::Object(defs)) = map.get_mut("$defs") {
        for def_schema in defs.values_mut() {
            if *def_schema == Value::Bool(true) {
                *def_schema = Value::Object(Map::new());
            }
            if let Some(def_map) = def_schema.as_object_mut() {
                normalize_schema_map(def_map, SchemaScope::Def);
            }
        }
    }

    collapse_string_const_one_of(map);
    collapse_single_element_enum(map);

    if let Some(Value::Array(branches)) = map.get_mut("oneOf") {
        let merged = merge_identical_tagged_branches(std::mem::take(branches));
        if merged.len() == 1
            && let Some(Value::Object(single)) = merged.first()
            && can_unwrap_single_one_of(map, single)
        {
            if let Some(Value::Object(single)) = merged.into_iter().next() {
                map.remove("oneOf");
                for (k, v) in single {
                    map.entry(k).or_insert(v);
                }
                if scope == SchemaScope::Root {
                    map.remove("description");
                }
            }
        } else if let Some(Value::Array(branches)) = map.get_mut("oneOf") {
            *branches = merged;
        }
    }

    collapse_nullable_any_of(map);
}

/// Rewrites bare `true` boolean subschemas to `{}` in Draft 2020-12 subschema
/// positions other than `additionalProperties` so strict MCP validators (such
/// as MCP Inspector `--strict`) accept every tool `inputSchema` while keeping
/// `"additionalProperties": true` intact.
fn rewrite_bare_true_subschemas(map: &mut Map<String, Value>) {
    for &key in SUBSCHEMA_MAP_KEYWORDS {
        if let Some(Value::Object(entries)) = map.get_mut(key) {
            for sub in entries.values_mut() {
                if *sub == Value::Bool(true) {
                    *sub = Value::Object(Map::new());
                }
            }
        }
    }
    for &key in SUBSCHEMA_VALUE_KEYWORDS {
        if key == "additionalProperties" {
            continue;
        }
        if let Some(sub) = map.get_mut(key)
            && *sub == Value::Bool(true)
        {
            *sub = Value::Object(Map::new());
        }
    }
    for &key in SUBSCHEMA_ARRAY_KEYWORDS {
        if let Some(Value::Array(items)) = map.get_mut(key) {
            for sub in items {
                if *sub == Value::Bool(true) {
                    *sub = Value::Object(Map::new());
                }
            }
        }
    }
}

fn can_unwrap_single_one_of(map: &Map<String, Value>, single: &Map<String, Value>) -> bool {
    map.keys()
        .all(|k| k == "oneOf" || NON_INTERACTING_ONE_OF_SIBLINGS.contains(&k.as_str()))
        && !single.contains_key("$id")
        && !single.contains_key("$defs")
        && single
            .iter()
            .all(|(k, v)| map.get(k).is_none_or(|existing| existing == v))
}

/// Collapses `"oneOf": [{"type":"string","const":"a",...}, ...]` into
/// `"type": "string", "enum": ["a", ...]` when every branch is a pure string
/// constant with no extra validation keywords.
fn collapse_string_const_one_of(map: &mut Map<String, Value>) {
    if map.contains_key("enum")
        || map
            .get("type")
            .is_some_and(|t| t.as_str() != Some("string"))
    {
        return;
    }
    let Some(Value::Array(branches)) = map.get("oneOf") else {
        return;
    };
    if branches.is_empty() {
        return;
    }

    let mut values = Vec::with_capacity(branches.len());
    let mut seen = BTreeSet::new();
    for branch in branches {
        let Some(obj) = branch.as_object() else {
            return;
        };
        if obj.get("type").and_then(Value::as_str) != Some("string") {
            return;
        }
        let Some(constant) = obj.get("const").and_then(Value::as_str) else {
            return;
        };
        if !obj
            .keys()
            .all(|k| matches!(k.as_str(), "type" | "const" | "description" | "title"))
        {
            return;
        }
        if !seen.insert(constant) {
            return;
        }
        values.push(Value::String(constant.to_owned()));
    }

    map.remove("oneOf");
    map.insert("type".to_owned(), Value::String("string".to_owned()));
    map.insert("enum".to_owned(), Value::Array(values));
}

struct TaggedBranchGroup {
    discriminator: String,
    template: Map<String, Value>,
    out_idx: usize,
    values: Vec<String>,
}

/// Merges structurally identical object branches inside a `oneOf` that differ
/// solely in one required string `const` discriminator property, folding those
/// distinct discriminator values into `"enum": [...]`.
///
/// Requiring the discriminator key to be in `required` ensures the original
/// branches are strictly mutually exclusive, so folding them into one `enum`
/// branch preserves `oneOf` semantics identically.
fn merge_identical_tagged_branches(branches: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(branches.len());
    let mut groups: Vec<TaggedBranchGroup> = Vec::new();

    for branch in branches {
        let Some((disc_key, disc_val, template)) = extract_tagged_template(&branch) else {
            out.push(branch);
            continue;
        };

        if let Some(group) = groups.iter_mut().find(|group| {
            group.discriminator == disc_key
                && group.template == template
                && !group.values.contains(&disc_val)
        }) {
            group.values.push(disc_val);
            if let Some(Value::Object(existing)) = out.get_mut(group.out_idx) {
                existing.remove("description");
                if let Some(Value::Object(props)) = existing.get_mut("properties") {
                    let mut enum_prop = Map::new();
                    enum_prop.insert("type".to_owned(), Value::String("string".to_owned()));
                    enum_prop.insert(
                        "enum".to_owned(),
                        Value::Array(group.values.iter().cloned().map(Value::String).collect()),
                    );
                    props.insert(disc_key, Value::Object(enum_prop));
                }
            }
        } else {
            let out_idx = out.len();
            out.push(branch);
            groups.push(TaggedBranchGroup {
                discriminator: disc_key,
                template,
                out_idx,
                values: vec![disc_val],
            });
        }
    }

    out
}

fn extract_tagged_template(branch: &Value) -> Option<(String, String, Map<String, Value>)> {
    let obj = branch.as_object()?;
    if obj.get("type").and_then(Value::as_str) != Some("object") {
        return None;
    }
    let props = obj.get("properties")?.as_object()?;
    let required = obj.get("required")?.as_array()?;

    let mut discriminator: Option<(&str, &str)> = None;
    for (prop_name, prop_schema) in props {
        let Some(prop_obj) = prop_schema.as_object() else {
            continue;
        };
        if prop_obj.get("type").and_then(Value::as_str) == Some("string")
            && let Some(constant) = prop_obj.get("const").and_then(Value::as_str)
            && prop_obj
                .keys()
                .all(|k| matches!(k.as_str(), "type" | "const" | "description"))
            && required
                .iter()
                .any(|r| r.as_str() == Some(prop_name.as_str()))
        {
            if discriminator.is_some() {
                return None;
            }
            discriminator = Some((prop_name.as_str(), constant));
        }
    }

    let (disc_key, disc_val) = discriminator?;
    let mut template = obj.clone();
    template.remove("description");
    if let Some(Value::Object(tmpl_props)) = template.get_mut("properties") {
        tmpl_props.insert(disc_key.to_owned(), Value::Null);
    }
    Some((disc_key.to_owned(), disc_val.to_owned(), template))
}

/// Drops `$defs` entries not transitively reachable from the root schema.
fn prune_unreachable_defs(schema: &mut Map<String, Value>) {
    if !resource_allows_def_rewrites(schema) {
        return;
    }
    let Some(Value::Object(defs)) = schema.remove("$defs") else {
        return;
    };

    let mut worklist = Vec::new();
    collect_refs(schema, &mut worklist);

    let mut reachable = BTreeSet::new();
    while let Some(name) = worklist.pop() {
        if reachable.insert(name.clone())
            && let Some(Value::Object(def_map)) = defs.get(&name)
            && !def_map.contains_key("$id")
        {
            collect_refs(def_map, &mut worklist);
        }
    }

    let kept: Map<String, Value> = defs
        .into_iter()
        .filter(|(name, _)| reachable.contains(name))
        .collect();
    if !kept.is_empty() {
        schema.insert("$defs".to_owned(), Value::Object(kept));
    }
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

struct RefUsage {
    count: usize,
    all_sites_conflict_free: bool,
    all_sites_annotation_only: bool,
}

/// Inlines standalone leaf `$defs` whose inlining shrinks serialized bytes and
/// single-use non-cyclic `$defs` whose call site carries only non-conflicting
/// annotation siblings. Iterates to a fixed point so chained single-use `$defs`
/// collapse completely.
fn inline_eligible_defs(schema: &mut Map<String, Value>) {
    if !resource_allows_def_rewrites(schema) {
        return;
    }
    let max_passes = schema
        .get("$defs")
        .and_then(Value::as_object)
        .map_or(0, Map::len)
        .max(1);
    for _ in 0..max_passes {
        if !inline_eligible_defs_once(schema) {
            break;
        }
        prune_unreachable_defs(schema);
    }
}

fn inline_eligible_defs_once(schema: &mut Map<String, Value>) -> bool {
    let Some(Value::Object(defs)) = schema.get("$defs") else {
        return false;
    };

    let mut usages: BTreeMap<String, RefUsage> = BTreeMap::new();
    record_ref_usages(schema, defs, &mut usages);

    let mut inlineable: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for (name, def_value) in defs {
        let Some(def_obj) = def_value.as_object() else {
            continue;
        };
        let Some(usage) = usages.get(name) else {
            continue;
        };
        if usage.count == 0 {
            continue;
        }
        let single_use_non_cyclic = usage.count == 1
            && usage.all_sites_annotation_only
            && !def_has_forbidden_single_use_keyword(def_obj)
            && !def_reaches_self(name, defs);
        let leaf_byte_shrinking = is_leaf_def(def_obj)
            && usage.all_sites_conflict_free
            && leaf_inline_shrinks_bytes(name, def_value, usage.count);
        if single_use_non_cyclic || leaf_byte_shrinking {
            inlineable.insert(name.clone(), def_obj.clone());
        }
    }

    if inlineable.is_empty() {
        return false;
    }

    replace_inlineable_refs(schema, &inlineable);
    true
}

fn leaf_inline_shrinks_bytes(name: &str, def_value: &Value, count: usize) -> bool {
    let def_bytes = serde_json::to_vec(def_value).map_or(usize::MAX, |v| v.len());
    // `"Name":<def>,` vs each `{"$ref":"#/$defs/Name"}` replaced by `<def>`.
    let ref_bytes = r##"{"$ref":"#/$defs/"}"##.len() + name.len();
    let cost_keep = def_bytes
        .saturating_add(name.len() + 4)
        .saturating_add(count.saturating_mul(ref_bytes));
    let cost_inline = count.saturating_mul(def_bytes);
    cost_inline <= cost_keep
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

fn ref_site_has_only_annotation_siblings(
    site: &Map<String, Value>,
    def_obj: &Map<String, Value>,
) -> bool {
    site.keys()
        .all(|k| k == "$ref" || is_annotation_only_key(k))
        && def_obj.keys().all(|k| k == "$ref" || !site.contains_key(k))
}

fn is_leaf_def(def: &Map<String, Value>) -> bool {
    def.iter().all(|(k, v)| match k.as_str() {
        "items" => v.as_object().is_some_and(is_strict_leaf_def),
        "additionalProperties" => v.is_boolean() || v.as_object().is_some_and(is_strict_leaf_def),
        other => LEAF_DEF_ALLOWED_KEYWORDS.contains(&other),
    })
}

fn is_strict_leaf_def(def: &Map<String, Value>) -> bool {
    def.keys()
        .all(|k| LEAF_DEF_ALLOWED_KEYWORDS.contains(&k.as_str()))
}

fn ref_site_is_conflict_free(site: &Map<String, Value>, def_obj: &Map<String, Value>) -> bool {
    if def_obj.contains_key("additionalProperties")
        && (site.contains_key("properties")
            || site.contains_key("patternProperties")
            || site.contains_key("unevaluatedProperties"))
    {
        return false;
    }
    if def_obj.contains_key("items")
        && (site.contains_key("prefixItems")
            || site.contains_key("contains")
            || site.contains_key("unevaluatedItems"))
    {
        return false;
    }
    def_obj.keys().all(|k| k == "$ref" || !site.contains_key(k))
}

fn record_ref_usages(
    map: &Map<String, Value>,
    defs: &Map<String, Value>,
    usages: &mut BTreeMap<String, RefUsage>,
) {
    walk_resource_subschemas(map, true, &mut |sub| {
        if let Some(def_name) = sub
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(decode_defs_ref)
        {
            let (conflict_free, annotation_only) = defs
                .get(&def_name)
                .and_then(Value::as_object)
                .map_or((false, false), |def_obj| {
                    (
                        ref_site_is_conflict_free(sub, def_obj),
                        ref_site_has_only_annotation_siblings(sub, def_obj),
                    )
                });
            let entry = usages.entry(def_name).or_insert(RefUsage {
                count: 0,
                all_sites_conflict_free: true,
                all_sites_annotation_only: true,
            });
            entry.count += 1;
            entry.all_sites_conflict_free &= conflict_free;
            entry.all_sites_annotation_only &= annotation_only;
        }
    });
}

fn replace_inlineable_refs(
    map: &mut Map<String, Value>,
    inlineable: &BTreeMap<String, Map<String, Value>>,
) {
    walk_resource_subschemas_mut(map, true, &mut |sub| {
        if let Some(def_name) = sub
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(decode_defs_ref)
            && let Some(def_obj) = inlineable.get(&def_name)
            && ref_site_is_conflict_free(sub, def_obj)
        {
            sub.remove("$ref");
            for (k, v) in def_obj {
                sub.insert(k.clone(), v.clone());
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::{Map, Value, json};

    use super::{
        INTERNAL_EXTENSION_KEYS, RUST_NUMERIC_FORMATS, base_input_schema, break_ref_cycles,
        collect_refs, compact_schema, decode_defs_ref, input_schema_for, visit_child_subschemas,
        walk_subschemas,
    };
    use crate::catalog::{Operation, Product};
    use crate::entries::operations_of;
    use crate::foxhound::crawl::CRAWL_START;
    use crate::foxhound::dataset_view::DATASET_PAGE;
    use crate::foxhound::read::CRAWL_READ;
    use crate::foxhound::sink::SINK_DELIVER;
    use crate::mcp_projection::is_mcp_eligible;
    use crate::page::LOCATOR_CLICK;
    use crate::page::identity::IDENTITY_IMPORT;
    use crate::page::pause::PAGE_PAUSE;
    use crate::page::read::PAGE_READ;
    use crate::run::{CATALOG_RUN_START, RUN_START};

    fn assert_no_ref_cycles(
        op_name: &str,
        map: &Map<String, Value>,
        defs: &Map<String, Value>,
        path: &mut Vec<String>,
        active: &mut BTreeSet<String>,
    ) {
        if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
            assert_ne!(
                reference, "#",
                "operation `{op_name}` has root self-reference `$ref: \"#\"`"
            );
            if let Some(def_name) = decode_defs_ref(reference) {
                assert!(
                    !active.contains(&def_name),
                    "operation `{op_name}` has recursive `$ref` cycle: {} -> {def_name}",
                    path.join(" -> ")
                );
                if let Some(Value::Object(target)) = defs.get(&def_name) {
                    active.insert(def_name.clone());
                    path.push(def_name.clone());
                    assert_no_ref_cycles(op_name, target, defs, path, active);
                    path.pop();
                    active.remove(&def_name);
                }
            }
        }
        visit_child_subschemas(map, false, &mut |child| {
            assert_no_ref_cycles(op_name, child, defs, path, active);
        });
    }

    fn assert_no_internal_keywords(op_name: &str, root: &Map<String, Value>) {
        walk_subschemas(root, true, &mut |map| {
            for &key in INTERNAL_EXTENSION_KEYS {
                assert!(
                    !map.contains_key(key),
                    "operation `{op_name}` leaked codegen extension `{key}` into MCP inputSchema"
                );
            }
            if let Some(fmt) = map.get("format").and_then(Value::as_str) {
                assert!(
                    !RUST_NUMERIC_FORMATS.contains(&fmt),
                    "operation `{op_name}` leaked Rust numeric format `{fmt}` into MCP inputSchema"
                );
            }
        });
    }

    #[test]
    fn all_mcp_input_schemas_are_acyclic() {
        for product in [Product::Collie, Product::Foxhound] {
            for op in operations_of(product).filter(|op| is_mcp_eligible(op)) {
                let schema = input_schema_for(op);
                let defs = schema
                    .get("$defs")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let mut path = Vec::new();
                let mut active = BTreeSet::new();
                assert_no_ref_cycles(op.name, &schema, &defs, &mut path, &mut active);
                for (def_name, def_schema) in &defs {
                    if let Some(def_map) = def_schema.as_object() {
                        active.insert(def_name.clone());
                        path.push(def_name.clone());
                        assert_no_ref_cycles(op.name, def_map, &defs, &mut path, &mut active);
                        path.pop();
                        active.remove(def_name);
                    }
                }
            }
        }
    }

    #[test]
    fn all_mcp_input_schemas_are_pruned_and_free_of_internal_extensions() {
        for product in [Product::Collie, Product::Foxhound] {
            for op in operations_of(product).filter(|op| is_mcp_eligible(op)) {
                let schema = input_schema_for(op);
                assert_no_internal_keywords(op.name, &schema);
                assert!(
                    !schema.contains_key("description"),
                    "operation `{}` root inputSchema should not duplicate Tool.description",
                    op.name
                );

                if let Some(Value::Object(defs)) = schema.get("$defs") {
                    let mut worklist = Vec::new();
                    collect_refs(&schema, &mut worklist);
                    let mut reachable = BTreeSet::new();
                    while let Some(name) = worklist.pop() {
                        if reachable.insert(name.clone())
                            && let Some(Value::Object(target)) = defs.get(&name)
                        {
                            collect_refs(target, &mut worklist);
                        }
                    }
                    for def_name in defs.keys() {
                        assert!(
                            reachable.contains(def_name),
                            "operation `{}` carries orphan $defs entry `{def_name}`",
                            op.name
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn locator_schema_keeps_composed_steps_and_breaks_only_back_edge() {
        let schema = input_schema_for(&LOCATOR_CLICK);
        let defs = schema["$defs"].as_object().expect("$defs object");
        // Single-use Locator, LocatorStep, and LocatorRegex inline directly;
        // multi-use defs remain in $defs under compact 1-char keys.
        assert!(!defs.contains_key("Locator"));
        assert!(!defs.contains_key("LocatorStep"));
        assert!(!defs.contains_key("LocatorRegex"));
        assert!(
            !defs.contains_key("ClickParams"),
            "resolved root params struct must not remain as an orphan in $defs"
        );
        assert!(
            defs.keys().all(|k| k.len() == 1),
            "multi-use $defs keys must be shortened: {defs:?}"
        );
        let locator = &schema["properties"]["locator"];
        let by_def_name = decode_defs_ref(
            locator["properties"]["by"]["$ref"]
                .as_str()
                .expect("locator.by $ref"),
        )
        .expect("local $defs ref for LocatorBy");
        let locator_by = &defs[&by_def_name];

        let query_ref =
            &locator["properties"]["frames"]["items"]["oneOf"][0]["properties"]["locator"];
        assert_eq!(query_ref["type"], json!("object"));
        let query_def_name =
            decode_defs_ref(query_ref["$ref"].as_str().expect("frames.locator $ref"))
                .expect("local $defs ref for LocatorQuery");
        let locator_query = &defs[&query_def_name];
        assert_eq!(locator_query["type"], json!(["object", "null"]));
        assert_eq!(
            locator_query["properties"]["steps"]["items"],
            json!({ "type": "object" })
        );
        // LocatorBy collapses the 5 identical text/label/placeholder/alt_text/title branches
        // into one branch (7 -> 3), widens to nullable `type: ["object", "null"]` with
        // hoisted `required: ["kind"]`, `unevaluatedProperties: false`, and disjoint `anyOf`
        // branches, and collapses AriaRole's 84-branch oneOf into a string enum.
        assert_eq!(locator_by["type"], json!(["object", "null"]));
        assert_eq!(locator_by["required"], json!(["kind"]));
        assert_eq!(locator_by["unevaluatedProperties"], json!(false));
        let locator_by_branches = locator_by["anyOf"].as_array().expect("LocatorBy.anyOf");
        assert_eq!(locator_by_branches.len(), 3);
        assert!(
            locator_by_branches[0]["properties"]["role"]["enum"]
                .as_array()
                .is_some_and(|roles| roles.len() > 50),
            "AriaRole must compact into a string enum"
        );
        let text_def_name = decode_defs_ref(
            locator_by_branches[2]["properties"]["test_id"]["$ref"]
                .as_str()
                .expect("test_id $ref"),
        )
        .expect("local $defs ref for LocatorText");
        assert!(defs.contains_key(&text_def_name));
        // Inlined LocatorStep collapses first/last and and/or/locator (7 -> 4)
        // and hoists additionalProperties: false into unevaluatedProperties: false.
        let step_items = &locator["properties"]["steps"]["items"];
        assert_eq!(step_items["unevaluatedProperties"], json!(false));
        let step_branches = step_items["oneOf"]
            .as_array()
            .expect("inlined LocatorStep.oneOf");
        assert_eq!(step_branches.len(), 4);
        // Root property descriptions stay intact for LLM callers.
        assert!(
            schema["properties"]["force"]["description"]
                .as_str()
                .is_some_and(|d| !d.is_empty()),
            "root property descriptions must stay intact"
        );
    }

    #[test]
    fn property_named_format_or_open_is_preserved() {
        let mut schema: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "description": "Redundant root description",
            "properties": {
                "format": {
                    "type": "string",
                    "description": "Export format.",
                    "arrived_in": "0.1"
                },
                "open": {
                    "type": "boolean",
                    "description": "Keep open.",
                    "arrived_in": "0.1"
                },
                "count": {
                    "type": "integer",
                    "format": "uint32",
                    "minimum": 0,
                    "description": "Count."
                },
                "at": {
                    "type": "string",
                    "format": "date-time",
                    "description": "Timestamp."
                }
            }
        }))
        .unwrap();

        compact_schema(&mut schema);

        assert!(!schema.contains_key("description"));
        let props = schema["properties"].as_object().expect("properties");
        assert_eq!(
            props["format"],
            json!({ "type": "string", "description": "Export format." })
        );
        assert_eq!(
            props["open"],
            json!({ "type": "boolean", "description": "Keep open." })
        );
        assert_eq!(
            props["count"],
            json!({ "type": "integer", "minimum": 0, "description": "Count." })
        );
        assert_eq!(
            props["at"],
            json!({ "type": "string", "format": "date-time", "description": "Timestamp." })
        );
    }

    #[test]
    fn tagged_one_of_merge_requires_discriminator_in_required() {
        let mut optional_disc: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "oneOf": [
                {
                    "type": "object",
                    "properties": { "kind": { "type": "string", "const": "a" } }
                },
                {
                    "type": "object",
                    "properties": { "kind": { "type": "string", "const": "b" } }
                }
            ]
        }))
        .unwrap();
        compact_schema(&mut optional_disc);
        assert_eq!(optional_disc["oneOf"].as_array().unwrap().len(), 2);

        let mut required_disc: Map<String, Value> = serde_json::from_value(json!({
            "oneOf": [
                {
                    "type": "object",
                    "required": ["kind"],
                    "properties": { "kind": { "type": "string", "const": "a" } }
                },
                {
                    "type": "object",
                    "required": ["kind"],
                    "properties": { "kind": { "type": "string", "const": "b" } }
                }
            ]
        }))
        .unwrap();
        compact_schema(&mut required_disc);
        assert!(!required_disc.contains_key("oneOf"));
        assert_eq!(
            required_disc["properties"]["kind"],
            json!({ "type": "string", "enum": ["a", "b"] })
        );
    }

    #[test]
    fn break_ref_cycles_breaks_mutual_recursion_like_microdata() {
        let mut schema: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "items": {
                    "type": "array",
                    "items": { "$ref": "#/$defs/MicrodataItem" }
                }
            },
            "$defs": {
                "MicrodataItem": {
                    "type": "object",
                    "properties": {
                        "properties": {
                            "type": "object",
                            "additionalProperties": {
                                "type": "array",
                                "items": { "$ref": "#/$defs/MicrodataValue" }
                            }
                        }
                    }
                },
                "MicrodataValue": {
                    "anyOf": [
                        { "type": "string" },
                        { "$ref": "#/$defs/MicrodataItem" }
                    ]
                }
            }
        }))
        .unwrap();

        break_ref_cycles(&mut schema);

        let defs = schema["$defs"].as_object().expect("$defs object").clone();
        let mut path = Vec::new();
        let mut active = BTreeSet::new();
        assert_no_ref_cycles(
            "synthetic.microdata",
            &schema,
            &defs,
            &mut path,
            &mut active,
        );
        assert_eq!(
            defs["MicrodataValue"]["anyOf"],
            json!([{ "type": "string" }, { "type": "object" }])
        );
    }

    fn assert_all_refs_local_and_resolved(
        op_name: &str,
        root: &Map<String, Value>,
        defs: &Map<String, Value>,
    ) {
        walk_subschemas(root, false, &mut |map| {
            if let Some(reference) = map.get("$ref") {
                let ref_str = reference.as_str().unwrap_or_else(|| {
                    panic!("operation `{op_name}` has non-string `$ref`: {reference}")
                });
                let def_name = decode_defs_ref(ref_str).unwrap_or_else(|| {
                    panic!("operation `{op_name}` has non-local or cross-tool `$ref`: `{ref_str}`")
                });
                assert!(
                    defs.contains_key(&def_name),
                    "operation `{op_name}` has dangling `$ref`: `{ref_str}`"
                );
            }
        });
    }

    #[test]
    fn all_mcp_input_schemas_are_valid_self_contained_draft_2020_12() {
        for product in [Product::Collie, Product::Foxhound] {
            for op in operations_of(product).filter(|op| is_mcp_eligible(op)) {
                let schema = input_schema_for(op);
                assert_eq!(
                    schema.get("type").and_then(Value::as_str),
                    Some("object"),
                    "operation `{}` root must have type: object",
                    op.name
                );
                assert!(
                    schema.get("properties").is_some_and(Value::is_object),
                    "operation `{}` root must have properties object",
                    op.name
                );

                let defs = schema
                    .get("$defs")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();

                assert_all_refs_local_and_resolved(op.name, &schema, &defs);
                for def_schema in defs.values() {
                    if let Some(def_map) = def_schema.as_object() {
                        assert_all_refs_local_and_resolved(op.name, def_map, &defs);
                    }
                }

                let value = Value::Object(schema);
                if let Err(err) = jsonschema::draft202012::meta::validate(&value) {
                    panic!(
                        "operation `{}` emitted invalid JSON Schema Draft 2020-12: {err}",
                        op.name
                    );
                }
                jsonschema::draft202012::new(&value).unwrap_or_else(|err| {
                    panic!(
                        "operation `{}` failed standalone Draft 2020-12 compilation: {err}",
                        op.name
                    )
                });
            }
        }
    }

    #[test]
    fn all_mcp_input_schemas_preserve_top_level_contract_against_uncompacted() {
        for product in [Product::Collie, Product::Foxhound] {
            for op in operations_of(product).filter(|op| is_mcp_eligible(op)) {
                let compacted = input_schema_for(op);
                let uncompacted = base_input_schema(op);

                let compacted_props: BTreeSet<&str> = compacted["properties"]
                    .as_object()
                    .expect("compacted properties")
                    .keys()
                    .map(String::as_str)
                    .collect();
                let uncompacted_props: BTreeSet<&str> = uncompacted["properties"]
                    .as_object()
                    .expect("uncompacted properties")
                    .keys()
                    .map(String::as_str)
                    .collect();
                assert_eq!(
                    compacted_props, uncompacted_props,
                    "operation `{}` changed top-level properties during compaction",
                    op.name
                );

                let required_set = |m: &Map<String, Value>| -> BTreeSet<String> {
                    m.get("required")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default()
                };
                assert_eq!(
                    required_set(&compacted),
                    required_set(&uncompacted),
                    "operation `{}` changed required fields during compaction",
                    op.name
                );
                assert_eq!(
                    compacted.get("deprecated"),
                    uncompacted.get("deprecated"),
                    "operation `{}` changed deprecated marker during compaction",
                    op.name
                );

                let compacted_val =
                    jsonschema::draft202012::new(&Value::Object(compacted)).expect("compacted");
                let uncompacted_val =
                    jsonschema::draft202012::new(&Value::Object(uncompacted)).expect("uncompacted");

                for probe in [json!({}), json!([]), json!("str"), json!(42), Value::Null] {
                    assert_eq!(
                        compacted_val.is_valid(&probe),
                        uncompacted_val.is_valid(&probe),
                        "operation `{}` validation diverged on probe {probe}",
                        op.name
                    );
                }
            }
        }
    }

    fn valid_locator_click_payloads() -> [Value; 3] {
        [
            json!({
                "locator": {
                    "page_id": "page-1",
                    "selector": "",
                    "by": { "kind": "role", "role": "button", "name": "Submit" },
                    "steps": [
                        { "kind": "first" },
                        { "kind": "nth", "index": 0 },
                        { "kind": "filter", "has_text": "Go", "visible": true },
                        {
                            "kind": "and",
                            "locator": {
                                "selector": "",
                                "by": { "kind": "label", "text": "Submit" }
                            }
                        }
                    ]
                },
                "button": "left",
                "click_count": 2,
                "delay": 50,
                "force": true
            }),
            json!({
                "locator": {
                    "page_id": "page-1",
                    "selector": "",
                    "by": { "kind": "placeholder", "text": "Search...", "exact": true },
                    "steps": [{ "kind": "last" }]
                }
            }),
            json!({
                "locator": {
                    "page_id": "page-1",
                    "selector": "#ok",
                    "by": { "kind": "test_id", "test_id": "submit-btn" }
                }
            }),
        ]
    }

    fn invalid_locator_click_payloads() -> [Value; 7] {
        [
            // Invalid AriaRole string rejected by compacted enum.
            json!({
                "locator": {
                    "page_id": "page-1",
                    "selector": "",
                    "by": { "kind": "role", "role": "not_a_real_aria_role" }
                }
            }),
            // Unknown discriminator value rejected by merged tagged branch.
            json!({
                "locator": {
                    "page_id": "page-1",
                    "selector": "",
                    "by": { "kind": "unknown_kind", "text": "x" }
                }
            }),
            // Missing required `text` on merged text/label/placeholder/alt_text/title branch.
            json!({
                "locator": {
                    "page_id": "page-1",
                    "selector": "",
                    "by": { "kind": "text" }
                }
            }),
            // Out-of-range integer rejected (`minimum`/`maximum` preserved after stripping uint format).
            json!({
                "locator": { "page_id": "page-1", "selector": "#ok" },
                "click_count": 11
            }),
            json!({
                "locator": { "page_id": "page-1", "selector": "#ok" },
                "delay": -1
            }),
            // Unknown LocatorStep kind rejected.
            json!({
                "locator": {
                    "page_id": "page-1",
                    "selector": "#ok",
                    "steps": [{ "kind": "second" }]
                }
            }),
            // Missing required top-level `locator` rejected.
            json!({ "force": true }),
        ]
    }

    fn assert_operation_validation_equivalence(
        op: &Operation,
        valid_payloads: &[Value],
        invalid_payloads: &[Value],
    ) {
        let compacted = jsonschema::draft202012::new(&Value::Object(input_schema_for(op)))
            .unwrap_or_else(|e| panic!("compacted {}: {e}", op.name));
        let uncompacted = jsonschema::draft202012::new(&Value::Object(base_input_schema(op)))
            .unwrap_or_else(|e| panic!("uncompacted {}: {e}", op.name));

        for payload in valid_payloads {
            assert!(
                uncompacted.is_valid(payload),
                "{}: unexpected uncompacted rejection on {payload}",
                op.name
            );
            assert!(
                compacted.is_valid(payload),
                "{}: compacted schema rejected valid payload {payload}",
                op.name
            );
        }
        for payload in invalid_payloads {
            assert!(
                !uncompacted.is_valid(payload),
                "{}: unexpected uncompacted acceptance on {payload}",
                op.name
            );
            assert!(
                !compacted.is_valid(payload),
                "{}: compacted schema accepted invalid payload {payload}",
                op.name
            );
        }
    }

    #[test]
    fn compacted_locator_schema_validates_identically_to_uncompacted() {
        assert_operation_validation_equivalence(
            &LOCATOR_CLICK,
            &valid_locator_click_payloads(),
            &invalid_locator_click_payloads(),
        );
    }

    #[test]
    fn compacted_representative_tool_schemas_validate_identically_to_uncompacted() {
        assert_foxhound_representative_tool_equivalence();
        assert_collie_representative_tool_equivalence();
    }

    fn assert_foxhound_representative_tool_equivalence() {
        assert_operation_validation_equivalence(
            &SINK_DELIVER,
            &[
                json!({ "run_id": "run_1", "sink": "archive", "action": { "kind": "replay" } }),
                json!({ "run_id": "run_1", "sink": "archive", "action": { "kind": "backfill" } }),
                json!({
                    "run_id": "run_1",
                    "sink": "archive",
                    "action": { "kind": "redeliver", "delivery_id": "run_1/archive/items/1" }
                }),
            ],
            &[
                json!({ "run_id": "run_1", "sink": "archive", "action": { "kind": "not_an_action" } }),
                json!({ "run_id": "run_1", "sink": "archive", "action": { "kind": "redeliver" } }),
                json!({ "run_id": "run_1", "sink": "archive" }),
            ],
        );
        assert_operation_validation_equivalence(
            &CRAWL_START,
            &[json!({ "seeds": [{ "url": "https://example.com", "label": "page" }] })],
            &[
                json!({ "seeds": [] }),
                json!({
                    "seeds": [{ "url": "https://example.com", "label": "page" }],
                    "hooks": []
                }),
            ],
        );
        assert_operation_validation_equivalence(
            &CATALOG_RUN_START,
            &[json!({ "target": { "kind": "plan_replay", "plan": "plan.json" } })],
            &[
                json!({ "target": { "kind": "unknown_kind" } }),
                json!({ "run_id": "run_1" }),
            ],
        );
        assert_operation_validation_equivalence(
            &DATASET_PAGE,
            &[json!({ "run_id": "run_1", "dataset": "items", "limit": 50 })],
            &[
                json!({ "run_id": "run_1", "dataset": "items", "limit": -1 }),
                json!({ "run_id": "run_1" }),
            ],
        );
    }

    fn assert_collie_representative_tool_equivalence() {
        assert_operation_validation_equivalence(
            &PAGE_READ,
            &[
                json!({
                    "page_id": "page_1",
                    "fields": { "title": { "locator": { "kind": "css", "selector": "h1" } } }
                }),
                json!({
                    "page_id": "page_1",
                    "fields": { "title": { "locator": { "kind": "xpath", "selector": "//h1" } } }
                }),
            ],
            &[
                json!({
                    "page_id": "page_1",
                    "fields": { "title": { "locator": { "kind": "unknown", "selector": "h1" } } }
                }),
                json!({ "page_id": "page_1" }),
            ],
        );
        assert_operation_validation_equivalence(
            &IDENTITY_IMPORT,
            &[json!({
                "name": "acct",
                "source": { "kind": "state_file", "path": "state.json" },
                "proxy_kind": "datacenter"
            })],
            &[
                json!({
                    "name": "acct",
                    "source": { "kind": "state_file", "path": "state.json" },
                    "proxy_kind": "not_a_proxy_kind"
                }),
                json!({ "name": "acct" }),
            ],
        );
        assert_operation_validation_equivalence(
            &PAGE_PAUSE,
            &[
                json!({ "page_id": "page_1" }),
                json!({ "page_id": "page_1", "reason": "Solve login", "timeout": null }),
            ],
            &[
                json!({ "page_id": "page_1", "timeout": -5 }),
                json!({ "reason": "missing page_id" }),
            ],
        );
    }

    #[test]
    fn single_branch_one_of_does_not_unwrap_across_interacting_siblings() {
        // Outer additionalProperties: false interacts with inner properties:
        // before compaction, {"kind": "a"} is rejected because outer does not
        // declare "kind". Unwrapping would wrongly accept it.
        let before: Map<String, Value> = serde_json::from_value(json!({
            "additionalProperties": false,
            "oneOf": [
                {
                    "type": "object",
                    "required": ["kind"],
                    "properties": { "kind": { "type": "string", "const": "a" } }
                },
                {
                    "type": "object",
                    "required": ["kind"],
                    "properties": { "kind": { "type": "string", "const": "b" } }
                }
            ]
        }))
        .unwrap();
        let mut after = before.clone();
        compact_schema(&mut after);

        assert!(
            after.contains_key("oneOf"),
            "must not unwrap oneOf when outer has additionalProperties: false"
        );
        let v_before = jsonschema::draft202012::new(&Value::Object(before)).unwrap();
        let v_after = jsonschema::draft202012::new(&Value::Object(after)).unwrap();
        assert!(!v_before.is_valid(&json!({ "kind": "a" })));
        assert!(!v_after.is_valid(&json!({ "kind": "a" })));

        // Outer properties + inner additionalProperties: false / if+then / contains+minContains
        for case in [
            json!({
                "properties": { "outer": { "type": "string" } },
                "oneOf": [
                    {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["kind"],
                        "properties": { "kind": { "type": "string", "const": "a" } }
                    },
                    {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["kind"],
                        "properties": { "kind": { "type": "string", "const": "b" } }
                    }
                ]
            }),
            json!({
                "if": { "properties": { "x": { "const": 1 } } },
                "oneOf": [
                    {
                        "type": "object",
                        "required": ["kind"],
                        "properties": { "kind": { "type": "string", "const": "a" } },
                        "then": { "required": ["y"] }
                    },
                    {
                        "type": "object",
                        "required": ["kind"],
                        "properties": { "kind": { "type": "string", "const": "b" } },
                        "then": { "required": ["y"] }
                    }
                ]
            }),
            json!({
                "contains": { "type": "integer" },
                "oneOf": [
                    { "minContains": 2 }
                ]
            }),
        ] {
            let mut schema: Map<String, Value> = serde_json::from_value(case).unwrap();
            compact_schema(&mut schema);
            assert!(
                schema.contains_key("oneOf"),
                "interacting sibling must block single-branch oneOf unwrapping: {schema:?}"
            );
        }
    }

    #[test]
    fn literal_json_value_keywords_are_never_treated_as_schema_refs() {
        let mut schema: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "literal_def_ref": { "const": { "$ref": "#/$defs/Small" } },
                "literal_root_ref": { "const": { "$ref": "#" } }
            },
            "$defs": {
                "Small": { "type": "string" }
            }
        }))
        .unwrap();

        break_ref_cycles(&mut schema);
        compact_schema(&mut schema);

        assert_eq!(
            schema["properties"]["literal_def_ref"]["const"],
            json!({ "$ref": "#/$defs/Small" })
        );
        assert_eq!(
            schema["properties"]["literal_root_ref"]["const"],
            json!({ "$ref": "#" })
        );
        assert!(
            !schema.contains_key("$defs"),
            "unreferenced $defs entry mentioned only inside const must be pruned"
        );
    }

    #[test]
    fn property_literally_named_defs_keeps_referenced_def_alive() {
        let mut schema: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "$defs": { "$ref": "#/$defs/Foo" }
            },
            "$defs": {
                "Foo": {
                    "type": "object",
                    "properties": { "a": { "type": "string" } }
                }
            }
        }))
        .unwrap();

        compact_schema(&mut schema);

        // `properties.$defs` must be walked as a property (not skipped as `$defs`),
        // keeping `Foo` alive through pruning and inlining its single use cleanly.
        assert_eq!(
            schema["properties"]["$defs"],
            json!({
                "type": "object",
                "properties": { "a": { "type": "string" } }
            })
        );
        assert!(!schema.contains_key("$defs"));
        assert_all_refs_local_and_resolved("synthetic.prop_named_defs", &schema, &Map::new());
    }

    #[test]
    fn rfc6901_and_rfc3986_defs_refs_are_decoded_and_cycles_broken() {
        assert_eq!(decode_defs_ref("#/$defs/a~1b").as_deref(), Some("a/b"));
        assert_eq!(decode_defs_ref("#/$defs/a~01b").as_deref(), Some("a~1b"));
        assert_eq!(decode_defs_ref("#/$defs/a%20b").as_deref(), Some("a b"));
        assert_eq!(decode_defs_ref("#/$defs/"), None);
        assert_eq!(decode_defs_ref("#/$defs/a/b"), None);
        assert_eq!(decode_defs_ref("#/$defs/a~2b"), None);
        assert_eq!(decode_defs_ref("#/$defs/a~"), None);
        assert_eq!(decode_defs_ref("#/$defs/%ZZ"), None);
        assert_eq!(decode_defs_ref("#/$defs/%FF"), None);

        let mut schema: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "slash": { "$ref": "#/$defs/a~1b" },
                "tilde_one": { "$ref": "#/$defs/a~01b" },
                "space": { "$ref": "#/$defs/a%20b" }
            },
            "$defs": {
                "a/b": {
                    "type": "object",
                    "properties": { "next": { "$ref": "#/$defs/a~1b" } }
                },
                "a~1b": {
                    "type": "object",
                    "properties": { "x": { "type": "string" } }
                },
                "a b": {
                    "type": "object",
                    "properties": { "y": { "type": "integer" } }
                }
            }
        }))
        .unwrap();

        break_ref_cycles(&mut schema);
        compact_schema(&mut schema);

        assert!(!schema.contains_key("$defs"));
        assert_eq!(
            schema["properties"]["slash"]["properties"]["next"],
            json!({ "type": "object" })
        );
        assert_eq!(
            schema["properties"]["tilde_one"]["properties"]["x"],
            json!({ "type": "string" })
        );
        assert_eq!(
            schema["properties"]["space"]["properties"]["y"],
            json!({ "type": "integer" })
        );
        let empty = Map::new();
        let mut path = Vec::new();
        let mut active = BTreeSet::new();
        assert_no_ref_cycles(
            "synthetic.escaped_refs",
            &schema,
            &empty,
            &mut path,
            &mut active,
        );
        assert_all_refs_local_and_resolved("synthetic.escaped_refs", &schema, &empty);
    }

    #[test]
    fn leaf_inlining_rejects_non_standalone_keywords_and_partial_conflicts() {
        // `minContains` interacts with sibling `contains` and must not be inlined.
        let mut min_contains_schema: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "arr": {
                    "type": "array",
                    "contains": { "type": "integer" },
                    "$ref": "#/$defs/MinThree"
                }
            },
            "$defs": {
                "MinThree": { "minContains": 3 }
            }
        }))
        .unwrap();
        compact_schema(&mut min_contains_schema);
        assert_eq!(
            min_contains_schema["properties"]["arr"]["$ref"],
            Value::String("#/$defs/MinThree".to_owned()),
            "minContains def must not be inlined beside contains"
        );
        assert!(min_contains_schema["$defs"]["MinThree"].is_object());

        // Two $ref sites where one conflicts on a sibling keyword: neither site
        // should be inlined (preventing partial inlining that keeps $defs AND
        // duplicates bytes).
        let mut partial_conflict: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "clean": { "$ref": "#/$defs/Tag" },
                "conflicting": { "$ref": "#/$defs/Tag", "type": "string" }
            },
            "$defs": {
                "Tag": { "type": "string", "minLength": 1 }
            }
        }))
        .unwrap();
        compact_schema(&mut partial_conflict);
        let clean_ref = partial_conflict["properties"]["clean"]["$ref"]
            .as_str()
            .expect("partial conflict must prevent inlining clean site");
        assert_eq!(
            partial_conflict["properties"]["conflicting"]["$ref"].as_str(),
            Some(clean_ref),
            "both sites must continue referencing the same un-inlined def"
        );
        let tag_def_name = decode_defs_ref(clean_ref).expect("local $defs ref");
        assert!(partial_conflict["$defs"][&tag_def_name].is_object());
    }

    #[test]
    fn non_object_recursive_back_edge_emits_empty_schema() {
        let mut schema: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "tree": { "$ref": "#/$defs/Tree" }
            },
            "$defs": {
                "Tree": {
                    "anyOf": [
                        { "type": "string" },
                        { "type": "array", "items": { "$ref": "#/$defs/Tree" } }
                    ]
                }
            }
        }))
        .unwrap();

        break_ref_cycles(&mut schema);

        assert_eq!(schema["$defs"]["Tree"]["anyOf"][1]["items"], json!({}));
        let validator = jsonschema::draft202012::new(&Value::Object(schema)).expect("valid");
        assert!(validator.is_valid(&json!({ "tree": "leaf" })));
        assert!(validator.is_valid(&json!({ "tree": ["leaf"] })));
    }

    #[test]
    fn string_const_one_of_with_arrived_in_collapses_bottom_up() {
        let mut schema: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "mode": {
                    "oneOf": [
                        { "type": "string", "const": "fast", "arrived_in": "0.1" },
                        { "type": "string", "const": "thorough", "arrived_in": "0.2" }
                    ]
                }
            }
        }))
        .unwrap();

        compact_schema(&mut schema);

        assert_eq!(
            schema["properties"]["mode"],
            json!({ "type": "string", "enum": ["fast", "thorough"] })
        );
    }

    #[test]
    fn duplicate_string_const_one_of_and_conflicting_outer_keys_stay_lossless() {
        let mut duplicate_const: Map<String, Value> = serde_json::from_value(json!({
            "oneOf": [
                { "type": "string", "const": "a" },
                { "type": "string", "const": "a" }
            ]
        }))
        .unwrap();
        compact_schema(&mut duplicate_const);
        assert!(
            duplicate_const.contains_key("oneOf"),
            "duplicate oneOf const branches must not collapse into accepting enum"
        );

        let mut conflicting_outer: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": { "outer": { "type": "string" } },
            "oneOf": [
                {
                    "type": "object",
                    "required": ["kind"],
                    "properties": { "kind": { "type": "string", "const": "a" } }
                },
                {
                    "type": "object",
                    "required": ["kind"],
                    "properties": { "kind": { "type": "string", "const": "b" } }
                }
            ]
        }))
        .unwrap();
        compact_schema(&mut conflicting_outer);
        assert!(
            conflicting_outer.contains_key("oneOf"),
            "single merged oneOf branch must not overwrite conflicting outer properties"
        );
        let validator =
            jsonschema::draft202012::new(&Value::Object(conflicting_outer)).expect("valid schema");
        assert!(validator.is_valid(&json!({ "outer": "ok", "kind": "a" })));
        assert!(!validator.is_valid(&json!({ "outer": "ok", "kind": "c" })));
        assert!(!validator.is_valid(&json!({ "outer": 123, "kind": "a" })));
    }

    fn assert_no_bare_true_subschemas(op_name: &str, root: &Map<String, Value>) {
        walk_subschemas(root, true, &mut |map| {
            for &key in super::SUBSCHEMA_MAP_KEYWORDS {
                if let Some(Value::Object(entries)) = map.get(key) {
                    for (entry_key, sub) in entries {
                        assert_ne!(
                            sub,
                            &Value::Bool(true),
                            "operation `{op_name}` emitted bare `true` at `{key}.{entry_key}`"
                        );
                    }
                }
            }
            if let Some(Value::Object(defs)) = map.get("$defs") {
                for (def_name, sub) in defs {
                    assert_ne!(
                        sub,
                        &Value::Bool(true),
                        "operation `{op_name}` emitted bare `true` at `$defs.{def_name}`"
                    );
                }
            }
            for &key in super::SUBSCHEMA_VALUE_KEYWORDS {
                if key == "additionalProperties" {
                    continue;
                }
                assert_ne!(
                    map.get(key),
                    Some(&Value::Bool(true)),
                    "operation `{op_name}` emitted bare `true` at `{key}`"
                );
            }
            for &key in super::SUBSCHEMA_ARRAY_KEYWORDS {
                if let Some(Value::Array(items)) = map.get(key) {
                    for (idx, sub) in items.iter().enumerate() {
                        assert_ne!(
                            sub,
                            &Value::Bool(true),
                            "operation `{op_name}` emitted bare `true` at `{key}[{idx}]`"
                        );
                    }
                }
            }
        });
    }

    #[test]
    fn all_mcp_input_schemas_rewrite_bare_true_subschemas_to_empty_object() {
        for product in [Product::Collie, Product::Foxhound] {
            for op in operations_of(product).filter(|op| is_mcp_eligible(op)) {
                let schema = input_schema_for(op);
                assert_no_bare_true_subschemas(op.name, &schema);
            }
        }

        let run_start = input_schema_for(&RUN_START);
        assert_eq!(
            run_start["properties"]["recipe"]["properties"]["expose"]["additionalProperties"]["properties"]
                ["one_of"]["items"],
            json!({}),
            "run.start Exposure.one_of.items must normalize bare `true` to `{{}}`"
        );

        let mut synthetic: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "additionalProperties": true,
            "properties": {
                "any_val": true,
                "values": { "type": "array", "items": true },
                "union": { "anyOf": [true, { "type": "string" }] },
                "extra": {
                    "type": "object",
                    "additionalProperties": true
                }
            },
            "$defs": {
                "Any": true
            }
        }))
        .unwrap();

        compact_schema(&mut synthetic);

        assert_eq!(synthetic["additionalProperties"], Value::Bool(true));
        assert_eq!(
            synthetic["properties"]["extra"]["additionalProperties"],
            Value::Bool(true)
        );
        assert_eq!(synthetic["properties"]["any_val"], json!({}));
        assert_eq!(synthetic["properties"]["values"]["items"], json!({}));
        assert_eq!(
            synthetic["properties"]["union"]["anyOf"],
            json!([{}, { "type": "string" }])
        );
        assert_no_bare_true_subschemas("synthetic.bare_true", &synthetic);
    }

    #[test]
    fn b1_widens_multi_use_one_of_def_only_when_every_site_is_nullable() {
        let mut all_nullable: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "first": { "anyOf": [{ "$ref": "#/$defs/Choice" }, { "type": "null" }] },
                "second": { "anyOf": [{ "$ref": "#/$defs/Choice" }, { "type": "null" }] }
            },
            "$defs": {
                "Choice": {
                    "oneOf": [
                        { "type": "object", "required": ["a"], "properties": { "a": { "type": "string" } } },
                        { "type": "object", "required": ["b"], "properties": { "b": { "type": "integer" } } }
                    ]
                }
            }
        }))
        .unwrap();
        let before_all = all_nullable.clone();
        compact_schema(&mut all_nullable);

        let choice_ref = all_nullable["properties"]["first"]["$ref"]
            .as_str()
            .expect("first must keep $ref to widened Choice def");
        assert_eq!(
            all_nullable["properties"]["second"],
            json!({ "$ref": choice_ref })
        );
        let choice_def_name = decode_defs_ref(choice_ref).expect("local $defs ref");
        let widened_branches = all_nullable["$defs"][&choice_def_name]["oneOf"]
            .as_array()
            .expect("Choice.oneOf remains");
        assert_eq!(widened_branches.len(), 3);
        assert_eq!(widened_branches[2], json!({ "type": "null" }));

        let v_before = jsonschema::draft202012::new(&Value::Object(before_all)).unwrap();
        let v_after = jsonschema::draft202012::new(&Value::Object(all_nullable)).unwrap();
        assert!(v_before.is_valid(&json!({ "first": null, "second": { "a": "ok" } })));
        assert!(v_after.is_valid(&json!({ "first": null, "second": { "a": "ok" } })));
        assert!(v_before.is_valid(&json!({ "first": { "b": 7 }, "second": null })));
        assert!(v_after.is_valid(&json!({ "first": { "b": 7 }, "second": null })));
        assert!(!v_before.is_valid(&json!({ "first": { "a": "x", "b": 1 }, "second": null })));
        assert!(!v_after.is_valid(&json!({ "first": { "a": "x", "b": 1 }, "second": null })));
        assert!(!v_before.is_valid(&json!({ "first": 42 })));
        assert!(!v_after.is_valid(&json!({ "first": 42 })));

        // Negative control: one non-nullable site must prevent widening the shared $def.
        let mut mixed_nullability: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "opt": { "anyOf": [{ "$ref": "#/$defs/Choice" }, { "type": "null" }] },
                "req": { "$ref": "#/$defs/Choice" }
            },
            "$defs": {
                "Choice": {
                    "oneOf": [
                        { "type": "object", "required": ["a"], "properties": { "a": { "type": "string" } } },
                        { "type": "object", "required": ["b"], "properties": { "b": { "type": "integer" } } }
                    ]
                }
            }
        }))
        .unwrap();
        compact_schema(&mut mixed_nullability);

        let mixed_ref = mixed_nullability["properties"]["req"]["$ref"]
            .as_str()
            .expect("req keeps $ref to Choice");
        let mixed_def_name = decode_defs_ref(mixed_ref).expect("local $defs ref");
        assert_eq!(
            mixed_nullability["$defs"][&mixed_def_name]["oneOf"]
                .as_array()
                .expect("Choice.oneOf")
                .len(),
            2
        );
        let v_mixed = jsonschema::draft202012::new(&Value::Object(mixed_nullability)).unwrap();
        assert!(v_mixed.is_valid(&json!({ "opt": null, "req": { "a": "ok" } })));
        assert!(!v_mixed.is_valid(&json!({ "opt": null, "req": null })));
    }

    #[test]
    fn b2_collapses_nullable_const_any_of_preserving_type_and_semantics() {
        let mut schema: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "bare_bool": { "anyOf": [{ "const": true }, { "type": "null" }] },
                "typed_str": { "anyOf": [{ "type": "string", "const": "only" }, { "type": "null" }] },
                "null_const": { "anyOf": [{ "const": null }, { "type": "null" }] },
                "const_and_enum": { "anyOf": [{ "const": "a", "enum": ["a", "b"] }, { "type": "null" }] }
            }
        }))
        .unwrap();
        let before = schema.clone();
        compact_schema(&mut schema);

        assert_eq!(
            schema["properties"]["bare_bool"],
            json!({ "enum": [true, null] })
        );
        assert_eq!(
            schema["properties"]["typed_str"],
            json!({ "type": ["string", "null"], "enum": ["only", null] })
        );
        assert_eq!(
            schema["properties"]["null_const"],
            json!({ "enum": [null] })
        );
        assert!(
            schema["properties"]["const_and_enum"]
                .get("anyOf")
                .is_some(),
            "branch carrying both const and enum must stay untouched"
        );

        let value_after = Value::Object(schema);
        jsonschema::draft202012::meta::validate(&value_after).expect("valid Draft 2020-12");
        let v_before = jsonschema::draft202012::new(&Value::Object(before)).unwrap();
        let v_after = jsonschema::draft202012::new(&value_after).unwrap();

        assert!(
            v_before
                .is_valid(&json!({ "bare_bool": true, "typed_str": "only", "null_const": null }))
        );
        assert!(
            v_after
                .is_valid(&json!({ "bare_bool": true, "typed_str": "only", "null_const": null }))
        );
        assert!(v_before.is_valid(&json!({ "bare_bool": null, "typed_str": null })));
        assert!(v_after.is_valid(&json!({ "bare_bool": null, "typed_str": null })));
        assert!(!v_before.is_valid(&json!({ "bare_bool": false })));
        assert!(!v_after.is_valid(&json!({ "bare_bool": false })));
        assert!(!v_before.is_valid(&json!({ "typed_str": "other" })));
        assert!(!v_after.is_valid(&json!({ "typed_str": "other" })));

        // Real catalog check: crawl.read formats.contacts collapses cleanly and stays equivalent.
        let crawl_read = input_schema_for(&CRAWL_READ);
        assert_eq!(
            crawl_read["properties"]["formats"]["properties"]["contacts"],
            json!({ "enum": [true, null] })
        );
        assert_operation_validation_equivalence(
            &CRAWL_READ,
            &[
                json!({ "url": "https://example.com", "formats": { "contacts": true } }),
                json!({ "url": "https://example.com", "formats": { "contacts": null } }),
            ],
            &[
                json!({ "url": "https://example.com", "formats": { "contacts": false } }),
                json!({ "url": "https://example.com", "formats": { "contacts": "yes" } }),
            ],
        );

        // Real catalog check: locator.click preserves LocatorBy nullability AND rejects null on
        // non-nullable LocatorQuery / LocatorText sites.
        assert_operation_validation_equivalence(
            &LOCATOR_CLICK,
            &[
                json!({ "locator": { "page_id": "p1", "selector": "#ok", "by": null } }),
                json!({
                    "locator": {
                        "page_id": "p1",
                        "selector": "#ok",
                        "steps": [{ "kind": "and", "locator": { "selector": "#inner", "by": null } }]
                    }
                }),
            ],
            &[
                json!({
                    "locator": {
                        "page_id": "p1",
                        "selector": "#ok",
                        "steps": [{ "kind": "and", "locator": null }]
                    }
                }),
                json!({
                    "locator": {
                        "page_id": "p1",
                        "selector": "#ok",
                        "by": { "kind": "text", "text": null }
                    }
                }),
            ],
        );
    }

    #[test]
    fn b3_inlines_chained_single_use_non_cyclic_defs() {
        let mut chained: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "config": { "$ref": "#/$defs/Outer", "description": "Outer config." },
                "alias": { "$ref": "#/$defs/Alias" }
            },
            "$defs": {
                "Outer": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["inner"],
                    "properties": {
                        "inner": { "$ref": "#/$defs/Inner" }
                    }
                },
                "Inner": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["flag"],
                    "properties": {
                        "flag": { "type": "boolean" }
                    }
                },
                "Alias": { "$ref": "#/$defs/Target" },
                "Target": {
                    "type": "object",
                    "required": ["id"],
                    "properties": { "id": { "type": "string" } }
                }
            }
        }))
        .unwrap();
        let before_chained = chained.clone();
        compact_schema(&mut chained);

        assert!(
            !chained.contains_key("$defs"),
            "all single-use non-cyclic $defs must be inlined and pruned: {chained:?}"
        );
        assert_eq!(
            chained["properties"]["config"]["description"],
            json!("Outer config.")
        );
        assert_eq!(
            chained["properties"]["config"]["properties"]["inner"]["properties"]["flag"],
            json!({ "type": "boolean" })
        );
        assert_eq!(
            chained["properties"]["alias"]["properties"]["id"],
            json!({ "type": "string" })
        );
        let v_before = jsonschema::draft202012::new(&Value::Object(before_chained)).unwrap();
        let v_after = jsonschema::draft202012::new(&Value::Object(chained)).unwrap();
        assert!(
            v_before.is_valid(
                &json!({ "config": { "inner": { "flag": true } }, "alias": { "id": "a" } })
            )
        );
        assert!(
            v_after.is_valid(
                &json!({ "config": { "inner": { "flag": true } }, "alias": { "id": "a" } })
            )
        );
        assert!(!v_before.is_valid(&json!({ "config": { "inner": {} } })));
        assert!(!v_after.is_valid(&json!({ "config": { "inner": {} } })));
    }

    #[test]
    fn b3_guards_cyclic_and_resource_scoped_single_use_defs() {
        // Cyclic single-use $defs (passed directly to compact_schema without cycle breaking)
        // must NOT inline or loop.
        let mut cyclic: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "loop": { "$ref": "#/$defs/CycleA" }
            },
            "$defs": {
                "CycleA": {
                    "type": "object",
                    "properties": { "b": { "$ref": "#/$defs/CycleB" } }
                },
                "CycleB": {
                    "type": "object",
                    "properties": { "a": { "$ref": "#/$defs/CycleA" } }
                }
            }
        }))
        .unwrap();
        compact_schema(&mut cyclic);
        assert!(
            cyclic["$defs"]
                .as_object()
                .is_some_and(|d| d.contains_key("CycleA"))
        );

        // Single-use $def carrying a resource/scope keyword ($id) must NOT inline.
        let mut scoped: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "ext": { "$ref": "#/$defs/Scoped" }
            },
            "$defs": {
                "Scoped": {
                    "$id": "https://example.test/scoped.json",
                    "type": "object",
                    "properties": { "k": { "type": "string" } }
                }
            }
        }))
        .unwrap();
        compact_schema(&mut scoped);
        assert_eq!(
            scoped["properties"]["ext"]["$ref"],
            Value::String("#/$defs/Scoped".to_owned())
        );
    }

    fn assert_strict_string_enum_and_const_types(product: Product) {
        for op in operations_of(product).filter(|op| is_mcp_eligible(op)) {
            let schema = input_schema_for(op);
            walk_subschemas(&schema, true, &mut |sub| {
                let has_string_const = sub.get("const").is_some_and(Value::is_string);
                let has_string_enum = sub
                    .get("enum")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| arr.iter().any(Value::is_string));
                if has_string_const || has_string_enum {
                    let declares_string_type = match sub.get("type") {
                        Some(Value::String(ty)) => ty == "string",
                        Some(Value::Array(types)) => {
                            types.iter().any(|t| t.as_str() == Some("string"))
                        }
                        _ => false,
                    };
                    assert!(
                        declares_string_type,
                        "operation `{}` dropped `type: \"string\"` on string enum/const: {sub:?}",
                        op.name
                    );
                }
            });
        }
    }

    #[test]
    fn all_mcp_input_schemas_keep_type_on_string_enum_and_const_for_strict_validators() {
        assert_strict_string_enum_and_const_types(Product::Collie);
        assert_strict_string_enum_and_const_types(Product::Foxhound);
    }

    fn assert_schema_equivalence(
        before: &Map<String, Value>,
        after: &Map<String, Value>,
        valid_payloads: &[Value],
        invalid_payloads: &[Value],
    ) {
        let after_val = Value::Object(after.clone());
        jsonschema::draft202012::meta::validate(&after_val).expect("valid Draft 2020-12");
        let v_before = jsonschema::draft202012::new(&Value::Object(before.clone())).unwrap();
        let v_after = jsonschema::draft202012::new(&after_val).unwrap();
        for payload in valid_payloads {
            assert!(v_before.is_valid(payload), "before should accept {payload}");
            assert!(v_after.is_valid(payload), "after should accept {payload}");
        }
        for payload in invalid_payloads {
            assert!(
                !v_before.is_valid(payload),
                "before should reject {payload}"
            );
            assert!(!v_after.is_valid(payload), "after should reject {payload}");
        }
    }

    #[test]
    fn b1_does_not_inline_single_use_nullable_def_with_forbidden_keywords() {
        // Single-use nullable `oneOf` $def with nested `$defs` and an internal
        // pointer into `#/$defs/Scoped/oneOf/0/$defs/Local` must not be inlined
        // and pruned (which would leave a dangling `$ref`).
        let mut scoped_one_of: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "ext": { "anyOf": [{ "$ref": "#/$defs/Scoped" }, { "type": "null" }] }
            },
            "$defs": {
                "Scoped": {
                    "oneOf": [
                        {
                            "type": "object",
                            "$defs": { "Local": { "type": "string" } },
                            "required": ["k"],
                            "properties": {
                                "k": { "$ref": "#/$defs/Scoped/oneOf/0/$defs/Local" }
                            }
                        },
                        { "type": "integer" }
                    ]
                }
            }
        }))
        .unwrap();
        let before_one_of = scoped_one_of.clone();
        compact_schema(&mut scoped_one_of);

        assert!(
            scoped_one_of["$defs"]
                .as_object()
                .is_some_and(|defs| defs.contains_key("Scoped")),
            "single-use nullable $def with nested $defs must stay in $defs: {scoped_one_of:?}"
        );
        assert_schema_equivalence(
            &before_one_of,
            &scoped_one_of,
            &[
                json!({ "ext": { "k": "ok" } }),
                json!({ "ext": 1 }),
                json!({ "ext": null }),
            ],
            &[json!({ "ext": { "k": 1 } }), json!({ "ext": "bad" })],
        );

        // Single-use nullable object $def with nested `$id` / `$anchor` / `$dynamicAnchor`
        // must also stay in `$defs` rather than being inlined.
        let mut scoped_obj: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "ext": { "anyOf": [{ "$ref": "#/$defs/Holder" }, { "type": "null" }] }
            },
            "$defs": {
                "Holder": {
                    "type": "object",
                    "required": ["inner"],
                    "properties": {
                        "inner": {
                            "$id": "https://example.test/holder-inner.json",
                            "$anchor": "inner_anchor",
                            "type": "object",
                            "required": ["n"],
                            "properties": { "n": { "type": "integer" } }
                        }
                    }
                }
            }
        }))
        .unwrap();
        let before_obj = scoped_obj.clone();
        compact_schema(&mut scoped_obj);

        assert!(
            scoped_obj["$defs"]
                .as_object()
                .is_some_and(|defs| defs.contains_key("Holder")),
            "single-use nullable $def with nested $id/$anchor must stay in $defs: {scoped_obj:?}"
        );
        assert_schema_equivalence(
            &before_obj,
            &scoped_obj,
            &[
                json!({ "ext": { "inner": { "n": 3 } } }),
                json!({ "ext": null }),
            ],
            &[
                json!({ "ext": { "inner": { "n": "bad" } } }),
                json!({ "ext": 9 }),
            ],
        );
    }

    #[test]
    fn b1_and_b3_stop_at_call_site_id_resource_boundaries() {
        // B3: an embedded `$id` subschema referencing `#/$defs/Item` resolves
        // against its own `$defs`, never the root document's `$defs`.
        let mut b3_embedded: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "root_val": { "$ref": "#/$defs/Item" },
                "embedded": {
                    "$id": "https://example.test/embedded-b3.json",
                    "type": "object",
                    "required": ["val"],
                    "properties": {
                        "val": { "$ref": "#/$defs/Item" }
                    },
                    "$defs": {
                        "Item": { "type": "integer" }
                    }
                }
            },
            "$defs": {
                "Item": {
                    "type": "object",
                    "required": ["s"],
                    "properties": { "s": { "type": "string" } }
                }
            }
        }))
        .unwrap();
        let before_b3 = b3_embedded.clone();
        compact_schema(&mut b3_embedded);

        assert_eq!(
            b3_embedded["properties"]["embedded"]["properties"]["val"],
            json!({ "$ref": "#/$defs/Item" }),
            "embedded $id subschema must keep its local $ref intact"
        );
        assert_eq!(
            b3_embedded["properties"]["embedded"]["$defs"]["Item"],
            json!({ "type": "integer" })
        );
        assert_schema_equivalence(
            &before_b3,
            &b3_embedded,
            &[
                json!({ "embedded": { "val": 42 } }),
                json!({ "root_val": { "s": "hi" }, "embedded": { "val": 42 } }),
            ],
            &[
                json!({ "embedded": { "val": { "s": "hi" } } }),
                json!({ "root_val": 42, "embedded": { "val": 42 } }),
            ],
        );

        // B1: nullable `anyOf` inside an embedded `$id` subschema must never
        // inline or widen against root `$defs`.
        let mut b1_embedded: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "embedded": {
                    "$id": "https://example.test/embedded-b1.json",
                    "type": "object",
                    "properties": {
                        "val": { "anyOf": [{ "$ref": "#/$defs/Item" }, { "type": "null" }] }
                    },
                    "$defs": {
                        "Item": { "type": "integer" }
                    }
                }
            },
            "$defs": {
                "Item": {
                    "oneOf": [
                        { "type": "object", "required": ["s"], "properties": { "s": { "type": "string" } } },
                        { "type": "boolean" }
                    ]
                }
            }
        }))
        .unwrap();
        let before_b1 = b1_embedded.clone();
        compact_schema(&mut b1_embedded);

        assert_eq!(
            b1_embedded["properties"]["embedded"]["properties"]["val"],
            json!({ "anyOf": [{ "$ref": "#/$defs/Item" }, { "type": "null" }] }),
            "B1 must not cross embedded $id boundary to rewrite local nullable $ref"
        );
        assert_schema_equivalence(
            &before_b1,
            &b1_embedded,
            &[
                json!({ "embedded": { "val": 42 } }),
                json!({ "embedded": { "val": null } }),
            ],
            &[
                json!({ "embedded": { "val": { "s": "hi" } } }),
                json!({ "embedded": { "val": true } }),
            ],
        );

        // Embedded `$id` declared directly on a root `$defs` entry must not
        // confuse its local `#/$defs/Item` with root's `$defs.Item`.
        let mut def_embedded: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "ext": { "$ref": "#/$defs/Scoped" },
                "root_item": { "$ref": "#/$defs/Item" }
            },
            "$defs": {
                "Scoped": {
                    "$id": "https://example.test/scoped-def.json",
                    "type": "object",
                    "required": ["val"],
                    "properties": {
                        "val": { "$ref": "#/$defs/Item" }
                    },
                    "$defs": {
                        "Item": { "type": "integer" }
                    }
                },
                "Item": { "type": "string" }
            }
        }))
        .unwrap();
        let before_def = def_embedded.clone();
        compact_schema(&mut def_embedded);

        assert_schema_equivalence(
            &before_def,
            &def_embedded,
            &[json!({ "ext": { "val": 7 }, "root_item": "ok" })],
            &[json!({ "ext": { "val": "ok" }, "root_item": "ok" })],
        );
    }

    #[test]
    fn hoists_common_object_type_and_flattens_pure_nested_any_of_losslessly() {
        let mut union_schema: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "hop": {
                    "oneOf": [
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["kind", "selector"],
                            "properties": {
                                "kind": { "type": "string", "const": "owner" },
                                "selector": { "type": "string" }
                            }
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["kind"],
                            "properties": {
                                "kind": { "type": "string", "const": "any" }
                            }
                        }
                    ]
                },
                "opt": {
                    "anyOf": [
                        {
                            "anyOf": [
                                { "const": true },
                                {
                                    "type": "object",
                                    "additionalProperties": false,
                                    "properties": { "mode": { "type": "string" } }
                                }
                            ]
                        },
                        { "type": "null" }
                    ]
                },
                "guarded_inner": {
                    "anyOf": [
                        {
                            "type": "object",
                            "anyOf": [
                                { "required": ["a"], "properties": { "a": { "type": "string" } } },
                                { "required": ["b"], "properties": { "b": { "type": "integer" } } }
                            ]
                        },
                        { "type": "null" }
                    ]
                },
                "bare_branch": {
                    "oneOf": [
                        { "type": "object" },
                        { "type": "object", "required": ["x"] }
                    ]
                }
            }
        }))
        .unwrap();
        let before = union_schema.clone();
        compact_schema(&mut union_schema);

        let hop = union_schema["properties"]["hop"].as_object().unwrap();
        assert_eq!(hop.get("type"), Some(&json!("object")));
        let hop_branches = hop["oneOf"].as_array().unwrap();
        assert_eq!(hop_branches.len(), 2);
        assert!(hop_branches.iter().all(|b| b.get("type").is_none()));

        let opt_branches = union_schema["properties"]["opt"]["anyOf"]
            .as_array()
            .unwrap();
        assert_eq!(opt_branches.len(), 3);

        // Inner `anyOf` with sibling `"type": "object"` must NOT flatten into nullable outer `anyOf`.
        let guarded_branches = union_schema["properties"]["guarded_inner"]["anyOf"]
            .as_array()
            .unwrap();
        assert_eq!(guarded_branches.len(), 2);

        // Bare `{"type": "object"}` branch must NOT have `"type"` stripped into untyped `{}`.
        assert!(
            union_schema["properties"]["bare_branch"]
                .get("type")
                .is_none()
        );

        assert_schema_equivalence(
            &before,
            &union_schema,
            &[
                json!({ "hop": { "kind": "any" }, "opt": null, "guarded_inner": null }),
                json!({
                    "hop": { "kind": "owner", "selector": "#f" },
                    "opt": true,
                    "guarded_inner": { "a": "ok" }
                }),
                json!({ "opt": { "mode": "full" }, "guarded_inner": { "b": 1 } }),
            ],
            &[
                json!({ "hop": null }),
                json!({ "hop": "any" }),
                json!({ "hop": { "kind": "any", "extra": 1 } }),
                json!({ "hop": { "kind": "owner" } }),
                json!({ "opt": false }),
                json!({ "guarded_inner": "not-an-object" }),
            ],
        );
    }

    #[test]
    fn hoist_common_object_type_preserves_anchored_and_scoped_branches() {
        // Branch carrying `$anchor` referenced directly via `$ref: "#branch_a"`
        // must keep `"type": "object"` so `"direct": "not-an-object"` stays invalid.
        let mut anchored: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "u": {
                    "oneOf": [
                        { "$anchor": "branch_a", "type": "object", "required": ["a"] },
                        { "type": "object", "required": ["b"] }
                    ]
                },
                "direct": { "$ref": "#branch_a" }
            }
        }))
        .unwrap();
        let before_anchored = anchored.clone();
        compact_schema(&mut anchored);

        assert!(
            anchored["properties"]["u"].get("type").is_none(),
            "must not hoist type out of $anchor union"
        );
        assert_eq!(
            anchored["properties"]["u"]["oneOf"][0].get("type"),
            Some(&json!("object"))
        );
        assert_schema_equivalence(
            &before_anchored,
            &anchored,
            &[json!({ "u": { "a": 1 }, "direct": { "a": 2 } })],
            &[json!({ "u": { "a": 1 }, "direct": "not-an-object" })],
        );

        // Branch carrying `$dynamicAnchor` referenced via `$dynamicRef` must
        // likewise retain `"type": "object"`.
        let mut dynamic: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "u": {
                    "oneOf": [
                        { "$dynamicAnchor": "dyn_a", "type": "object", "required": ["a"] },
                        { "type": "object", "required": ["b"] }
                    ]
                },
                "direct": { "$dynamicRef": "#dyn_a" }
            }
        }))
        .unwrap();
        let before_dynamic = dynamic.clone();
        compact_schema(&mut dynamic);

        assert!(
            dynamic["properties"]["u"].get("type").is_none(),
            "must not hoist type out of $dynamicAnchor union"
        );
        assert_eq!(
            dynamic["properties"]["u"]["oneOf"][0].get("type"),
            Some(&json!("object"))
        );
        assert_schema_equivalence(
            &before_dynamic,
            &dynamic,
            &[json!({ "u": { "a": 1 }, "direct": { "a": 2 } })],
            &[json!({ "u": { "a": 1 }, "direct": "not-an-object" })],
        );

        // Branches whose only extra key is `$anchor`, `$defs`, `$schema`, or
        // `$vocabulary` must not have `"type": "object"` stripped into
        // unconstrained subschemas; empty nested `anyOf: []` must not flatten.
        let mut scoped: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "only_anchor": {
                    "oneOf": [
                        { "type": "object", "$anchor": "only_obj" },
                        { "type": "object", "required": ["x"] }
                    ]
                },
                "only_defs": {
                    "oneOf": [
                        { "type": "object", "$defs": { "Unused": { "type": "string" } } },
                        { "type": "object", "required": ["y"] }
                    ]
                },
                "only_schema": {
                    "oneOf": [
                        {
                            "type": "object",
                            "$schema": "https://json-schema.org/draft/2020-12/schema"
                        },
                        { "type": "object", "required": ["z"] }
                    ]
                },
                "only_vocab": {
                    "oneOf": [
                        { "type": "object", "$vocabulary": {} },
                        { "type": "object", "required": ["w"] }
                    ]
                }
            }
        }))
        .unwrap();
        compact_schema(&mut scoped);

        for prop in ["only_anchor", "only_defs", "only_schema", "only_vocab"] {
            assert!(
                scoped["properties"][prop].get("type").is_none(),
                "{prop} must not hoist type out of scoped branch"
            );
            assert_eq!(
                scoped["properties"][prop]["oneOf"][0].get("type"),
                Some(&json!("object")),
                "{prop} branch 0 must keep type: object"
            );
        }

        // Pure nested empty `{"anyOf": []}` must not collapse its parent into empty `anyOf`.
        let mut empty_nested: Map<String, Value> = serde_json::from_value(json!({
            "anyOf": [{ "anyOf": [] }]
        }))
        .unwrap();
        super::super::nullable::flatten_nested_any_of(&mut empty_nested);
        assert_eq!(empty_nested["anyOf"].as_array().map(Vec::len), Some(1));
    }

    #[test]
    fn collapses_nullable_tagged_object_one_of_and_hoists_required_losslessly() {
        let mut schema: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "tagged_opt": {
                    "oneOf": [
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["kind", "role"],
                            "properties": {
                                "kind": { "type": "string", "const": "role" },
                                "role": { "type": "string" }
                            }
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["kind", "text"],
                            "properties": {
                                "kind": { "type": "string", "enum": ["text", "label"] },
                                "text": { "type": "string" }
                            }
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["kind"],
                            "properties": { "kind": { "type": "string", "const": "any" } }
                        },
                        { "type": "null" }
                    ]
                },
                "overlapping_opt": {
                    "oneOf": [
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["kind", "a"],
                            "properties": {
                                "kind": { "type": "string", "enum": ["shared", "only_a"] },
                                "a": { "type": "string" }
                            }
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["kind", "b"],
                            "properties": {
                                "kind": { "type": "string", "enum": ["shared", "only_b"] },
                                "b": { "type": "integer" }
                            }
                        },
                        { "type": "null" }
                    ]
                },
                "non_object_kw_opt": {
                    "oneOf": [
                        {
                            "type": "object",
                            "required": ["kind"],
                            "properties": { "kind": { "type": "string", "const": "a" } },
                            "not": { "required": ["bad"] }
                        },
                        {
                            "type": "object",
                            "required": ["kind"],
                            "properties": { "kind": { "type": "string", "const": "b" } }
                        },
                        { "type": "null" }
                    ]
                }
            }
        }))
        .unwrap();
        let before = schema.clone();
        compact_schema(&mut schema);

        let tagged = schema["properties"]["tagged_opt"].as_object().unwrap();
        assert_eq!(tagged.get("type"), Some(&json!(["object", "null"])));
        assert_eq!(tagged.get("required"), Some(&json!(["kind"])));
        assert!(tagged.get("oneOf").is_none());
        let branches = tagged["anyOf"].as_array().unwrap();
        assert_eq!(branches.len(), 3);
        assert!(branches.iter().all(|b| b.get("type").is_none()));
        assert!(branches[2].get("required").is_none());
        assert!(
            schema["properties"]["overlapping_opt"]
                .get("oneOf")
                .is_some()
        );
        assert!(
            schema["properties"]["non_object_kw_opt"]
                .get("oneOf")
                .is_some()
        );

        assert_schema_equivalence(
            &before,
            &schema,
            &[
                json!({ "tagged_opt": null, "overlapping_opt": null, "non_object_kw_opt": null }),
                json!({ "tagged_opt": { "kind": "role", "role": "button" } }),
                json!({ "tagged_opt": { "kind": "label", "text": "Save" } }),
                json!({ "tagged_opt": { "kind": "any" } }),
                json!({ "overlapping_opt": { "kind": "shared", "a": "ok" } }),
                json!({ "non_object_kw_opt": { "kind": "a" } }),
            ],
            &[
                json!({ "tagged_opt": "not-an-object" }),
                json!({ "tagged_opt": {} }),
                json!({ "tagged_opt": { "kind": "role" } }),
                json!({ "tagged_opt": { "kind": "any", "extra": 1 } }),
                json!({ "overlapping_opt": { "kind": "shared", "a": "x", "b": 1 } }),
                json!({ "non_object_kw_opt": { "kind": "a", "bad": 1 } }),
            ],
        );
    }

    #[test]
    fn factors_repeated_subschemas_respecting_embedded_id_boundaries() {
        let mut schema: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "first": { "anyOf": [{ "$ref": "#/$defs/Text" }, { "type": "null" }] },
                "second": { "anyOf": [{ "$ref": "#/$defs/Text" }, { "type": "null" }] },
                "third": { "anyOf": [{ "$ref": "#/$defs/Text" }, { "type": "null" }] },
                "req": { "$ref": "#/$defs/Text" },
                "embedded": {
                    "$id": "https://example.test/embedded-dedup.json",
                    "type": "object",
                    "properties": {
                        "x": { "anyOf": [{ "$ref": "#/$defs/Text" }, { "type": "null" }] }
                    },
                    "$defs": { "Text": { "type": "integer" } }
                }
            },
            "$defs": {
                "Text": {
                    "anyOf": [
                        { "type": "string" },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["pattern"],
                            "properties": { "pattern": { "type": "string" } }
                        }
                    ]
                }
            }
        }))
        .unwrap();
        let before = schema.clone();
        compact_schema(&mut schema);

        assert!(schema["properties"]["first"].get("$ref").is_some());
        assert_eq!(
            schema["properties"]["first"],
            schema["properties"]["second"]
        );
        assert_eq!(schema["properties"]["first"], schema["properties"]["third"]);
        assert!(
            schema["properties"]["embedded"]["properties"]["x"]
                .get("anyOf")
                .is_some(),
            "dedup must not cross embedded $id boundaries"
        );

        assert_schema_equivalence(
            &before,
            &schema,
            &[
                json!({ "first": null, "second": "hi", "third": { "pattern": "^ok$" }, "req": "x", "embedded": { "x": 7 } }),
                json!({ "embedded": { "x": null } }),
            ],
            &[
                json!({ "req": null }),
                json!({ "first": 123 }),
                json!({ "embedded": { "x": "not-an-int" } }),
            ],
        );
    }

    #[test]
    fn hoists_common_additional_properties_to_unevaluated_properties_losslessly() {
        let mut schema: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "tagged_union": {
                    "oneOf": [
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["kind", "selector"],
                            "properties": {
                                "kind": { "type": "string", "const": "owner" },
                                "selector": { "type": "string" }
                            }
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["kind"],
                            "properties": { "kind": { "type": "string", "const": "any" } }
                        }
                    ]
                },
                "untagged_exclusive": {
                    "anyOf": [
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["cron"],
                            "properties": { "cron": { "type": "string" } }
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["every"],
                            "properties": { "every": { "type": "integer" } }
                        }
                    ]
                }
            }
        }))
        .unwrap();
        let before = schema.clone();
        compact_schema(&mut schema);

        let tagged = schema["properties"]["tagged_union"].as_object().unwrap();
        assert_eq!(tagged.get("unevaluatedProperties"), Some(&json!(false)));
        assert!(
            tagged["oneOf"]
                .as_array()
                .unwrap()
                .iter()
                .all(|b| b.get("additionalProperties").is_none())
        );

        let untagged = schema["properties"]["untagged_exclusive"]
            .as_object()
            .unwrap();
        assert_eq!(untagged.get("unevaluatedProperties"), Some(&json!(false)));
        assert!(untagged.get("oneOf").is_some() && untagged.get("anyOf").is_none());
        assert!(
            untagged["oneOf"]
                .as_array()
                .unwrap()
                .iter()
                .all(|b| b.get("additionalProperties").is_none())
        );

        assert_schema_equivalence(
            &before,
            &schema,
            &[
                json!({ "tagged_union": { "kind": "any" } }),
                json!({ "tagged_union": { "kind": "owner", "selector": "#f" } }),
                json!({ "untagged_exclusive": { "cron": "* * * * *" } }),
                json!({ "untagged_exclusive": { "every": 60 } }),
            ],
            &[
                json!({ "tagged_union": { "kind": "any", "extra": 1 } }),
                json!({ "untagged_exclusive": { "cron": "* * * * *", "every": 60 } }),
                json!({ "untagged_exclusive": { "cron": 123, "every": 60 } }),
                json!({ "untagged_exclusive": { "cron": "* * * * *", "extra": 1 } }),
            ],
        );
    }

    #[test]
    fn hoist_common_additional_properties_rejects_overlapping_and_nullable_exclusive_unions() {
        let mut schema: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "overlapping_one_of": {
                    "oneOf": [
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["a"],
                            "properties": { "a": { "type": "string" } }
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["a", "b"],
                            "properties": {
                                "a": { "type": "string" },
                                "b": { "type": "integer" }
                            }
                        }
                    ]
                },
                "nullable_exclusive_any_of": {
                    "type": ["object", "null"],
                    "anyOf": [
                        {
                            "additionalProperties": false,
                            "required": ["cron"],
                            "properties": { "cron": { "type": "string" } }
                        },
                        {
                            "additionalProperties": false,
                            "required": ["every"],
                            "properties": { "every": { "type": "integer" } }
                        }
                    ]
                }
            }
        }))
        .unwrap();
        let before = schema.clone();
        compact_schema(&mut schema);

        let overlap = schema["properties"]["overlapping_one_of"]
            .as_object()
            .unwrap();
        assert!(overlap.get("unevaluatedProperties").is_none());
        assert!(
            overlap["oneOf"]
                .as_array()
                .unwrap()
                .iter()
                .all(|b| b.get("additionalProperties") == Some(&json!(false)))
        );

        let nullable_exc = schema["properties"]["nullable_exclusive_any_of"]
            .as_object()
            .unwrap();
        assert!(nullable_exc.get("unevaluatedProperties").is_none());
        assert!(nullable_exc.get("anyOf").is_some());

        assert_schema_equivalence(
            &before,
            &schema,
            &[
                json!({ "overlapping_one_of": { "a": "ok" } }),
                json!({ "overlapping_one_of": { "a": "ok", "b": 1 } }),
                json!({ "nullable_exclusive_any_of": null }),
                json!({ "nullable_exclusive_any_of": { "cron": "0 * * * *" } }),
            ],
            &[
                json!({ "overlapping_one_of": { "a": "ok", "b": 1, "extra": 2 } }),
                json!({ "nullable_exclusive_any_of": { "cron": "0 * * * *", "every": 5 } }),
            ],
        );
    }

    #[test]
    fn hoists_common_properties_collapses_single_enum_and_folds_nested_nullable_const() {
        let mut schema: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "nested": {
                    "type": "object",
                    "properties": {
                        "html": {
                            "anyOf": [
                                { "const": true },
                                {
                                    "type": "object",
                                    "additionalProperties": false,
                                    "required": ["kind"],
                                    "properties": {
                                        "kind": { "type": "string", "enum": ["raw", "main"] }
                                    }
                                },
                                { "type": "null" }
                            ]
                        }
                    }
                },
                "root_nullable_any_of": {
                    "anyOf": [
                        { "const": true },
                        { "type": "string", "enum": ["auto"] },
                        { "type": "null" }
                    ]
                },
                "shared_prop_union": {
                    "oneOf": [
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["a"],
                            "properties": {
                                "a": { "type": "string" },
                                "timeout": { "type": ["integer", "null"], "minimum": 0 }
                            }
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["b"],
                            "properties": {
                                "b": { "type": "string" },
                                "timeout": { "type": ["integer", "null"], "minimum": 0 }
                            }
                        }
                    ]
                },
                "const_and_single_enum": { "type": "string", "const": "a", "enum": ["b"] }
            }
        }))
        .unwrap();
        let before = schema.clone();
        compact_schema(&mut schema);

        let html_branches = schema["properties"]["nested"]["properties"]["html"]["anyOf"]
            .as_array()
            .unwrap();
        assert_eq!(html_branches.len(), 2);
        assert_eq!(html_branches[0], json!({ "enum": [true, null] }));

        let root_branches = schema["properties"]["root_nullable_any_of"]["anyOf"]
            .as_array()
            .unwrap();
        assert_eq!(root_branches.len(), 3);
        assert!(root_branches.contains(&json!({ "type": "null" })));
        assert!(root_branches.contains(&json!({ "type": "string", "const": "auto" })));

        let shared = schema["properties"]["shared_prop_union"]
            .as_object()
            .unwrap();
        assert_eq!(shared.get("unevaluatedProperties"), Some(&json!(false)));
        assert_eq!(
            shared["properties"]["timeout"],
            json!({ "type": ["integer", "null"], "minimum": 0 })
        );
        assert_eq!(
            schema["properties"]["const_and_single_enum"],
            json!({ "type": "string", "const": "a", "enum": ["b"] })
        );

        assert_schema_equivalence(
            &before,
            &schema,
            &[
                json!({ "nested": { "html": true }, "root_nullable_any_of": null }),
                json!({ "nested": { "html": null }, "root_nullable_any_of": "auto" }),
                json!({ "nested": { "html": { "kind": "raw" } } }),
                json!({ "shared_prop_union": { "a": "x", "timeout": 100 } }),
                json!({ "shared_prop_union": { "b": "y", "timeout": null } }),
            ],
            &[
                json!({ "nested": { "html": false } }),
                json!({ "root_nullable_any_of": "other" }),
                json!({ "shared_prop_union": { "a": "x", "timeout": -1 } }),
                json!({ "shared_prop_union": { "a": "x", "b": "y" } }),
                json!({ "shared_prop_union": { "a": "x", "extra": 1 } }),
                json!({ "const_and_single_enum": "a" }),
            ],
        );
    }

    #[test]
    fn shortens_def_names_widens_mixed_nullable_objects_and_inlines_post_dedup_defs() {
        let mut schema: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "nested": {
                    "type": "object",
                    "properties": {
                        "req_query": { "$ref": "#/$defs/VeryLongQueryName" },
                        "req_query_2": { "$ref": "#/$defs/VeryLongQueryName" },
                        "opt_query_1": { "anyOf": [{ "$ref": "#/$defs/VeryLongQueryName" }, { "type": "null" }] },
                        "opt_query_2": { "anyOf": [{ "$ref": "#/$defs/VeryLongQueryName" }, { "type": "null" }] },
                        "rules_a": { "type": "array", "items": { "$ref": "#/$defs/LongSitemapRule" } },
                        "rules_b": { "type": "array", "items": { "$ref": "#/$defs/LongSitemapRule" } }
                    }
                },
                "embedded": {
                    "$id": "https://example.test/embedded-shorten.json",
                    "type": "object",
                    "properties": { "local": { "$ref": "#/$defs/VeryLongQueryName" } },
                    "$defs": { "VeryLongQueryName": { "type": "integer" } }
                }
            },
            "$defs": {
                "VeryLongQueryName": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": { "selector": { "type": "string" } }
                },
                "LongSitemapRule": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["label"],
                    "properties": { "label": { "type": "string" } }
                }
            }
        }))
        .unwrap();
        let before = schema.clone();
        compact_schema(&mut schema);

        let defs = schema["$defs"].as_object().expect("$defs");
        assert!(defs.keys().all(|k| k.len() == 1), "compact keys: {defs:?}");
        assert_eq!(defs.len(), 2, "wrapper removed + rule inlined: {defs:?}");
        assert_eq!(
            schema["properties"]["embedded"]["properties"]["local"],
            json!({ "$ref": "#/$defs/VeryLongQueryName" })
        );
        assert_eq!(
            schema["properties"]["embedded"]["$defs"]["VeryLongQueryName"],
            json!({ "type": "integer" })
        );

        assert_schema_equivalence(
            &before,
            &schema,
            &[json!({
                "nested": {
                    "req_query": { "selector": "a" },
                    "req_query_2": { "selector": "b" },
                    "opt_query_1": null,
                    "opt_query_2": { "selector": "c" },
                    "rules_a": [{ "label": "one" }],
                    "rules_b": [{ "label": "two" }]
                },
                "embedded": { "local": 42 }
            })],
            &[
                json!({ "nested": { "req_query": null } }),
                json!({ "nested": { "req_query_2": null } }),
                json!({ "nested": { "opt_query_1": 123 } }),
                json!({ "nested": { "rules_a": [{}] } }),
                json!({ "embedded": { "local": { "selector": "wrong-resource" } } }),
            ],
        );
    }

    #[test]
    fn shorten_def_names_skips_schemas_with_multi_segment_pointers() {
        let mut multi_seg: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "a": { "$ref": "#/$defs/Named" },
                "b": { "$ref": "#/$defs/Named" },
                "c": { "$ref": "#/$defs/Named/properties/x" }
            },
            "$defs": {
                "Named": {
                    "type": "object",
                    "required": ["x"],
                    "properties": { "x": { "type": "integer" } }
                }
            }
        }))
        .unwrap();
        let before_multi = multi_seg.clone();
        compact_schema(&mut multi_seg);
        assert!(
            multi_seg["$defs"]
                .as_object()
                .is_some_and(|d| d.contains_key("Named")),
            "multi-segment JSON Pointer must prevent renaming $defs keys"
        );
        assert_schema_equivalence(
            &before_multi,
            &multi_seg,
            &[json!({ "a": { "x": 1 }, "b": { "x": 2 }, "c": 3 })],
            &[json!({ "c": "not-an-int" })],
        );

        // Single-use `#/$defs/Named` plus a multi-segment pointer must neither
        // inline nor prune `Named`.
        let mut single_plus_multi: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "a": { "$ref": "#/$defs/Named" },
                "c": { "$ref": "#/$defs/Named/properties/x" }
            },
            "$defs": {
                "Named": {
                    "type": "object",
                    "required": ["x"],
                    "properties": { "x": { "type": "integer" } }
                }
            }
        }))
        .unwrap();
        let before_single_multi = single_plus_multi.clone();
        compact_schema(&mut single_plus_multi);
        assert!(
            single_plus_multi["$defs"]
                .as_object()
                .is_some_and(|d| d.contains_key("Named")),
            "multi-segment JSON Pointer must prevent single-use inlining/pruning"
        );
        assert_schema_equivalence(
            &before_single_multi,
            &single_plus_multi,
            &[json!({ "a": { "x": 1 }, "c": 3 })],
            &[json!({ "c": "not-an-int" })],
        );
    }

    #[test]
    fn widen_mixed_nullable_object_defs_preserves_escaped_rfc6901_defs_refs() {
        for (def_key, raw_ref) in [("~", "#/$defs/~0"), ("/", "#/$defs/~1")] {
            let mut schema: Map<String, Value> = serde_json::from_value(json!({
                "type": "object",
                "properties": {
                    "req": { "$ref": raw_ref },
                    "opt1": { "anyOf": [{ "$ref": raw_ref }, { "type": "null" }] },
                    "opt2": { "anyOf": [{ "$ref": raw_ref }, { "type": "null" }] }
                },
                "$defs": {
                    def_key: {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["x"],
                        "properties": { "x": { "type": "string" } }
                    }
                }
            }))
            .unwrap();
            let before = schema.clone();
            compact_schema(&mut schema);

            assert_eq!(
                schema["properties"]["opt1"]["$ref"].as_str(),
                Some(raw_ref),
                "widening must preserve RFC 6901 escaped $ref for `{def_key}`: {schema:?}"
            );
            assert_eq!(
                schema["properties"]["opt2"]["$ref"].as_str(),
                Some(raw_ref),
                "widening must preserve RFC 6901 escaped $ref for `{def_key}`: {schema:?}"
            );
            assert_eq!(
                schema["properties"]["req"],
                json!({ "$ref": raw_ref, "type": "object" }),
                "direct site must retain escaped $ref and object type guard: {schema:?}"
            );
            assert_schema_equivalence(
                &before,
                &schema,
                &[
                    json!({ "req": { "x": "a" }, "opt1": null, "opt2": { "x": "b" } }),
                    json!({ "req": { "x": "a" }, "opt1": { "x": "c" }, "opt2": null }),
                ],
                &[
                    json!({ "req": null }),
                    json!({ "opt1": 42 }),
                    json!({ "opt2": { "x": 1 } }),
                ],
            );
        }
    }

    #[test]
    fn def_rewrites_skip_root_id_and_non_fragment_uri_refs() {
        // Root `$id` with absolute URI `$ref` from both root and an embedded
        // `$id` subschema must prevent renaming/widening root `$defs`.
        let mut root_id: Map<String, Value> = serde_json::from_value(json!({
            "$id": "https://example.test/root.json",
            "type": "object",
            "properties": {
                "a": { "$ref": "#/$defs/VeryLongSharedDef" },
                "b": { "$ref": "#/$defs/VeryLongSharedDef" },
                "uri_direct": { "$ref": "https://example.test/root.json#/$defs/VeryLongSharedDef" },
                "opt1": { "anyOf": [{ "$ref": "#/$defs/VeryLongSharedDef" }, { "type": "null" }] },
                "opt2": { "anyOf": [{ "$ref": "#/$defs/VeryLongSharedDef" }, { "type": "null" }] },
                "embedded": {
                    "$id": "https://example.test/embedded.json",
                    "type": "object",
                    "properties": {
                        "back": { "$ref": "https://example.test/root.json#/$defs/VeryLongSharedDef" }
                    }
                }
            },
            "$defs": {
                "VeryLongSharedDef": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["x"],
                    "properties": { "x": { "type": "string" } }
                }
            }
        }))
        .unwrap();
        let before_root_id = root_id.clone();
        compact_schema(&mut root_id);

        assert!(
            root_id["$defs"]
                .as_object()
                .is_some_and(|d| d.contains_key("VeryLongSharedDef")),
            "root $id must prevent renaming $defs keys: {root_id:?}"
        );
        assert_eq!(
            root_id["$defs"]["VeryLongSharedDef"]["type"],
            json!("object"),
            "root $id must prevent widening $defs target: {root_id:?}"
        );
        assert_schema_equivalence(
            &before_root_id,
            &root_id,
            &[json!({
                "a": { "x": "1" },
                "b": { "x": "2" },
                "uri_direct": { "x": "3" },
                "opt1": null,
                "opt2": { "x": "4" },
                "embedded": { "back": { "x": "5" } }
            })],
            &[
                json!({ "uri_direct": null }),
                json!({ "embedded": { "back": null } }),
                json!({ "a": null }),
            ],
        );

        // Non-`#` relative URI `$ref` without root `$id` must also block
        // `$defs` key rewrites.
        let mut relative_uri: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "a": { "$ref": "#/$defs/VeryLongSharedDef" },
                "b": { "$ref": "#/$defs/VeryLongSharedDef" },
                "rel": { "$ref": "./#/$defs/VeryLongSharedDef" }
            },
            "$defs": {
                "VeryLongSharedDef": {
                    "type": "object",
                    "required": ["x"],
                    "properties": { "x": { "type": "string" } }
                }
            }
        }))
        .unwrap();
        compact_schema(&mut relative_uri);
        assert!(
            relative_uri["$defs"]
                .as_object()
                .is_some_and(|d| d.contains_key("VeryLongSharedDef")),
            "relative URI $ref must prevent renaming $defs keys: {relative_uri:?}"
        );
        assert_eq!(
            relative_uri["properties"]["rel"]["$ref"],
            json!("./#/$defs/VeryLongSharedDef")
        );
    }
}
