//! Lossless Draft 2020-12 union hoisting for MCP `inputSchema`s.
//!
//! Hoists shared `"type": "object"`, shared `"required"` keys, shared
//! `"additionalProperties": false` (into Draft 2020-12
//! `"unevaluatedProperties": false` on mutually exclusive object unions), and
//! byte-identical shared `"properties"` out of `oneOf`/`anyOf` branches onto
//! their enclosing schema object whenever doing so is strictly lossless and
//! byte-shrinking.

use std::collections::BTreeSet;

use serde_json::{Map, Value};

use super::nullable::{
    NON_INTERACTING_ONE_OF_SIBLINGS, SINGLE_USE_DEF_FORBIDDEN_KEYWORDS, is_annotation_only_key,
};
use super::schema::walk_subschemas;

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
