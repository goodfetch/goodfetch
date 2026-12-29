//! Lossless Draft 2020-12 union and nullable compaction for MCP
//! `inputSchema`s.
//!
//! Collapses `"anyOf": [T, {"type": "null"}]` into `"type": [T, "null"]` when
//! `T` carries only type-scoped validation keywords (plus optional `"enum"` or
//! `"const"`, folding into `"enum": [..., null]`), appends `{"type": "null"}`
//! to `oneOf` branches that exclude `null` (both inline and for `$defs` used
//! exclusively in nullable `anyOf` positions), flattens pure nested `anyOf`
//! unions, folds single-element `enum`s and nested nullable `const`s, and
//! widens mixed-nullable object `$defs` when doing so strictly shrinks bytes.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

use super::hoist::object_branches_have_disjoint_required_discriminator;
use super::schema::{
    decode_defs_ref, resource_allows_def_rewrites, walk_resource_subschemas,
    walk_resource_subschemas_mut, walk_subschemas,
};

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

/// Draft 2020-12 keywords that are either annotations or type-scoped validation
/// keywords (ignored when the instance is `null`), allowing
/// `anyOf: [T, {"type": "null"}]` to collapse into `"type": [T, "null"]`.
const NULL_SAFE_BRANCH_KEYWORDS: &[&str] = &[
    "type",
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
    "contentSchema",
    "items",
    "prefixItems",
    "contains",
    "minContains",
    "maxContains",
    "maxItems",
    "minItems",
    "uniqueItems",
    "unevaluatedItems",
    "properties",
    "patternProperties",
    "additionalProperties",
    "propertyNames",
    "dependentRequired",
    "dependentSchemas",
    "required",
    "maxProperties",
    "minProperties",
    "unevaluatedProperties",
    "title",
    "description",
    "default",
    "deprecated",
    "readOnly",
    "writeOnly",
    "examples",
    "$comment",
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

fn is_pure_null_branch(obj: &Map<String, Value>) -> bool {
    obj.get("type").and_then(Value::as_str) == Some("null")
        && obj.keys().all(|k| k == "type" || is_annotation_only_key(k))
}

fn is_pure_ref_branch(obj: &Map<String, Value>) -> Option<(String, String)> {
    let raw = obj.get("$ref").and_then(Value::as_str)?;
    let def_name = decode_defs_ref(raw)?;
    if obj.keys().all(|k| k == "$ref" || is_annotation_only_key(k)) {
        Some((def_name, raw.to_owned()))
    } else {
        None
    }
}

fn branch_excludes_null(branch: &Value) -> bool {
    let Some(obj) = branch.as_object() else {
        return false;
    };
    match obj.get("type") {
        Some(Value::String(ty)) => ty != "null",
        Some(Value::Array(types)) => {
            !types.is_empty()
                && types
                    .iter()
                    .all(|t| t.as_str().is_some_and(|s| s != "null"))
        }
        _ => false,
    }
}

fn is_nullable_collapsible_one_of(obj: &Map<String, Value>) -> bool {
    let Some(Value::Array(branches)) = obj.get("oneOf") else {
        return false;
    };
    !branches.is_empty()
        && obj
            .keys()
            .all(|k| k == "oneOf" || is_annotation_only_key(k))
        && branches.iter().all(branch_excludes_null)
}

fn is_nullable_collapsible_branch(obj: &Map<String, Value>) -> bool {
    if is_nullable_collapsible_one_of(obj) {
        return true;
    }
    let has_valid_type = match obj.get("type") {
        Some(Value::String(_)) => true,
        Some(Value::Array(types)) => {
            !types.is_empty() && types.iter().all(|t| t.as_str().is_some())
        }
        None => false,
        Some(_) => return false,
    };
    let has_const = obj.contains_key("const");
    let has_enum = obj.contains_key("enum");
    if has_const && has_enum {
        return false;
    }
    if !has_valid_type && !has_const {
        return false;
    }
    obj.keys().all(|k| {
        NULL_SAFE_BRANCH_KEYWORDS.contains(&k.as_str())
            || (k == "enum" && obj.get("enum").is_some_and(Value::is_array))
            || k == "const"
    })
}

fn make_nullable_in_place(target: &mut Map<String, Value>) {
    if is_nullable_collapsible_one_of(target) {
        if let Some(Value::Array(branches)) = target.get_mut("oneOf") {
            let mut null_branch = Map::new();
            null_branch.insert("type".to_owned(), Value::String("null".to_owned()));
            branches.push(Value::Object(null_branch));
        }
        return;
    }
    match target.get_mut("type") {
        Some(Value::String(ty)) => {
            if ty != "null" {
                let original = std::mem::take(ty);
                target.insert(
                    "type".to_owned(),
                    Value::Array(vec![
                        Value::String(original),
                        Value::String("null".to_owned()),
                    ]),
                );
            }
        }
        Some(Value::Array(types)) if !types.iter().any(|t| t.as_str() == Some("null")) => {
            types.push(Value::String("null".to_owned()));
        }
        _ => {}
    }

    if let Some(const_val) = target.remove("const") {
        let mut variants = vec![const_val];
        if variants[0] != Value::Null {
            variants.push(Value::Null);
        }
        target.insert("enum".to_owned(), Value::Array(variants));
    } else if let Some(Value::Array(variants)) = target.get_mut("enum")
        && !variants.contains(&Value::Null)
    {
        variants.push(Value::Null);
    }
}

/// Collapses `"anyOf": [T, {"type": "null"}]` (in either order) into
/// `"type": [T, "null"]` when `T` carries only type-scoped validation keywords
/// (plus optional `"enum"` or `"const"`, folding into `"enum": [..., null]`),
/// or appends `{"type": "null"}` to null-excluding `oneOf` branches, provided
/// the parent has no interacting sibling keywords.
pub(super) fn collapse_nullable_any_of(map: &mut Map<String, Value>) {
    if !map
        .keys()
        .all(|k| k == "anyOf" || NON_INTERACTING_ONE_OF_SIBLINGS.contains(&k.as_str()))
    {
        return;
    }
    let Some(Value::Array(branches)) = map.get("anyOf") else {
        return;
    };
    if branches.len() != 2 {
        return;
    }
    let (Some(first), Some(second)) = (branches[0].as_object(), branches[1].as_object()) else {
        return;
    };
    let other_idx = if is_pure_null_branch(first) {
        1
    } else if is_pure_null_branch(second) {
        0
    } else {
        return;
    };
    let other = if other_idx == 0 { first } else { second };
    if !is_nullable_collapsible_branch(other) {
        return;
    }

    let Some(Value::Array(mut taken)) = map.remove("anyOf") else {
        return;
    };
    let Value::Object(mut target) = taken.swap_remove(other_idx) else {
        return;
    };
    make_nullable_in_place(&mut target);
    for (k, v) in target {
        map.entry(k).or_insert(v);
    }
}

/// Returns the referenced `$defs` name if `map` is a clean nullable `$ref`
/// union (`{"anyOf": [{"$ref": "#/$defs/Name"}, {"type": "null"}]}` with only
/// non-interacting annotation siblings).
fn nullable_ref_any_of_target(map: &Map<String, Value>) -> Option<(String, String)> {
    if !map
        .keys()
        .all(|k| k == "anyOf" || NON_INTERACTING_ONE_OF_SIBLINGS.contains(&k.as_str()))
    {
        return None;
    }
    let Value::Array(branches) = map.get("anyOf")? else {
        return None;
    };
    if branches.len() != 2 {
        return None;
    }
    let (first, second) = (branches[0].as_object()?, branches[1].as_object()?);
    if is_pure_null_branch(first) {
        is_pure_ref_branch(second)
    } else if is_pure_null_branch(second) {
        is_pure_ref_branch(first)
    } else {
        None
    }
}

#[derive(Default)]
struct NullableRefUsage {
    total_refs: usize,
    nullable_anyof_refs: usize,
}

/// Collapses `"anyOf": [{"$ref": "#/$defs/X"}, {"type": "null"}]` when `X` is
/// nullable-collapsible and referenced exclusively in nullable `anyOf` sites:
/// - single-use `X` is inlined directly in nullable form (saving both the
///   `$defs` entry and the `anyOf` wrapper),
/// - multi-use `X` (including null-excluding `oneOf` defs) is widened in place
///   in `$defs` and each `anyOf` site becomes `{"$ref": "#/$defs/X"}`.
pub(super) fn collapse_nullable_ref_any_of(schema: &mut Map<String, Value>) {
    if !resource_allows_def_rewrites(schema) {
        return;
    }
    for _ in 0..8 {
        if !collapse_nullable_ref_any_of_once(schema) {
            break;
        }
    }
}

fn collapse_nullable_ref_any_of_once(schema: &mut Map<String, Value>) -> bool {
    let Some(Value::Object(defs)) = schema.get("$defs") else {
        return false;
    };

    let mut usages: BTreeMap<String, NullableRefUsage> = BTreeMap::new();
    walk_resource_subschemas(schema, true, &mut |sub| {
        if let Some(def_name) = sub
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(decode_defs_ref)
        {
            usages.entry(def_name).or_default().total_refs += 1;
        }
        if let Some((def_name, _)) = nullable_ref_any_of_target(sub) {
            usages.entry(def_name).or_default().nullable_anyof_refs += 1;
        }
    });

    let mut inline_defs: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    let mut widen_defs: BTreeSet<String> = BTreeSet::new();

    for (name, usage) in &usages {
        if usage.total_refs == 0 || usage.total_refs != usage.nullable_anyof_refs {
            continue;
        }
        let Some(def_obj) = defs.get(name).and_then(Value::as_object) else {
            continue;
        };
        if !is_nullable_collapsible_branch(def_obj) {
            continue;
        }
        if usage.total_refs == 1 && !def_has_forbidden_single_use_keyword(def_obj) {
            let mut inlined = def_obj.clone();
            make_nullable_in_place(&mut inlined);
            inline_defs.insert(name.clone(), inlined);
        } else {
            widen_defs.insert(name.clone());
        }
    }

    if inline_defs.is_empty() && widen_defs.is_empty() {
        return false;
    }

    if let Some(Value::Object(defs_mut)) = schema.get_mut("$defs") {
        for name in &widen_defs {
            if let Some(def_obj) = defs_mut.get_mut(name).and_then(Value::as_object_mut) {
                make_nullable_in_place(def_obj);
            }
        }
    }

    walk_resource_subschemas_mut(schema, true, &mut |sub| {
        let Some((def_name, raw_ref)) = nullable_ref_any_of_target(sub) else {
            return;
        };
        if let Some(inlined) = inline_defs.get(&def_name) {
            sub.remove("anyOf");
            for (k, v) in inlined {
                sub.entry(k.clone()).or_insert_with(|| v.clone());
            }
        } else if widen_defs.contains(&def_name) {
            sub.remove("anyOf");
            sub.insert("$ref".to_owned(), Value::String(raw_ref));
        }
    });

    true
}

/// Flattens pure nested `"anyOf": [{"anyOf": [...]}, ...]` branches into the
/// enclosing `"anyOf"` array without dropping sibling assertions or
/// annotations.
pub(super) fn flatten_nested_any_of(map: &mut Map<String, Value>) {
    let Some(Value::Array(branches)) = map.get_mut("anyOf") else {
        return;
    };
    let mut changed = true;
    while changed {
        changed = false;
        let mut flat = Vec::with_capacity(branches.len());
        for branch in std::mem::take(branches) {
            match branch {
                Value::Object(mut obj)
                    if obj.len() == 1
                        && obj
                            .get("anyOf")
                            .and_then(Value::as_array)
                            .is_some_and(|inner| !inner.is_empty()) =>
                {
                    if let Some(Value::Array(inner)) = obj.remove("anyOf") {
                        flat.extend(inner);
                        changed = true;
                    }
                }
                other => flat.push(other),
            }
        }
        *branches = flat;
    }
}

/// Object-scoped Draft 2020-12 keywords that vacuously succeed on `null`, so a
/// branch carrying only these (plus annotations) accepts `null` under `anyOf`.
const OBJECT_SCOPED_KEYWORDS: &[&str] = &[
    "type",
    "properties",
    "required",
    "additionalProperties",
    "minProperties",
    "maxProperties",
    "patternProperties",
    "propertyNames",
    "dependentRequired",
    "dependentSchemas",
];

/// Collapses a single-element `"enum": [v]` into `"const": v` when `"const"`
/// is not already present (Draft 2020-12 §6.1.3).
pub(super) fn collapse_single_element_enum(map: &mut Map<String, Value>) {
    if map.contains_key("const") {
        return;
    }
    let is_single = map
        .get("enum")
        .and_then(Value::as_array)
        .is_some_and(|items| items.len() == 1);
    if is_single
        && let Some(Value::Array(mut items)) = map.remove("enum")
        && let Some(only) = items.pop()
    {
        map.insert("const".to_owned(), only);
    }
}

/// Folds a bare `{"const": v}` (non-null, non-string) and a bare
/// `{"type": "null"}` inside a `>= 3`-branch `"anyOf"` into
/// `{"enum": [v, null]}`. Intended for non-root-property subschemas so
/// top-level adapter nullability checks continue to observe explicit null
/// branches.
pub(super) fn fold_null_const_in_multi_any_of(map: &mut Map<String, Value>) {
    let Some(Value::Array(branches)) = map.get_mut("anyOf") else {
        return;
    };
    if branches.len() < 3 {
        return;
    }
    let mut null_idx = None;
    let mut null_count = 0usize;
    let mut const_idx = None;
    for (idx, branch) in branches.iter().enumerate() {
        let Some(obj) = branch.as_object() else {
            continue;
        };
        if obj.len() == 1 && obj.get("type").and_then(Value::as_str) == Some("null") {
            null_count += 1;
            null_idx = Some(idx);
        } else if const_idx.is_none()
            && obj.len() == 1
            && obj
                .get("const")
                .is_some_and(|v| !v.is_null() && !v.is_string())
        {
            const_idx = Some(idx);
        }
    }
    if null_count != 1 {
        return;
    }
    let (Some(ni), Some(ci)) = (null_idx, const_idx) else {
        return;
    };
    if let Some(Value::Object(const_obj)) = branches.get_mut(ci)
        && let Some(val) = const_obj.remove("const")
    {
        const_obj.insert("enum".to_owned(), Value::Array(vec![val, Value::Null]));
        branches.remove(ni);
    }
}

/// Collapses a nullable `oneOf` whose branches are `>= 2` mutually exclusive
/// pure-object schemas (disjoint via a shared required string `const`/`enum`
/// discriminator, with only object-scoped keywords) plus one bare
/// `{"type": "null"}` branch into `"type": ["object", "null"]` with `"anyOf"`
/// over the object branches without repeated `"type": "object"`.
///
/// Soundness: non-object/non-null instances are rejected by `"type"`; `null`
/// passes `"type"` and vacuously satisfies every object-scoped branch in
/// `"anyOf"`; any object matches at most one branch due to the disjoint
/// required discriminator, so `"anyOf"` (`>= 1`) equals `"oneOf"` (`== 1`).
pub(super) fn collapse_nullable_tagged_object_one_of(map: &mut Map<String, Value>) {
    if !map
        .keys()
        .all(|k| k == "oneOf" || NON_INTERACTING_ONE_OF_SIBLINGS.contains(&k.as_str()))
    {
        return;
    }
    let Some(Value::Array(branches)) = map.get("oneOf") else {
        return;
    };
    if branches.len() < 3 {
        return;
    }

    let mut null_count = 0usize;
    let mut object_branches: Vec<&Map<String, Value>> = Vec::with_capacity(branches.len());
    for branch in branches {
        let Some(obj) = branch.as_object() else {
            return;
        };
        if obj.len() == 1 && obj.get("type").and_then(Value::as_str) == Some("null") {
            null_count += 1;
            continue;
        }
        if obj.get("type").and_then(Value::as_str) != Some("object")
            || !obj
                .keys()
                .all(|k| OBJECT_SCOPED_KEYWORDS.contains(&k.as_str()) || is_annotation_only_key(k))
            || !obj
                .keys()
                .any(|k| k != "type" && !is_annotation_only_key(k))
        {
            return;
        }
        object_branches.push(obj);
    }

    if null_count != 1 || object_branches.len() < 2 {
        return;
    }
    if !object_branches_have_disjoint_required_discriminator(&object_branches) {
        return;
    }

    let Some(Value::Array(taken)) = map.remove("oneOf") else {
        return;
    };
    let mut compact_branches = Vec::with_capacity(taken.len().saturating_sub(1));
    for branch in taken {
        if let Value::Object(mut obj) = branch {
            if obj.len() == 1 && obj.get("type").and_then(Value::as_str) == Some("null") {
                continue;
            }
            obj.remove("type");
            compact_branches.push(Value::Object(obj));
        }
    }
    map.insert(
        "type".to_owned(),
        Value::Array(vec![
            Value::String("object".to_owned()),
            Value::String("null".to_owned()),
        ]),
    );
    map.insert("anyOf".to_owned(), Value::Array(compact_branches));
}

fn is_bare_nullable_ref_wrapper(def_obj: &Map<String, Value>) -> Option<(String, String)> {
    if def_obj.len() != 1 {
        return None;
    }
    let Value::Array(branches) = def_obj.get("anyOf")? else {
        return None;
    };
    if branches.len() != 2 {
        return None;
    }
    let (first, second) = (branches[0].as_object()?, branches[1].as_object()?);
    if is_pure_null_branch(first) {
        is_pure_ref_branch(second)
    } else if is_pure_null_branch(second) {
        is_pure_ref_branch(first)
    } else {
        None
    }
}

/// Widens a pure `"type": "object"` `$defs` entry to `"type": ["object", "null"]`
/// and eliminates its factored nullable `anyOf` wrapper `$def` when adding
/// `"type": "object"` at each direct non-nullable `$ref` site strictly shrinks
/// serialized JSON bytes (Draft 2020-12 §8.2.3.1 sibling `$ref` evaluation).
pub(super) fn widen_mixed_nullable_object_defs(schema: &mut Map<String, Value>) {
    if !resource_allows_def_rewrites(schema) {
        return;
    }
    let pairs: Vec<(String, String, String)> = {
        let Some(Value::Object(defs)) = schema.get("$defs") else {
            return;
        };
        let mut found = Vec::new();
        for (wrapper_name, wrapper_val) in defs {
            let Some(wrapper_obj) = wrapper_val.as_object() else {
                continue;
            };
            let Some((target_name, target_raw_ref)) = is_bare_nullable_ref_wrapper(wrapper_obj)
            else {
                continue;
            };
            if target_name == *wrapper_name {
                continue;
            }
            let Some(target_obj) = defs.get(&target_name).and_then(Value::as_object) else {
                continue;
            };
            if target_obj.get("type").and_then(Value::as_str) == Some("object")
                && !target_obj.contains_key("const")
                && !target_obj.contains_key("enum")
                && is_nullable_collapsible_branch(target_obj)
                && !def_has_forbidden_single_use_keyword(target_obj)
            {
                found.push((wrapper_name.clone(), target_name, target_raw_ref));
            }
        }
        found
    };

    for (wrapper_name, target_name, target_raw_ref) in pairs {
        let mut all_direct_sites_accept_type = true;
        walk_resource_subschemas(schema, true, &mut |sub| {
            if sub
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(decode_defs_ref)
                .as_deref()
                == Some(target_name.as_str())
                && sub.contains_key("type")
            {
                all_direct_sites_accept_type = false;
            }
        });
        if !all_direct_sites_accept_type {
            continue;
        }

        let before_bytes = serde_json::to_vec(schema).map_or(usize::MAX, |v| v.len());
        let mut candidate = schema.clone();
        if let Some(Value::Object(defs)) = candidate.get_mut("$defs") {
            if !defs.contains_key(&wrapper_name) || !defs.contains_key(&target_name) {
                continue;
            }
            defs.remove(&wrapper_name);
            if let Some(target_obj) = defs.get_mut(&target_name).and_then(Value::as_object_mut) {
                make_nullable_in_place(target_obj);
            }
        }

        walk_resource_subschemas_mut(&mut candidate, true, &mut |sub| {
            let decoded = sub
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(decode_defs_ref);
            if decoded.as_deref() == Some(target_name.as_str()) {
                sub.insert("type".to_owned(), Value::String("object".to_owned()));
            } else if decoded.as_deref() == Some(wrapper_name.as_str()) {
                sub.insert("$ref".to_owned(), Value::String(target_raw_ref.clone()));
            }
        });

        let after_bytes = serde_json::to_vec(&candidate).map_or(usize::MAX, |v| v.len());
        if after_bytes < before_bytes {
            *schema = candidate;
        }
    }
}
