//! Pure matching and text/JSON scrubbing rules for `run.erase` (ADR 0016;
//! spec #565, story 4-120): locates dotted JSON paths, collects scalar personal
//! value needles for `key`-only erasure, and scrubs UTF-8 documents, JSONL
//! cells, and plain text without ever rewriting JSON property names.

use std::collections::BTreeSet;

use goodfetch_engine::CallError;
use goodfetch_protocol::foxhound::erase::RunEraseParams;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use serde_json::Value;

/// Criteria for `run.erase`.
#[derive(Clone, Debug)]
pub(super) struct MatchCriteria {
    pub(super) value: Option<String>,
    pub(super) key: Option<String>,
}

impl MatchCriteria {
    pub(super) fn from_params(params: &RunEraseParams) -> Result<Self, CallError> {
        let value = params
            .value
            .as_deref()
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
        let key = params
            .key
            .as_deref()
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
        if value.is_none() && key.is_none() {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                "run.erase requires a non-empty `value`, a non-empty `key`, or both",
            ));
        }
        Ok(Self { value, key })
    }

    /// Initial plain-text value needles from `value` alone (never the field
    /// name `key`, so `key`-only erasure never rewrites JSON property names or
    /// over-deletes unrelated rows).
    pub(super) fn initial_value_needles(&self) -> BTreeSet<String> {
        let mut needles = BTreeSet::new();
        if let Some(value) = &self.value {
            needles.insert(value.clone());
        }
        needles
    }

    /// Whether a JSON Record (`data`) or its extra text matches these criteria.
    /// For `key`-only erasure, collects the actual erased personal scalar
    /// values found at `key` into `collected` so subsequent text/cache/file
    /// passes scrub those personal values rather than the field name itself.
    pub(super) fn matches_record(
        &self,
        data: &str,
        extra: &[&str],
        collected: &mut BTreeSet<String>,
    ) -> bool {
        match (&self.key, &self.value) {
            (Some(key), Some(value)) => serde_json::from_str::<Value>(data).is_ok_and(|parsed| {
                value_at_path(&parsed, key).is_some_and(|v| json_contains(v, value))
            }),
            (Some(key), None) => serde_json::from_str::<Value>(data).is_ok_and(|parsed| {
                let Some(found) = value_at_path(&parsed, key) else {
                    return false;
                };
                collect_json_scalars(found, collected);
                true
            }),
            (None, Some(value)) => {
                data.contains(value.as_str())
                    || extra.iter().any(|text| text.contains(value.as_str()))
            }
            (None, None) => false,
        }
    }
}

/// Whether `text` contains any needle in `needles`.
pub(super) fn matches_any_needle(text: &str, needles: &BTreeSet<String>) -> bool {
    needles
        .iter()
        .any(|needle| !needle.is_empty() && text.contains(needle.as_str()))
}

/// Whether raw `bytes` contain any needle in `needles`.
pub(super) fn bytes_contain_any_needle(bytes: &[u8], needles: &BTreeSet<String>) -> bool {
    needles.iter().any(|needle| {
        let nb = needle.as_bytes();
        !nb.is_empty() && bytes.windows(nb.len()).any(|window| window == nb)
    })
}

/// Collects non-empty string and numeric scalar values inside `value` as
/// personal value needles for `key`-only erasure.
pub(super) fn collect_json_scalars(value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::String(text) if !text.is_empty() => {
            out.insert(text.clone());
        }
        Value::Number(number) => {
            out.insert(number.to_string());
        }
        Value::Array(items) => {
            for item in items {
                collect_json_scalars(item, out);
            }
        }
        Value::Object(map) => {
            for entry in map.values() {
                collect_json_scalars(entry, out);
            }
        }
        Value::String(_) | Value::Bool(_) | Value::Null => {}
    }
}

/// Looks up a field by name or dotted path (`a.b.c`) inside a JSON object.
fn value_at_path<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = value;
    for segment in path.split('.') {
        current = current.as_object()?.get(segment)?;
    }
    Some(current)
}

/// Whether any scalar inside `value` (or its JSON encoding) contains `needle`.
fn json_contains(value: &Value, needle: &str) -> bool {
    match value {
        Value::String(text) => text.contains(needle),
        Value::Number(number) => number.to_string().contains(needle),
        Value::Bool(flag) => flag.to_string() == needle,
        Value::Array(items) => items.iter().any(|item| json_contains(item, needle)),
        Value::Object(map) => map.values().any(|item| json_contains(item, needle)),
        Value::Null => false,
    }
}

