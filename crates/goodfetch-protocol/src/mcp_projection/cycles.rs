//! Deterministic `$ref` cycle breaking for MCP tool `inputSchema`s.
//!
//! Replaces back-edge `$ref`s with `"type": "object"` (when the referenced
//! target is an object schema) or `{}` so strict LLM tool-schema validators and
//! adapters that eagerly inline `$defs` never enter infinite recursion.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde_json::{Map, Value};

use super::schema::{collect_refs, decode_defs_ref, visit_child_subschemas_mut};

/// Breaks any recursive `$ref` cycle inside an MCP tool's `inputSchema` so
/// strict LLM tool-schema validators and adapters that eagerly inline `$defs`
/// (such as `CrewAI`'s `mcpadapt`) never enter infinite recursion.
///
/// Uses a deterministic 3-color DFS (`active` / `visited`) starting from
/// cyclic `$defs` ordered by shallowest BFS depth from the root, followed by
/// remaining `$defs` and the root schema. Each back-edge `$ref` is replaced in
/// place with `"type": "object"` when the referenced target is an object
/// schema, or `{}` otherwise, while preserving sibling keywords and leaving
/// the full Rust protocol types intact.
pub(super) fn break_ref_cycles(schema: &mut Map<String, Value>) {
    let root_is_object = map_is_object_schema(schema);
    let mut defs = match schema.remove("$defs") {
        Some(Value::Object(map)) => map,
        Some(other) => {
            schema.insert("$defs".to_owned(), other);
            return;
        }
        None => Map::new(),
    };

    let depths = bfs_def_depths(schema, &defs);
    let mut active = BTreeMap::new();
    let mut visited = BTreeSet::new();
    // Visit cyclic `$defs` first, ordered by shallowest BFS depth from the root,
    // so every cycle breaks at its deepest back-edge (e.g. `LocatorQuery -> LocatorStep`
    // rather than `LocatorStep -> LocatorQuery`) regardless of alphabetical property
    // order on parent structs like `Locator` (`frames` before `steps`).
    let mut ordered: Vec<(usize, String)> = defs
        .keys()
        .map(|name| {
            (
                depths.get(name).copied().unwrap_or(usize::MAX),
                name.clone(),
            )
        })
        .collect();
    let in_cycle = cyclic_defs(&defs);
    ordered.sort_by_key(|(depth, name)| (!in_cycle.contains(name), *depth, name.clone()));

    for (_, name) in &ordered {
        visit_def(name, root_is_object, &mut defs, &mut active, &mut visited);
    }
    break_cycles_in_map(schema, root_is_object, &mut defs, &mut active, &mut visited);

    if !defs.is_empty() {
        schema.insert("$defs".to_owned(), Value::Object(defs));
    }
}

/// Computes the shortest `$ref` hop distance from `schema` to each `$defs` entry.
fn bfs_def_depths(
    schema: &Map<String, Value>,
    defs: &Map<String, Value>,
) -> BTreeMap<String, usize> {
    let mut depths = BTreeMap::new();
    let mut queue = VecDeque::new();
    let mut root_refs = Vec::new();
    collect_refs(schema, &mut root_refs);
    for name in root_refs {
        if defs.contains_key(&name) && !depths.contains_key(&name) {
            depths.insert(name.clone(), 1);
            queue.push_back((name, 1));
        }
    }
    while let Some((name, depth)) = queue.pop_front() {
        if let Some(Value::Object(def_map)) = defs.get(&name)
            && !def_map.contains_key("$id")
        {
            let mut next_refs = Vec::new();
            collect_refs(def_map, &mut next_refs);
            for next in next_refs {
                if defs.contains_key(&next) && !depths.contains_key(&next) {
                    depths.insert(next.clone(), depth + 1);
                    queue.push_back((next, depth + 1));
                }
            }
        }
    }
    depths
}

/// Returns the set of `$defs` names that belong to at least one directed `$ref` cycle.
fn cyclic_defs(defs: &Map<String, Value>) -> BTreeSet<String> {
    let mut edges: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (name, val) in defs {
        let mut refs = Vec::new();
        if let Some(map) = val.as_object()
            && !map.contains_key("$id")
        {
            collect_refs(map, &mut refs);
        }
        edges.insert(name.as_str(), refs);
    }
    let mut cyclic = BTreeSet::new();
    for start in defs.keys() {
        let mut seen = BTreeSet::new();
        let mut stack = edges.get(start.as_str()).cloned().unwrap_or_default();
        while let Some(node) = stack.pop() {
            if node == *start {
                cyclic.insert(start.clone());
                break;
            }
            if seen.insert(node.clone())
                && let Some(next) = edges.get(node.as_str())
            {
                stack.extend(next.iter().cloned());
            }
        }
    }
    cyclic
}

fn map_is_object_schema(map: &Map<String, Value>) -> bool {
    if map.get("type").and_then(Value::as_str) == Some("object") {
        return true;
    }
    for key in ["oneOf", "anyOf"] {
        if let Some(Value::Array(branches)) = map.get(key)
            && !branches.is_empty()
            && branches
                .iter()
                .all(|b| b.as_object().is_some_and(map_is_object_schema))
        {
            return true;
        }
    }
    false
}

fn visit_def(
    name: &str,
    root_is_object: bool,
    defs: &mut Map<String, Value>,
    active: &mut BTreeMap<String, bool>,
    visited: &mut BTreeSet<String>,
) {
    if visited.contains(name) || active.contains_key(name) {
        return;
    }
    let Some(slot) = defs.get_mut(name) else {
        return;
    };
    let mut def_value = std::mem::replace(slot, Value::Null);
    let is_object = def_value.as_object().is_some_and(map_is_object_schema);
    active.insert(name.to_owned(), is_object);
    if let Some(def_map) = def_value.as_object_mut()
        && !def_map.contains_key("$id")
    {
        break_cycles_in_map(def_map, root_is_object, defs, active, visited);
    }
    active.remove(name);
    visited.insert(name.to_owned());
    if let Some(slot) = defs.get_mut(name) {
        *slot = def_value;
    }
}

fn break_cycles_in_map(
    map: &mut Map<String, Value>,
    root_is_object: bool,
    defs: &mut Map<String, Value>,
    active: &mut BTreeMap<String, bool>,
    visited: &mut BTreeSet<String>,
) {
    if let Some(reference) = map.get("$ref").and_then(Value::as_str).map(str::to_owned) {
        if reference == "#" {
            replace_back_edge(map, root_is_object);
        } else if let Some(def_name) = decode_defs_ref(&reference) {
            if let Some(&target_is_object) = active.get(&def_name) {
                replace_back_edge(map, target_is_object);
            } else {
                visit_def(&def_name, root_is_object, defs, active, visited);
            }
        }
    }
    visit_child_subschemas_mut(map, false, &mut |child| {
        if !child.contains_key("$id") {
            break_cycles_in_map(child, root_is_object, defs, active, visited);
        }
    });
}

fn replace_back_edge(map: &mut Map<String, Value>, target_is_object: bool) {
    map.remove("$ref");
    if target_is_object {
        map.entry("type".to_owned())
            .or_insert_with(|| Value::String("object".to_owned()));
    }
}
