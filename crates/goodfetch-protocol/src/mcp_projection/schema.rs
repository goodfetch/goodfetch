//! MCP `inputSchema` generation, cycle breaking, and lossless JSON Schema
//! 2020-12 compaction (ADRs 0011, 0065, 0070, 0099; spec #608).

use std::collections::{BTreeMap, BTreeSet};

use schemars::generate::SchemaSettings;
use serde_json::{Map, Value};

use super::{OMITTED_GRANTING_PARAMS, OMITTED_HANDLER_PARAMS};
use crate::catalog::Operation;

/// Goodfetch-internal `#[schemars(extend(...))]` keywords used by SDK and doc
/// codegen, never part of MCP JSON Schema.
const INTERNAL_EXTENSION_KEYS: &[&str] =
    &["arrived_in", "catalog_only", "typed_by", "setting", "open"];

/// `schemars` Rust numeric-width `format` hints that are not JSON Schema
/// 2020-12 formats (constraints like `minimum: 0` stay intact).
const RUST_NUMERIC_FORMATS: &[&str] = &[
    "int8", "int16", "int32", "int64", "uint8", "uint16", "uint32", "uint64", "float", "double",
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
    compact_schema(&mut object);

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

/// Resolves a `$ref` root schema against `$defs` into an inline object schema
/// so every MCP client and framework adapter receives a top-level
/// `"type": "object"` schema.
fn resolve_root_object(root: Value, defs: &Map<String, Value>) -> Map<String, Value> {
    let Value::Object(mut map) = root else {
        return Map::new();
    };
    if let Some(reference) = map.get("$ref").and_then(Value::as_str)
        && let Some(def_name) = reference.strip_prefix("#/$defs/")
        && let Some(Value::Object(resolved)) = defs.get(def_name)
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

/// Breaks any recursive `$ref` cycle inside an MCP tool's `inputSchema` so
/// strict LLM tool-schema validators and adapters that eagerly inline `$defs`
/// (such as `CrewAI`'s `mcpadapt`) never enter infinite recursion.
///
/// Uses a deterministic 3-color DFS (`active` / `visited`) starting from the
/// root schema and then any remaining `$defs` entries. Each back-edge `$ref`
/// is replaced in place with `"type": "object"` while preserving sibling
/// keywords and leaving the full Rust protocol types intact.
fn break_ref_cycles(schema: &mut Map<String, Value>) {
    let mut defs = match schema.remove("$defs") {
        Some(Value::Object(map)) => map,
        Some(other) => {
            schema.insert("$defs".to_owned(), other);
            return;
        }
        None => {
            let mut active = BTreeSet::new();
            let mut visited = BTreeSet::new();
            let mut empty = Map::new();
            for value in schema.values_mut() {
                break_cycles_in_value(value, &mut empty, &mut active, &mut visited);
            }
            return;
        }
    };

    let mut active = BTreeSet::new();
    let mut visited = BTreeSet::new();
    for value in schema.values_mut() {
        break_cycles_in_value(value, &mut defs, &mut active, &mut visited);
    }

    let remaining: Vec<String> = defs.keys().cloned().collect();
    for name in remaining {
        visit_def(&name, &mut defs, &mut active, &mut visited);
    }

    if !defs.is_empty() {
        schema.insert("$defs".to_owned(), Value::Object(defs));
    }
}

fn visit_def(
    name: &str,
    defs: &mut Map<String, Value>,
    active: &mut BTreeSet<String>,
    visited: &mut BTreeSet<String>,
) {
    if visited.contains(name) || active.contains(name) {
        return;
    }
    let Some(slot) = defs.get_mut(name) else {
        return;
    };
    let mut def_value = std::mem::replace(slot, Value::Null);
    active.insert(name.to_owned());
    break_cycles_in_value(&mut def_value, defs, active, visited);
    active.remove(name);
    visited.insert(name.to_owned());
    if let Some(slot) = defs.get_mut(name) {
        *slot = def_value;
    }
}

fn break_cycles_in_value(
    node: &mut Value,
    defs: &mut Map<String, Value>,
    active: &mut BTreeSet<String>,
    visited: &mut BTreeSet<String>,
) {
    match node {
        Value::Object(map) => {
            if let Some(reference) = map.get("$ref").and_then(Value::as_str).map(str::to_owned) {
                if reference == "#" {
                    replace_back_edge(map);
                } else if let Some(def_name) = reference.strip_prefix("#/$defs/") {
                    if active.contains(def_name) {
                        replace_back_edge(map);
                    } else {
                        visit_def(def_name, defs, active, visited);
                    }
                }
            }
            for value in map.values_mut() {
                break_cycles_in_value(value, defs, active, visited);
            }
        }
        Value::Array(items) => {
            for item in items {
                break_cycles_in_value(item, defs, active, visited);
            }
        }
        _ => {}
    }
}

fn replace_back_edge(map: &mut Map<String, Value>) {
    map.remove("$ref");
    map.entry("type".to_owned())
        .or_insert_with(|| Value::String("object".to_owned()));
}

/// Applies lossless JSON Schema 2020-12 compaction to an MCP tool `inputSchema`:
/// strips codegen-only extensions and Rust integer-width `format` hints, drops
/// redundant root and `$defs` descriptions while keeping root property
/// descriptions, collapses pure string-`const` `oneOf` unions to `enum`, merges
/// structurally identical tagged-object `oneOf` branches, prunes unreachable
/// `$defs`, and inlines leaf `$defs` whose inlining shrinks serialized bytes.
fn compact_schema(schema: &mut Map<String, Value>) {
    normalize_schema_map(schema, SchemaScope::Root);
    prune_unreachable_defs(schema);
    inline_leaf_defs(schema);
    prune_unreachable_defs(schema);
}

fn normalize_schema_value(node: &mut Value, scope: SchemaScope) {
    if let Value::Object(map) = node {
        normalize_schema_map(map, scope);
    }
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
    if matches!(scope, SchemaScope::Root | SchemaScope::Def) {
        map.remove("description");
    }

    collapse_string_const_one_of(map);

    let child_scope = match scope {
        SchemaScope::Root | SchemaScope::RootProperty => SchemaScope::RootProperty,
        SchemaScope::Def => SchemaScope::Def,
    };

    for map_key in ["properties", "patternProperties", "dependentSchemas"] {
        if let Some(Value::Object(props)) = map.get_mut(map_key) {
            for prop_schema in props.values_mut() {
                normalize_schema_value(prop_schema, child_scope);
            }
        }
    }
    if let Some(Value::Object(defs)) = map.get_mut("$defs") {
        for def_schema in defs.values_mut() {
            normalize_schema_value(def_schema, SchemaScope::Def);
        }
    }

    for key in [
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
    ] {
        if let Some(sub) = map.get_mut(key) {
            normalize_schema_value(sub, child_scope);
        }
    }
    for key in ["oneOf", "anyOf", "allOf", "prefixItems"] {
        if let Some(Value::Array(branches)) = map.get_mut(key) {
            for branch in branches {
                normalize_schema_value(branch, child_scope);
            }
        }
    }

    if let Some(Value::Array(branches)) = map.get_mut("oneOf") {
        let merged = merge_identical_tagged_branches(std::mem::take(branches));
        if merged.len() == 1
            && let Some(Value::Object(single)) = merged.first()
            && single
                .iter()
                .all(|(k, v)| map.get(k).is_none_or(|existing| existing == v))
        {
            if let Some(Value::Object(single)) = merged.into_iter().next() {
                map.remove("oneOf");
                for (k, v) in single {
                    map.entry(k).or_insert(v);
                }
            }
        } else if let Some(Value::Array(branches)) = map.get_mut("oneOf") {
            *branches = merged;
        }
    }
}

/// Collapses `"oneOf": [{"type":"string","const":"a",...}, ...]` into
/// `"type": "string", "enum": ["a", ...]` when every branch is a pure string
/// constant with no extra validation keywords.
fn collapse_string_const_one_of(map: &mut Map<String, Value>) -> bool {
    if map.contains_key("enum")
        || map
            .get("type")
            .is_some_and(|t| t.as_str() != Some("string"))
    {
        return false;
    }
    let Some(Value::Array(branches)) = map.get("oneOf") else {
        return false;
    };
    if branches.is_empty() {
        return false;
    }

    let mut values = Vec::with_capacity(branches.len());
    let mut seen = BTreeSet::new();
    for branch in branches {
        let Some(obj) = branch.as_object() else {
            return false;
        };
        if obj.get("type").and_then(Value::as_str) != Some("string") {
            return false;
        }
        let Some(constant) = obj.get("const").and_then(Value::as_str) else {
            return false;
        };
        if !obj
            .keys()
            .all(|k| matches!(k.as_str(), "type" | "const" | "description" | "title"))
        {
            return false;
        }
        if !seen.insert(constant) {
            return false;
        }
        values.push(Value::String(constant.to_owned()));
    }

    map.remove("oneOf");
    map.insert("type".to_owned(), Value::String("string".to_owned()));
    map.insert("enum".to_owned(), Value::Array(values));
    true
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
    let Some(Value::Object(defs)) = schema.remove("$defs") else {
        return;
    };

    let mut worklist = Vec::new();
    for value in schema.values() {
        collect_refs(value, &mut worklist);
    }

    let mut reachable = BTreeSet::new();
    while let Some(name) = worklist.pop() {
        if reachable.insert(name.clone())
            && let Some(def_schema) = defs.get(&name)
        {
            collect_refs(def_schema, &mut worklist);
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

fn collect_refs(node: &Value, out: &mut Vec<String>) {
    match node {
        Value::Object(map) => {
            if let Some(def_name) = map
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|r| r.strip_prefix("#/$defs/"))
            {
                out.push(def_name.to_owned());
            }
            for (key, value) in map {
                if key != "$defs" {
                    collect_refs(value, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_refs(item, out);
            }
        }
        _ => {}
    }
}

/// Inlines leaf `$defs` (primitive / enum schemas with no nested object
/// properties, unions, array items, or `$ref`s) whenever inlining produces an
/// equal or smaller serialized schema than keeping a `$defs` entry + `$ref`s.
fn inline_leaf_defs(schema: &mut Map<String, Value>) {
    let Some(Value::Object(defs)) = schema.get("$defs") else {
        return;
    };

    let mut ref_counts: BTreeMap<String, usize> = BTreeMap::new();
    for (key, value) in schema.iter() {
        if key != "$defs" {
            count_refs(value, &mut ref_counts);
        }
    }
    for def_schema in defs.values() {
        count_refs(def_schema, &mut ref_counts);
    }

    let mut inlineable: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for (name, def_value) in defs {
        let Some(def_obj) = def_value.as_object() else {
            continue;
        };
        if !is_leaf_def(def_obj) {
            continue;
        }
        let count = ref_counts.get(name).copied().unwrap_or(0);
        if count == 0 {
            continue;
        }
        let def_bytes = serde_json::to_vec(def_value).map_or(usize::MAX, |v| v.len());
        // `"Name":<def>,` vs each `{"$ref":"#/$defs/Name"}` replaced by `<def>`.
        let ref_bytes = r##"{"$ref":"#/$defs/"}"##.len() + name.len();
        let cost_keep = def_bytes
            .saturating_add(name.len() + 4)
            .saturating_add(count.saturating_mul(ref_bytes));
        let cost_inline = count.saturating_mul(def_bytes);
        if cost_inline <= cost_keep {
            inlineable.insert(name.clone(), def_obj.clone());
        }
    }

    if inlineable.is_empty() {
        return;
    }

    for (key, value) in schema.iter_mut() {
        if key != "$defs" {
            replace_inlineable_refs(value, &inlineable);
        }
    }
    if let Some(Value::Object(defs_mut)) = schema.get_mut("$defs") {
        for def_value in defs_mut.values_mut() {
            replace_inlineable_refs(def_value, &inlineable);
        }
    }
}

fn is_leaf_def(def: &Map<String, Value>) -> bool {
    !def.keys().any(|k| {
        matches!(
            k.as_str(),
            "$ref"
                | "$defs"
                | "properties"
                | "patternProperties"
                | "additionalProperties"
                | "dependentSchemas"
                | "oneOf"
                | "anyOf"
                | "allOf"
                | "not"
                | "if"
                | "then"
                | "else"
                | "items"
                | "prefixItems"
                | "contains"
                | "propertyNames"
                | "unevaluatedProperties"
                | "unevaluatedItems"
        )
    })
}

fn count_refs(node: &Value, counts: &mut BTreeMap<String, usize>) {
    match node {
        Value::Object(map) => {
            if let Some(def_name) = map
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|r| r.strip_prefix("#/$defs/"))
            {
                *counts.entry(def_name.to_owned()).or_insert(0) += 1;
            }
            for (key, value) in map {
                if key != "$defs" {
                    count_refs(value, counts);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                count_refs(item, counts);
            }
        }
        _ => {}
    }
}

fn replace_inlineable_refs(node: &mut Value, inlineable: &BTreeMap<String, Map<String, Value>>) {
    match node {
        Value::Object(map) => {
            if let Some(def_name) = map
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|r| r.strip_prefix("#/$defs/"))
                .map(str::to_owned)
                && let Some(def_obj) = inlineable.get(&def_name)
                && def_obj.keys().all(|k| k == "$ref" || !map.contains_key(k))
            {
                map.remove("$ref");
                for (k, v) in def_obj {
                    map.insert(k.clone(), v.clone());
                }
            }
            for (key, value) in map.iter_mut() {
                if key != "$defs" {
                    replace_inlineable_refs(value, inlineable);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                replace_inlineable_refs(item, inlineable);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::{Map, Value, json};

    use super::{
        INTERNAL_EXTENSION_KEYS, RUST_NUMERIC_FORMATS, break_ref_cycles, compact_schema,
        input_schema_for,
    };
    use crate::catalog::Product;
    use crate::entries::operations_of;
    use crate::mcp_projection::is_mcp_eligible;
    use crate::page::LOCATOR_CLICK;

    fn assert_no_ref_cycles(
        op_name: &str,
        node: &Value,
        defs: &Map<String, Value>,
        path: &mut Vec<String>,
        active: &mut BTreeSet<String>,
    ) {
        match node {
            Value::Object(map) => {
                if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
                    assert_ne!(
                        reference, "#",
                        "operation `{op_name}` has root self-reference `$ref: \"#\"`"
                    );
                    if let Some(def_name) = reference.strip_prefix("#/$defs/") {
                        assert!(
                            !active.contains(def_name),
                            "operation `{op_name}` has recursive `$ref` cycle: {} -> {def_name}",
                            path.join(" -> ")
                        );
                        if let Some(target) = defs.get(def_name) {
                            active.insert(def_name.to_owned());
                            path.push(def_name.to_owned());
                            assert_no_ref_cycles(op_name, target, defs, path, active);
                            path.pop();
                            active.remove(def_name);
                        }
                    }
                }
                for (key, value) in map {
                    if key != "$defs" {
                        assert_no_ref_cycles(op_name, value, defs, path, active);
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    assert_no_ref_cycles(op_name, item, defs, path, active);
                }
            }
            _ => {}
        }
    }

    fn assert_no_internal_keywords(op_name: &str, node: &Value) {
        let Some(map) = node.as_object() else {
            return;
        };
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
        for map_key in ["properties", "patternProperties", "$defs"] {
            if let Some(Value::Object(entries)) = map.get(map_key) {
                for sub in entries.values() {
                    assert_no_internal_keywords(op_name, sub);
                }
            }
        }
        for sub_key in ["items", "additionalProperties", "not", "propertyNames"] {
            if let Some(sub) = map.get(sub_key) {
                assert_no_internal_keywords(op_name, sub);
            }
        }
        for arr_key in ["oneOf", "anyOf", "allOf", "prefixItems"] {
            if let Some(Value::Array(items)) = map.get(arr_key) {
                for sub in items {
                    assert_no_internal_keywords(op_name, sub);
                }
            }
        }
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
                assert_no_ref_cycles(
                    op.name,
                    &Value::Object(schema),
                    &defs,
                    &mut path,
                    &mut active,
                );
                for (def_name, def_schema) in &defs {
                    active.insert(def_name.clone());
                    path.push(def_name.clone());
                    assert_no_ref_cycles(op.name, def_schema, &defs, &mut path, &mut active);
                    path.pop();
                    active.remove(def_name);
                }
            }
        }
    }

    #[test]
    fn all_mcp_input_schemas_are_pruned_and_free_of_internal_extensions() {
        for product in [Product::Collie, Product::Foxhound] {
            for op in operations_of(product).filter(|op| is_mcp_eligible(op)) {
                let schema = input_schema_for(op);
                let value = Value::Object(schema.clone());
                assert_no_internal_keywords(op.name, &value);
                assert!(
                    !schema.contains_key("description"),
                    "operation `{}` root inputSchema should not duplicate Tool.description",
                    op.name
                );

                if let Some(Value::Object(defs)) = schema.get("$defs") {
                    let mut worklist = Vec::new();
                    for (key, val) in &schema {
                        if key != "$defs" {
                            super::collect_refs(val, &mut worklist);
                        }
                    }
                    let mut reachable = BTreeSet::new();
                    while let Some(name) = worklist.pop() {
                        if reachable.insert(name.clone())
                            && let Some(target) = defs.get(&name)
                        {
                            super::collect_refs(target, &mut worklist);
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
        assert!(defs.contains_key("Locator"));
        assert!(defs.contains_key("LocatorStep"));
        assert!(defs.contains_key("LocatorQuery"));
        assert!(defs.contains_key("LocatorBy"));
        assert!(
            !defs.contains_key("ClickParams"),
            "resolved root params struct must not remain as an orphan in $defs"
        );
        assert_eq!(
            defs["Locator"]["properties"]["steps"]["items"]["$ref"],
            Value::String("#/$defs/LocatorStep".to_owned())
        );
        assert_eq!(
            defs["LocatorQuery"]["properties"]["steps"]["items"],
            json!({ "type": "object" })
        );
        // LocatorBy collapses the 5 identical text/label/placeholder/alt_text/title branches
        // into one branch (7 -> 3) and collapses AriaRole's 84-branch oneOf into enum.
        let locator_by_branches = defs["LocatorBy"]["oneOf"]
            .as_array()
            .expect("LocatorBy.oneOf");
        assert_eq!(locator_by_branches.len(), 3);
        assert!(
            locator_by_branches[0]["properties"]["role"]["enum"]
                .as_array()
                .is_some_and(|roles| roles.len() > 50),
            "AriaRole must compact into a string enum"
        );
        // LocatorStep collapses first/last and and/or/locator (7 -> 4).
        let step_branches = defs["LocatorStep"]["oneOf"]
            .as_array()
            .expect("LocatorStep.oneOf");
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
            &Value::Object(schema),
            &defs,
            &mut path,
            &mut active,
        );
        assert_eq!(
            defs["MicrodataValue"]["anyOf"],
            json!([{ "type": "string" }, { "type": "object" }])
        );
    }

    fn uncompacted_input_schema_for(operation: &crate::catalog::Operation) -> Map<String, Value> {
        let mut generator = schemars::generate::SchemaSettings::draft2020_12().into_generator();
        let root_schema = (operation.params)(&mut generator);
        let defs = generator.definitions().clone();
        let mut object = super::resolve_root_object(root_schema.to_value(), &defs);

        if !defs.is_empty() && !object.contains_key("$defs") {
            object.insert("$defs".to_owned(), Value::Object(defs));
        }

        for &(op_name, param) in super::OMITTED_GRANTING_PARAMS
            .iter()
            .chain(super::OMITTED_HANDLER_PARAMS.iter())
        {
            if operation.name == op_name {
                super::strip_property(&mut object, param);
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

    fn assert_all_refs_local_and_resolved(op_name: &str, node: &Value, defs: &Map<String, Value>) {
        match node {
            Value::Object(map) => {
                if let Some(reference) = map.get("$ref") {
                    let ref_str = reference.as_str().unwrap_or_else(|| {
                        panic!("operation `{op_name}` has non-string `$ref`: {reference}")
                    });
                    let def_name = ref_str.strip_prefix("#/$defs/").unwrap_or_else(|| {
                        panic!(
                            "operation `{op_name}` has non-local or cross-tool `$ref`: `{ref_str}`"
                        )
                    });
                    assert!(
                        defs.contains_key(def_name),
                        "operation `{op_name}` has dangling `$ref`: `{ref_str}`"
                    );
                }
                for (key, value) in map {
                    if key != "$defs" {
                        assert_all_refs_local_and_resolved(op_name, value, defs);
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    assert_all_refs_local_and_resolved(op_name, item, defs);
                }
            }
            _ => {}
        }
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
                let value = Value::Object(schema);

                assert_all_refs_local_and_resolved(op.name, &value, &defs);
                for def_schema in defs.values() {
                    assert_all_refs_local_and_resolved(op.name, def_schema, &defs);
                }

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
                let uncompacted = uncompacted_input_schema_for(op);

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

    #[test]
    fn compacted_locator_schema_validates_identically_to_uncompacted() {
        let compacted =
            jsonschema::draft202012::new(&Value::Object(input_schema_for(&LOCATOR_CLICK)))
                .expect("compacted locator_click");
        let uncompacted = jsonschema::draft202012::new(&Value::Object(
            uncompacted_input_schema_for(&LOCATOR_CLICK),
        ))
        .expect("uncompacted locator_click");

        for payload in valid_locator_click_payloads() {
            assert!(
                uncompacted.is_valid(&payload),
                "unexpected uncompacted rejection on {payload}"
            );
            assert!(
                compacted.is_valid(&payload),
                "compacted schema rejected valid payload {payload}"
            );
        }
        for payload in invalid_locator_click_payloads() {
            assert!(
                !uncompacted.is_valid(&payload),
                "unexpected uncompacted acceptance on {payload}"
            );
            assert!(
                !compacted.is_valid(&payload),
                "compacted schema accepted invalid payload {payload}"
            );
        }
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
}