/// Scrubs a UTF-8 file (whole JSON document, JSONL lines, or plain text),
/// returning `Some(updated)` only when content changed. Never rewrites JSON
/// property names.
pub(super) fn scrub_utf8_document(
    text: &str,
    criteria: &MatchCriteria,
    value_needles: &mut BTreeSet<String>,
) -> Option<String> {
    if let Ok(mut parsed) = serde_json::from_str::<Value>(text) {
        return scrub_json_value(&mut parsed, criteria, value_needles)
            .then(|| serde_json::to_string(&parsed).ok())
            .flatten();
    }
    let mut changed = false;
    let mut out = String::with_capacity(text.len());
    for chunk in text.split_inclusive('\n') {
        let (line, ending) = if let Some(stripped) = chunk.strip_suffix("\r\n") {
            (stripped, "\r\n")
        } else if let Some(stripped) = chunk.strip_suffix('\n') {
            (stripped, "\n")
        } else {
            (chunk, "")
        };
        if let Some(scrubbed) = scrub_text_cell(line, criteria, value_needles) {
            if scrubbed != line {
                changed = true;
            }
            out.push_str(&scrubbed);
        } else {
            out.push_str(line);
        }
        out.push_str(ending);
    }
    changed.then_some(out)
}

/// Scrubs one text cell or JSONL line: parses JSON structurally (removing
/// matching dotted `key` paths and scrubbing `value_needles` inside string
/// values without touching property names), or scrubs `value_needles` in
/// plain text when the cell is not JSON.
pub(super) fn scrub_text_cell(
    text: &str,
    criteria: &MatchCriteria,
    value_needles: &mut BTreeSet<String>,
) -> Option<String> {
    if let Ok(mut parsed) = serde_json::from_str::<Value>(text) {
        return scrub_json_value(&mut parsed, criteria, value_needles)
            .then(|| serde_json::to_string(&parsed).ok())
            .flatten();
    }
    if matches_any_needle(text, value_needles) {
        Some(scrub_plain_text(text, value_needles))
    } else {
        None
    }
}

/// Removes the field at dotted `segments` inside `value` when it matches
/// `filter_value` (or unconditionally when `filter_value` is `None`,
/// collecting any scalar values removed into `value_needles`).
fn remove_at_path(
    value: &mut Value,
    segments: &[&str],
    filter_value: Option<&str>,
    value_needles: &mut BTreeSet<String>,
) -> bool {
    let Some((first, rest)) = segments.split_first() else {
        return false;
    };
    let Some(map) = value.as_object_mut() else {
        return false;
    };
    if rest.is_empty() {
        let should_remove = map
            .get(*first)
            .is_some_and(|existing| filter_value.is_none_or(|val| json_contains(existing, val)));
        if should_remove && let Some(removed) = map.remove(*first) {
            if filter_value.is_none() {
                collect_json_scalars(&removed, value_needles);
            }
            return true;
        }
        return false;
    }
    let Some(child) = map.get_mut(*first) else {
        return false;
    };
    remove_at_path(child, rest, filter_value, value_needles)
}

pub(super) fn scrub_json_value(
    value: &mut Value,
    criteria: &MatchCriteria,
    value_needles: &mut BTreeSet<String>,
) -> bool {
    match value {
        Value::Object(_) => {
            let mut changed = false;
            if let Some(key) = &criteria.key {
                let segments: Vec<&str> = key.split('.').collect();
                if remove_at_path(value, &segments, criteria.value.as_deref(), value_needles) {
                    changed = true;
                }
            }
            if let Value::Object(map) = value {
                for entry in map.values_mut() {
                    if scrub_json_value(entry, criteria, value_needles) {
                        changed = true;
                    }
                }
            }
            changed
        }
        Value::Array(items) => {
            let mut changed = false;
            for item in items.iter_mut() {
                if scrub_json_value(item, criteria, value_needles) {
                    changed = true;
                }
            }
            changed
        }
        Value::String(text) if matches_any_needle(text, value_needles) => {
            *text = scrub_plain_text(text, value_needles);
            true
        }
        _ => false,
    }
}

fn scrub_plain_text(text: &str, needles: &BTreeSet<String>) -> String {
    let mut out = text.to_owned();
    for needle in needles {
        if !needle.is_empty() {
            out = out.replace(needle.as_str(), "[erased]");
        }
    }
    out
}
