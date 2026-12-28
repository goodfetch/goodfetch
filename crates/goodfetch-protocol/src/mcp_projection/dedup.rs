//! Byte-shrinking `$defs` deduplication for MCP tool `inputSchema`s.
//!
//! Factors repeated Draft 2020-12 subschemas (such as nullable `$ref` unions
//! `{"anyOf":[{"$ref":"#/$defs/LocatorText"},{"type":"null"}]}` or repeated
//! collection wrappers) into fresh `$defs` entries (`d0`, `d1`, ...) whenever
//! doing so strictly reduces serialized JSON bytes. Respects embedded `$id`
//! resource boundaries and skips resource/scope/unevaluated keywords so every
//! rewrite is strictly lossless and acyclic.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use super::nullable::def_has_forbidden_single_use_keyword;
use super::schema::{
    SUBSCHEMA_ARRAY_KEYWORDS, SUBSCHEMA_MAP_KEYWORDS, SUBSCHEMA_VALUE_KEYWORDS, walk_subschemas,
};

/// Upper bound on greedy deduplication passes per tool schema.
const MAX_DEDUP_PASSES: usize = 64;

/// Minimum serialized byte length for a subschema to ever benefit from
/// factoring into a `$defs` entry (`{"$ref":"#/$defs/d0"}` is 21 bytes).
const MIN_CANDIDATE_BYTES: usize = 26;

struct Candidate {
    count: usize,
    value: Map<String, Value>,
}

/// Greedily factors repeated subschemas within the root schema resource into
/// fresh `$defs` entries whenever doing so strictly shrinks serialized bytes.
pub(super) fn factor_repeated_subschemas(schema: &mut Map<String, Value>) {
    for _ in 0..MAX_DEDUP_PASSES {
        let mut counts: BTreeMap<String, Candidate> = BTreeMap::new();
        count_extractable_subschemas(schema, true, &mut counts);

        let def_name = next_fresh_def_name(schema);
        let ref_str = format!("#/$defs/{def_name}");
        let ref_bytes = r#"{"$ref":""}"#.len() + ref_str.len();
        let defs_overhead = if schema.contains_key("$defs") {
            1
        } else {
            r#","$defs":{}"#.len()
        };

        let mut best: Option<(usize, String, Map<String, Value>)> = None;
        for (serialized, candidate) in counts {
            if candidate.count < 2 {
                continue;
            }
            let body_bytes = serialized.len();
            let before = candidate.count.saturating_mul(body_bytes);
            let after = candidate
                .count
                .saturating_mul(ref_bytes)
                .saturating_add(body_bytes)
                .saturating_add(def_name.len() + 3)
                .saturating_add(defs_overhead);
            let saved = before.saturating_sub(after);
            if saved > 0
                && best
                    .as_ref()
                    .is_none_or(|(best_saved, _, _)| saved > *best_saved)
            {
                best = Some((saved, serialized, candidate.value));
            }
        }

        let Some((_, target_json, target_map)) = best else {
            break;
        };

        if let Some(Value::Object(defs)) = schema.get_mut("$defs") {
            defs.insert(def_name.clone(), Value::Object(target_map));
        } else {
            let mut defs = Map::new();
            defs.insert(def_name.clone(), Value::Object(target_map));
            schema.insert("$defs".to_owned(), Value::Object(defs));
        }

        replace_subschemas_in_resource(schema, true, Some(&def_name), &target_json, &ref_str);
    }
}

fn next_fresh_def_name(schema: &Map<String, Value>) -> String {
    let existing = schema.get("$defs").and_then(Value::as_object);
    let mut index = 0usize;
    loop {
        let candidate = format!("d{index}");
        if existing.is_none_or(|defs| !defs.contains_key(&candidate)) {
            return candidate;
        }
        index += 1;
    }
}

fn is_extractable(obj: &Map<String, Value>) -> bool {
    if obj.contains_key("$ref") || def_has_forbidden_single_use_keyword(obj) {
        return false;
    }
    let mut has_unevaluated = false;
    walk_subschemas(obj, true, &mut |sub| {
        if sub.contains_key("unevaluatedProperties") || sub.contains_key("unevaluatedItems") {
            has_unevaluated = true;
        }
    });
    !has_unevaluated
}

