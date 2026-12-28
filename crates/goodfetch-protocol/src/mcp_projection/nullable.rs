//! Lossless Draft 2020-12 union and nullable compaction for MCP
//! `inputSchema`s.
//!
//! Collapses `"anyOf": [T, {"type": "null"}]` into `"type": [T, "null"]` when
//! `T` carries only type-scoped validation keywords (plus optional `"enum"` or
//! `"const"`, folding into `"enum": [..., null]`), appends `{"type": "null"}`
//! to `oneOf` branches that exclude `null` (both inline and for `$defs` used
//! exclusively in nullable `anyOf` positions), flattens pure nested `anyOf`
//! unions, and hoists a shared `"type": "object"` out of pure-object `oneOf` /
//! `anyOf` unions.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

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
const SINGLE_USE_DEF_FORBIDDEN_KEYWORDS: &[&str] = &[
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

/// Hoists a shared `"type": "object"` out of pure-object `oneOf` / `anyOf`
/// unions (`>= 2` branches) onto the enclosing schema object when every branch
/// stays constrained by at least one non-annotation keyword and carries no
/// resource, anchor, dynamic-scope, `const`, or `enum` keyword.
pub(super) fn hoist_common_object_type(map: &mut Map<String, Value>) {
    if map
        .get("type")
        .is_some_and(|ty| ty.as_str() != Some("object"))
    {
        return;
    }
    let mut hoisted = false;
    for key in ["oneOf", "anyOf"] {
        let Some(Value::Array(branches)) = map.get_mut(key) else {
            continue;
        };
        if branches.len() < 2 {
            continue;
        }
        let all_hoistable_objects = branches.iter().all(|branch| {
            let Some(obj) = branch.as_object() else {
                return false;
            };
            obj.get("type").and_then(Value::as_str) == Some("object")
                && !SINGLE_USE_DEF_FORBIDDEN_KEYWORDS
                    .iter()
                    .any(|&forbidden| obj.contains_key(forbidden))
                && !obj.contains_key("const")
                && !obj.contains_key("enum")
                && obj
                    .keys()
                    .any(|k| k != "type" && !is_annotation_only_key(k))
        });
        if all_hoistable_objects {
            for branch in branches.iter_mut() {
                if let Some(obj) = branch.as_object_mut() {
                    obj.remove("type");
                }
            }
            hoisted = true;
        }
    }
    if hoisted {
        map.entry("type".to_owned())
            .or_insert_with(|| Value::String("object".to_owned()));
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

/// Branch keywords whose evaluated property set is strictly determined by
/// `properties` alone (no pattern/dynamic/subschema evaluation), making
/// hoisting `additionalProperties: false` to enclosing
/// `unevaluatedProperties: false` strictly equivalent when branches are
/// mutually exclusive.
const HOISTABLE_CLOSED_BRANCH_KEYWORDS: &[&str] = &[
    "properties",
    "required",
    "additionalProperties",
    "minProperties",
    "maxProperties",
    "dependentRequired",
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

fn object_branches_have_disjoint_required_discriminator(branches: &[&Map<String, Value>]) -> bool {
    object_branches_have_disjoint_required_discriminator_with_parent(&BTreeSet::new(), branches)
}

fn object_branches_have_disjoint_required_discriminator_with_parent(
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

/// Returns `true` when every pair of distinct branches `(i, j)` satisfies
/// `required(i) \ properties(j) != empty`, guaranteeing that no object valid
/// under `B_j` with `additionalProperties: false` can satisfy `B_i` even after
/// `additionalProperties: false` is lifted to enclosing
/// `unevaluatedProperties: false`.
fn object_branches_have_mutual_key_exclusion(
    parent_required: &BTreeSet<&str>,
    branches: &[&Map<String, Value>],
) -> bool {
    let mut reqs: Vec<BTreeSet<&str>> = Vec::with_capacity(branches.len());
    let mut prop_sets: Vec<BTreeSet<&str>> = Vec::with_capacity(branches.len());

    for branch in branches {
        let mut req = parent_required.clone();
        if let Some(items) = branch.get("required").and_then(Value::as_array) {
            for item in items {
                let Some(name) = item.as_str() else {
                    return false;
                };
                req.insert(name);
            }
        }
        if req.is_empty() {
            return false;
        }
        let props: BTreeSet<&str> = branch
            .get("properties")
            .and_then(Value::as_object)
            .map(|p| p.keys().map(String::as_str).collect())
            .unwrap_or_default();
        reqs.push(req);
        prop_sets.push(props);
    }

    for (i, req_i) in reqs.iter().enumerate() {
        for (j, props_j) in prop_sets.iter().enumerate() {
            if i != j && req_i.is_subset(props_j) {
                return false;
            }
        }
    }
    true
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

fn is_object_or_nullable_object_type(ty: Option<&Value>) -> bool {
    match ty {
        Some(Value::String(s)) => s == "object",
        Some(Value::Array(items)) => {
            items.len() == 2
                && items.iter().any(|v| v.as_str() == Some("object"))
                && items.iter().any(|v| v.as_str() == Some("null"))
        }
        _ => false,
    }
}

fn string_set_from_array(items: &[Value]) -> Option<BTreeSet<String>> {
    let mut set = BTreeSet::new();
    for item in items {
        set.insert(item.as_str()?.to_owned());
    }
    Some(set)
}

fn common_required_keys(branches: &[Value]) -> Option<BTreeSet<String>> {
    if branches.len() < 2 {
        return None;
    }
    let mut common: Option<BTreeSet<String>> = None;
    for branch in branches {
        let obj = branch.as_object()?;
        if SINGLE_USE_DEF_FORBIDDEN_KEYWORDS
            .iter()
            .any(|&forbidden| obj.contains_key(forbidden))
        {
            return None;
        }
        let req_set = string_set_from_array(obj.get("required")?.as_array()?)?;
        if req_set.is_empty() {
            return None;
        }
        common = Some(match common {
            None => req_set,
            Some(prev) => prev.intersection(&req_set).cloned().collect(),
        });
    }
    common.filter(|set| !set.is_empty())
}

/// Hoists `required` keys shared by every branch of a `type: "object"` or
/// `type: ["object", "null"]` `oneOf`/`anyOf` union onto the enclosing schema
/// whenever doing so strictly shrinks serialized JSON bytes and keeps every
/// branch constrained by at least one non-annotation keyword.
pub(super) fn hoist_common_required(map: &mut Map<String, Value>) {
    if !is_object_or_nullable_object_type(map.get("type"))
        || SINGLE_USE_DEF_FORBIDDEN_KEYWORDS
            .iter()
            .any(|&forbidden| map.contains_key(forbidden))
    {
        return;
    }
    for key in ["oneOf", "anyOf"] {
        let Some(common) = map
            .get(key)
            .and_then(Value::as_array)
            .and_then(|branches| common_required_keys(branches))
        else {
            continue;
        };

        let before_bytes = serde_json::to_vec(map).map_or(usize::MAX, |v| v.len());
        let mut candidate = map.clone();
        let mut parent_req = match candidate.get("required") {
            Some(Value::Array(items)) => match string_set_from_array(items) {
                Some(set) => set,
                None => continue,
            },
            None => BTreeSet::new(),
            Some(_) => continue,
        };
        parent_req.extend(common.iter().cloned());
        candidate.insert(
            "required".to_owned(),
            Value::Array(parent_req.into_iter().map(Value::String).collect()),
        );

        let mut branches_stay_constrained = true;
        if let Some(Value::Array(cand_branches)) = candidate.get_mut(key) {
            for branch in cand_branches.iter_mut() {
                let Some(obj) = branch.as_object_mut() else {
                    branches_stay_constrained = false;
                    break;
                };
                if let Some(Value::Array(req)) = obj.get_mut("required") {
                    req.retain(|item| item.as_str().is_none_or(|name| !common.contains(name)));
                    if req.is_empty() {
                        obj.remove("required");
                    }
                }
                if !obj.keys().any(|k| !is_annotation_only_key(k)) {
                    branches_stay_constrained = false;
                    break;
                }
            }
        }
        if !branches_stay_constrained {
            continue;
        }
        let after_bytes = serde_json::to_vec(&candidate).map_or(usize::MAX, |v| v.len());
        if after_bytes < before_bytes {
            *map = candidate;
        }
    }
}

/// Hoists `"additionalProperties": false` shared by every branch of a mutually
/// exclusive object `oneOf`/`anyOf` union onto the enclosing schema as Draft
/// 2020-12 `"unevaluatedProperties": false`.
///
/// Soundness holds in two strictly checked cases:
/// 1. Disjoint required string `const`/`enum` discriminator (`type: "object"`
///    or `type: ["object", "null"]`, `oneOf` or `anyOf`): at most one branch
///    can ever match an object, so `unevaluatedProperties: false` sees solely
///    the winning branch's `properties` (and vacuously passes on `null`).
/// 2. Mutual key exclusion (`type: "object"` only, `required(i) ⊈ properties(j)`
///    for all `i != j`): an `anyOf` is promoted to `oneOf` so instances carrying
///    keys from multiple branches fail `oneOf` (2 matches) while single-branch
///    instances with extra keys fail `unevaluatedProperties: false`.
pub(super) fn hoist_common_additional_properties(map: &mut Map<String, Value>) {
    let is_pure_object = map.get("type").and_then(Value::as_str) == Some("object");
    let is_nullable_object = is_object_or_nullable_object_type(map.get("type")) && !is_pure_object;
    if !is_pure_object && !is_nullable_object {
        return;
    }
    let has_one_of = map.contains_key("oneOf");
    let has_any_of = map.contains_key("anyOf");
    if has_one_of == has_any_of {
        return;
    }
    let key = if has_one_of { "oneOf" } else { "anyOf" };
    if !map.keys().all(|k| {
        k == key
            || k == "type"
            || k == "required"
            || NON_INTERACTING_ONE_OF_SIBLINGS.contains(&k.as_str())
    }) {
        return;
    }

    let Some(Value::Array(branches)) = map.get(key) else {
        return;
    };
    if branches.len() < 2 {
        return;
    }

    let mut branch_maps = Vec::with_capacity(branches.len());
    for branch in branches {
        let Some(obj) = branch.as_object() else {
            return;
        };
        if obj.get("additionalProperties") != Some(&Value::Bool(false))
            || !obj.keys().all(|k| {
                HOISTABLE_CLOSED_BRANCH_KEYWORDS.contains(&k.as_str()) || is_annotation_only_key(k)
            })
            || !obj
                .keys()
                .any(|k| k != "additionalProperties" && !is_annotation_only_key(k))
        {
            return;
        }
        branch_maps.push(obj);
    }

    let mut parent_required = BTreeSet::new();
    if let Some(Value::Array(items)) = map.get("required") {
        for item in items {
            let Some(name) = item.as_str() else {
                return;
            };
            parent_required.insert(name);
        }
    }

    let promote_to_one_of = if object_branches_have_disjoint_required_discriminator_with_parent(
        &parent_required,
        &branch_maps,
    ) {
        false
    } else if is_pure_object
        && object_branches_have_mutual_key_exclusion(&parent_required, &branch_maps)
    {
        key == "anyOf"
    } else {
        return;
    };

    let Some(Value::Array(mut taken)) = map.remove(key) else {
        return;
    };
    for branch in &mut taken {
        if let Some(obj) = branch.as_object_mut() {
            obj.remove("additionalProperties");
        }
    }
    let target_key = if promote_to_one_of { "oneOf" } else { key };
    map.insert(target_key.to_owned(), Value::Array(taken));
    map.insert("unevaluatedProperties".to_owned(), Value::Bool(false));
}

fn subschema_has_unsafe_hoist_keyword(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    let mut unsafe_kw = false;
    walk_subschemas(obj, true, &mut |sub| {
        if SINGLE_USE_DEF_FORBIDDEN_KEYWORDS
            .iter()
            .any(|&forbidden| sub.contains_key(forbidden))
            || sub.contains_key("unevaluatedProperties")
            || sub.contains_key("unevaluatedItems")
        {
            unsafe_kw = true;
        }
    });
    unsafe_kw
}

fn collect_common_union_properties(
    map: &Map<String, Value>,
    branches: &[Value],
) -> Vec<(String, Value)> {
    if branches.len() < 2 {
        return Vec::new();
    }
    let mut branch_props: Vec<&Map<String, Value>> = Vec::with_capacity(branches.len());
    for branch in branches {
        let Some(obj) = branch.as_object() else {
            return Vec::new();
        };
        if obj.contains_key("additionalProperties")
            || obj.contains_key("unevaluatedProperties")
            || SINGLE_USE_DEF_FORBIDDEN_KEYWORDS
                .iter()
                .any(|&forbidden| obj.contains_key(forbidden))
        {
            return Vec::new();
        }
        let Some(props) = obj.get("properties").and_then(Value::as_object) else {
            return Vec::new();
        };
        branch_props.push(props);
    }
    let existing_parent_props = map.get("properties").and_then(Value::as_object);
    let mut common_keys: BTreeSet<&str> = branch_props[0].keys().map(String::as_str).collect();
    for props in &branch_props[1..] {
        let keys: BTreeSet<&str> = props.keys().map(String::as_str).collect();
        common_keys = common_keys.intersection(&keys).copied().collect();
    }
    let mut found = Vec::new();
    for prop_name in common_keys {
        if existing_parent_props.is_some_and(|p| p.contains_key(prop_name)) {
            continue;
        }
        let first_val = &branch_props[0][prop_name];
        if subschema_has_unsafe_hoist_keyword(first_val) {
            continue;
        }
        if branch_props[1..]
            .iter()
            .all(|props| props.get(prop_name) == Some(first_val))
        {
            found.push((prop_name.to_owned(), first_val.clone()));
        }
    }
    found
}

/// Hoists property schemas that are byte-for-byte identical across every branch
/// of a `type: "object"` / `type: ["object", "null"]` `oneOf`/`anyOf` union
/// onto the enclosing schema's `properties` whenever no branch carries
/// `additionalProperties`/`unevaluatedProperties` and doing so strictly shrinks
/// serialized JSON bytes.
pub(super) fn hoist_common_properties(map: &mut Map<String, Value>) {
    if !is_object_or_nullable_object_type(map.get("type"))
        || map.contains_key("additionalProperties")
        || map.contains_key("patternProperties")
        || SINGLE_USE_DEF_FORBIDDEN_KEYWORDS
            .iter()
            .any(|&forbidden| map.contains_key(forbidden))
    {
        return;
    }
    for key in ["oneOf", "anyOf"] {
        let common_props = map
            .get(key)
            .and_then(Value::as_array)
            .map(|branches| collect_common_union_properties(map, branches))
            .unwrap_or_default();

        for (prop_name, prop_schema) in common_props {
            let before_bytes = serde_json::to_vec(map).map_or(usize::MAX, |v| v.len());
            let mut candidate = map.clone();
            let parent_props = match candidate.get_mut("properties") {
                Some(Value::Object(props)) => props,
                None => {
                    candidate.insert("properties".to_owned(), Value::Object(Map::new()));
                    let Some(Value::Object(props)) = candidate.get_mut("properties") else {
                        continue;
                    };
                    props
                }
                Some(_) => continue,
            };
            parent_props.insert(prop_name.clone(), prop_schema);

            let mut branches_stay_constrained = true;
            if let Some(Value::Array(cand_branches)) = candidate.get_mut(key) {
                for branch in cand_branches.iter_mut() {
                    let Some(obj) = branch.as_object_mut() else {
                        branches_stay_constrained = false;
                        break;
                    };
                    if let Some(Value::Object(props)) = obj.get_mut("properties") {
                        props.remove(&prop_name);
                        if props.is_empty() {
                            obj.remove("properties");
                        }
                    }
                    if !obj.keys().any(|k| !is_annotation_only_key(k)) {
                        branches_stay_constrained = false;
                        break;
                    }
                }
            }
            if !branches_stay_constrained {
                continue;
            }
            let after_bytes = serde_json::to_vec(&candidate).map_or(usize::MAX, |v| v.len());
            if after_bytes < before_bytes {
                *map = candidate;
            }
        }
    }
}

fn is_bare_nullable_ref_wrapper(def_obj: &Map<String, Value>) -> Option<String> {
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
    let target = if is_pure_null_branch(first) {
        is_pure_ref_branch(second)
    } else if is_pure_null_branch(second) {
        is_pure_ref_branch(first)
    } else {
        None
    }?;
    Some(target.0)
}

/// Widens a pure `"type": "object"` `$defs` entry to `"type": ["object", "null"]`
/// and eliminates its factored nullable `anyOf` wrapper `$def` when adding
/// `"type": "object"` at each direct non-nullable `$ref` site strictly shrinks
/// serialized JSON bytes (Draft 2020-12 §8.2.3.1 sibling `$ref` evaluation).
pub(super) fn widen_mixed_nullable_object_defs(schema: &mut Map<String, Value>) {
    if !resource_allows_def_rewrites(schema) {
        return;
    }
    let pairs: Vec<(String, String)> = {
        let Some(Value::Object(defs)) = schema.get("$defs") else {
            return;
        };
        let mut found = Vec::new();
        for (wrapper_name, wrapper_val) in defs {
            let Some(wrapper_obj) = wrapper_val.as_object() else {
                continue;
            };
            let Some(target_name) = is_bare_nullable_ref_wrapper(wrapper_obj) else {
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
                found.push((wrapper_name.clone(), target_name));
            }
        }
        found
    };

    for (wrapper_name, target_name) in pairs {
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

        let target_ref = format!("#/$defs/{target_name}");
        walk_resource_subschemas_mut(&mut candidate, true, &mut |sub| {
            let decoded = sub
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(decode_defs_ref);
            if decoded.as_deref() == Some(target_name.as_str()) {
                sub.insert("type".to_owned(), Value::String("object".to_owned()));
            } else if decoded.as_deref() == Some(wrapper_name.as_str()) {
                sub.insert("$ref".to_owned(), Value::String(target_ref.clone()));
            }
        });

        let after_bytes = serde_json::to_vec(&candidate).map_or(usize::MAX, |v| v.len());
        if after_bytes < before_bytes {
            *schema = candidate;
        }
    }
}