fn record_if_extractable(obj: &Map<String, Value>, counts: &mut BTreeMap<String, Candidate>) {
    if !is_extractable(obj) {
        return;
    }
    let Ok(serialized) = serde_json::to_string(obj) else {
        return;
    };
    if serialized.len() < MIN_CANDIDATE_BYTES {
        return;
    }
    counts
        .entry(serialized)
        .and_modify(|entry| entry.count += 1)
        .or_insert_with(|| Candidate {
            count: 1,
            value: obj.clone(),
        });
}

fn count_extractable_subschemas(
    map: &Map<String, Value>,
    is_root: bool,
    counts: &mut BTreeMap<String, Candidate>,
) {
    for &key in SUBSCHEMA_MAP_KEYWORDS {
        if let Some(Value::Object(entries)) = map.get(key) {
            for sub in entries.values() {
                if let Some(sub_map) = sub.as_object()
                    && !sub_map.contains_key("$id")
                {
                    record_if_extractable(sub_map, counts);
                    count_extractable_subschemas(sub_map, false, counts);
                }
            }
        }
    }
    if is_root && let Some(Value::Object(defs)) = map.get("$defs") {
        for sub in defs.values() {
            if let Some(sub_map) = sub.as_object()
                && !sub_map.contains_key("$id")
            {
                count_extractable_subschemas(sub_map, false, counts);
            }
        }
    }
    for &key in SUBSCHEMA_VALUE_KEYWORDS {
        if let Some(Value::Object(sub_map)) = map.get(key)
            && !sub_map.contains_key("$id")
        {
            record_if_extractable(sub_map, counts);
            count_extractable_subschemas(sub_map, false, counts);
        }
    }
    for &key in SUBSCHEMA_ARRAY_KEYWORDS {
        if let Some(Value::Array(items)) = map.get(key) {
            for sub in items {
                if let Some(sub_map) = sub.as_object()
                    && !sub_map.contains_key("$id")
                {
                    record_if_extractable(sub_map, counts);
                    count_extractable_subschemas(sub_map, false, counts);
                }
            }
        }
    }
}

fn try_replace_subschema(slot: &mut Value, target_json: &str, ref_str: &str) -> bool {
    let Some(obj) = slot.as_object() else {
        return false;
    };
    if obj.contains_key("$id") || !is_extractable(obj) {
        return false;
    }
    let Ok(serialized) = serde_json::to_string(obj) else {
        return false;
    };
    if serialized != target_json {
        return false;
    }
    let mut replacement = Map::new();
    replacement.insert("$ref".to_owned(), Value::String(ref_str.to_owned()));
    *slot = Value::Object(replacement);
    true
}

fn replace_subschemas_in_resource(
    map: &mut Map<String, Value>,
    is_root: bool,
    skip_def: Option<&str>,
    target_json: &str,
    ref_str: &str,
) {
    for &key in SUBSCHEMA_MAP_KEYWORDS {
        if let Some(Value::Object(entries)) = map.get_mut(key) {
            for sub in entries.values_mut() {
                if !try_replace_subschema(sub, target_json, ref_str)
                    && let Some(sub_map) = sub.as_object_mut()
                    && !sub_map.contains_key("$id")
                {
                    replace_subschemas_in_resource(sub_map, false, None, target_json, ref_str);
                }
            }
        }
    }
    if is_root && let Some(Value::Object(defs)) = map.get_mut("$defs") {
        for (name, sub) in defs.iter_mut() {
            if skip_def == Some(name.as_str()) {
                continue;
            }
            if let Some(sub_map) = sub.as_object_mut()
                && !sub_map.contains_key("$id")
            {
                replace_subschemas_in_resource(sub_map, false, None, target_json, ref_str);
            }
        }
    }
    for &key in SUBSCHEMA_VALUE_KEYWORDS {
        if let Some(sub) = map.get_mut(key)
            && !try_replace_subschema(sub, target_json, ref_str)
            && let Some(sub_map) = sub.as_object_mut()
            && !sub_map.contains_key("$id")
        {
            replace_subschemas_in_resource(sub_map, false, None, target_json, ref_str);
        }
    }
    for &key in SUBSCHEMA_ARRAY_KEYWORDS {
        if let Some(Value::Array(items)) = map.get_mut(key) {
            for sub in items {
                if !try_replace_subschema(sub, target_json, ref_str)
                    && let Some(sub_map) = sub.as_object_mut()
                    && !sub_map.contains_key("$id")
                {
                    replace_subschemas_in_resource(sub_map, false, None, target_json, ref_str);
                }
            }
        }
    }
}
