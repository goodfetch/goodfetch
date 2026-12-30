//! Capture-time structural masking of `DOMSnapshot.captureSnapshot` JSON
//! payloads (ADRs 0031 and 0092, issue #1044).
//!
//! In addition to masking every resolved Secret and `variables` value across
//! the snapshot's `strings` table via [`Masks`], this module masks:
//! - `<input type="password">` values (`%password%`) whenever
//!   `security.redaction` is on (even if `trace.mask_typed_input` is off or
//!   filled with a literal rather than a Secret reference);
//! - editable `<input>`, `<textarea>`, and `contenteditable` values
//!   (`%typed_input%`) when `trace.mask_typed_input` is on and
//!   `security.redaction` is on.
//!
//! Unreferenced string-table entries left behind after repointing masked
//! slots are cleared so no raw typed or password canary survives in
//! `strings[]`, while unrelated shared strings referenced elsewhere stay
//! intact.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashSet};

use serde_json::{Value, json};

use crate::mask::{Masks, Redaction, Scope};

const PASSWORD_PLACEHOLDER: &str = "%password%";
const TYPED_INPUT_PLACEHOLDER: &str = "%typed_input%";

const NON_TEXT_INPUT_TYPES: &[&str] = &[
    "hidden", "submit", "button", "reset", "checkbox", "radio", "image", "file", "range", "color",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum NodeMask {
    None,
    TypedInput,
    Password,
}

/// Masks a `DOMSnapshot.captureSnapshot` JSON payload at capture time.
///
/// When `redaction == Redaction::Off`, structural password/typed-input masking
/// is lifted for kept trace outputs, while [`Masks`] (`Scope::KeptOutput`)
/// still masks any `variables` (`Reach::Variable`) entries.
pub(super) fn mask_dom_snapshot(
    bytes: &[u8],
    masks: &Masks,
    redaction: Redaction,
    mask_typed_input: bool,
) -> Vec<u8> {
    if redaction == Redaction::Off {
        return if masks.has_masks(Scope::KeptOutput) {
            masks.apply_json_line(bytes.to_vec(), Scope::KeptOutput)
        } else {
            bytes.to_vec()
        };
    }

    let Ok(mut root) = serde_json::from_slice::<Value>(bytes) else {
        return masks.apply_json_line(bytes.to_vec(), Scope::KeptOutput);
    };
    let is_cdp_snapshot = root.get("documents").and_then(Value::as_array).is_some()
        && root.get("strings").and_then(Value::as_array).is_some();
    if !is_cdp_snapshot {
        return masks.apply_json_line(bytes.to_vec(), Scope::KeptOutput);
    }

    let changed = mask_cdp_snapshot_value(&mut root, masks, mask_typed_input);

    if changed {
        serde_json::to_vec(&root).unwrap_or_else(|_| bytes.to_vec())
    } else {
        bytes.to_vec()
    }
}

fn string_at(strings: &[String], index: i64) -> Option<&str> {
    usize::try_from(index)
        .ok()
        .and_then(|idx| strings.get(idx))
        .map(String::as_str)
}

#[expect(
    clippy::too_many_lines,
    reason = "single-pass structural classification and pointer rewriting over CDP DOMSnapshot tables"
)]
fn mask_cdp_snapshot_value(root: &mut Value, masks: &Masks, mask_typed_input: bool) -> bool {
    let Some(obj) = root.as_object_mut() else {
        return false;
    };
    let Some(strings_val) = obj.get("strings").and_then(Value::as_array) else {
        return false;
    };
    let original_strings: Vec<String> = strings_val
        .iter()
        .map(|v| v.as_str().unwrap_or_default().to_owned())
        .collect();

    let Some(documents) = obj.get_mut("documents").and_then(Value::as_array_mut) else {
        return false;
    };

    let mut wholly_secret_masked_indices: HashSet<usize> = HashSet::new();
    let mut changed = false;
    let mut masked_strings: Vec<String> = if masks.has_masks(Scope::KeptOutput) {
        original_strings
            .iter()
            .enumerate()
            .map(|(idx, text)| {
                let (masked, wholly) = masks.apply_with_whole_match(text, Scope::KeptOutput);
                match masked {
                    Cow::Owned(masked) => {
                        if wholly {
                            wholly_secret_masked_indices.insert(idx);
                        }
                        changed = true;
                        masked
                    }
                    Cow::Borrowed(_) => text.clone(),
                }
            })
            .collect()
    } else {
        original_strings.clone()
    };

    let mut pw_str_idx: Option<i64> = None;
    let mut typed_str_idx: Option<i64> = None;
    let mut removed_indices: BTreeSet<usize> = BTreeSet::new();

    let mut ensure_placeholder = |kind: NodeMask, strings: &mut Vec<String>| -> i64 {
        match kind {
            NodeMask::Password => *pw_str_idx.get_or_insert_with(|| {
                let idx = i64::try_from(strings.len()).unwrap_or(i64::MAX);
                strings.push(PASSWORD_PLACEHOLDER.to_owned());
                idx
            }),
            NodeMask::TypedInput => *typed_str_idx.get_or_insert_with(|| {
                let idx = i64::try_from(strings.len()).unwrap_or(i64::MAX);
                strings.push(TYPED_INPUT_PLACEHOLDER.to_owned());
                idx
            }),
            NodeMask::None => -1,
        }
    };

    for doc in documents.iter_mut() {
        let Some(doc_obj) = doc.as_object_mut() else {
            continue;
        };
        let node_masks = classify_document_nodes(doc_obj, &original_strings, mask_typed_input);
        if node_masks.iter().all(|m| *m == NodeMask::None) {
            continue;
        }

        if let Some(nodes) = doc_obj.get_mut("nodes").and_then(Value::as_object_mut) {
            // 1. `nodes.inputValue` and `nodes.textValue` (`RareStringData`).
            for field in ["inputValue", "textValue"] {
                if let Some(rare) = nodes.get_mut(field).and_then(Value::as_object_mut) {
                    let indices: Vec<i64> = rare
                        .get("index")
                        .and_then(Value::as_array)
                        .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
                        .unwrap_or_default();
                    if let Some(values) = rare.get_mut("value").and_then(Value::as_array_mut) {
                        for (pos, &node_idx) in indices.iter().enumerate() {
                            let Some(mask_kind) = usize::try_from(node_idx)
                                .ok()
                                .and_then(|i| node_masks.get(i).copied())
                            else {
                                continue;
                            };
                            if mask_kind == NodeMask::None {
                                continue;
                            }
                            if let Some(slot) = values.get_mut(pos) {
                                changed |= replace_string_slot(
                                    slot,
                                    mask_kind,
                                    &original_strings,
                                    &mut masked_strings,
                                    &mut ensure_placeholder,
                                    &mut removed_indices,
                                    &wholly_secret_masked_indices,
                                );
                            }
                        }
                    }
                }
            }

            // 2. `nodes.attributes` (`value="..."` on masked input/textarea elements).
            if let Some(attrs_list) = nodes.get_mut("attributes").and_then(Value::as_array_mut) {
                for (node_idx, attr_arr) in attrs_list.iter_mut().enumerate() {
                    let mask_kind = node_masks.get(node_idx).copied().unwrap_or(NodeMask::None);
                    if mask_kind == NodeMask::None {
                        continue;
                    }
                    let Some(pairs) = attr_arr.as_array_mut() else {
                        continue;
                    };
                    let mut k = 0usize;
                    while k + 1 < pairs.len() {
                        let is_value_attr = pairs[k]
                            .as_i64()
                            .and_then(|idx| string_at(&original_strings, idx))
                            .is_some_and(|name| name.eq_ignore_ascii_case("value"));
                        if is_value_attr {
                            changed |= replace_string_slot(
                                &mut pairs[k + 1],
                                mask_kind,
                                &original_strings,
                                &mut masked_strings,
                                &mut ensure_placeholder,
                                &mut removed_indices,
                                &wholly_secret_masked_indices,
                            );
                        }
                        k += 2;
                    }
                }
            }

            // 3. `nodes.nodeValue` on `#text` nodes owned by masked inputs/textareas.
            let text_node_flags: Vec<bool> = nodes
                .get("nodeName")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|v| {
                            v.as_i64()
                                .and_then(|idx| string_at(&original_strings, idx))
                                .is_some_and(|name| name == "#text")
                        })
                        .collect()
                })
                .unwrap_or_default();
            if let Some(node_values) = nodes.get_mut("nodeValue").and_then(Value::as_array_mut) {
                for (node_idx, slot) in node_values.iter_mut().enumerate() {
                    if !text_node_flags.get(node_idx).copied().unwrap_or(false) {
                        continue;
                    }
                    let mask_kind = node_masks.get(node_idx).copied().unwrap_or(NodeMask::None);
                    if mask_kind != NodeMask::None {
                        changed |= replace_string_slot(
                            slot,
                            mask_kind,
                            &original_strings,
                            &mut masked_strings,
                            &mut ensure_placeholder,
                            &mut removed_indices,
                            &wholly_secret_masked_indices,
                        );
                    }
                }
            }
        }

        // 4. `layout.text` entries painted for masked nodes or their `#text` children.
        if let Some(layout) = doc_obj.get_mut("layout").and_then(Value::as_object_mut) {
            let layout_nodes: Vec<i64> = layout
                .get("nodeIndex")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default();
            if let Some(layout_texts) = layout.get_mut("text").and_then(Value::as_array_mut) {
                for (pos, slot) in layout_texts.iter_mut().enumerate() {
                    let Some(mask_kind) = layout_nodes
                        .get(pos)
                        .and_then(|&n| usize::try_from(n).ok())
                        .and_then(|i| node_masks.get(i).copied())
                    else {
                        continue;
                    };
                    if mask_kind != NodeMask::None {
                        changed |= replace_string_slot(
                            slot,
                            mask_kind,
                            &original_strings,
                            &mut masked_strings,
                            &mut ensure_placeholder,
                            &mut removed_indices,
                            &wholly_secret_masked_indices,
                        );
                    }
                }
            }
        }
    }

    if !changed {
        return false;
    }

    // Scrub any replaced string-table entries that are no longer referenced
    // anywhere in any document so removed password/typed values never linger
    // inside `strings[]`.
    if !removed_indices.is_empty() {
        let mut referenced = HashSet::new();
        for doc in documents.iter() {
            collect_referenced_string_indices(doc, &mut referenced);
        }
        for idx in removed_indices {
            if !referenced.contains(&idx)
                && let Some(slot) = masked_strings.get_mut(idx)
            {
                slot.clear();
            }
        }
    }

    obj.insert(
        "strings".to_owned(),
        Value::Array(masked_strings.into_iter().map(Value::String).collect()),
    );
    true
}

fn replace_string_slot<F>(
    slot: &mut Value,
    kind: NodeMask,
    original_strings: &[String],
    masked_strings: &mut Vec<String>,
    ensure_placeholder: &mut F,
    removed_indices: &mut BTreeSet<usize>,
    secret_masked_indices: &HashSet<usize>,
) -> bool
where
    F: FnMut(NodeMask, &mut Vec<String>) -> i64,
{
    let Some(old_idx) = slot.as_i64() else {
        return false;
    };
    let Ok(old_usize) = usize::try_from(old_idx) else {
        return false;
    };
    // Preserve `%placeholder%` replacements already applied by `Masks` ONLY
    // when the entire original string was covered by Secret/Variable matches
    // with zero unmasked surrounding plaintext (B3: partial Secret/OTP
    // substring matches must never bypass Password or TypedInput masking).
    if secret_masked_indices.contains(&old_usize) {
        return false;
    }
    let Some(current) = original_strings.get(old_usize).map(String::as_str) else {
        return false;
    };
    let masked_current = masked_strings.get(old_usize).map(String::as_str);
    if current.is_empty()
        || (current == PASSWORD_PLACEHOLDER && masked_current == Some(PASSWORD_PLACEHOLDER))
        || (current == TYPED_INPUT_PLACEHOLDER && masked_current == Some(TYPED_INPUT_PLACEHOLDER))
    {
        return false;
    }
    let replacement = ensure_placeholder(kind, masked_strings);
    removed_indices.insert(old_usize);
    *slot = json!(replacement);
    true
}

/// Marks rendered nodes whose computed `-webkit-user-modify` style is
/// `"read-write"` or `"read-write-plaintext-only"` (`document.designMode = "on"`
/// or `[contenteditable]`, B3).
fn apply_computed_user_modify_masks(
    doc_obj: &serde_json::Map<String, Value>,
    node_names: &[i64],
    strings: &[String],
    masks: &mut [NodeMask],
) {
    let Some(layout) = doc_obj.get("layout").and_then(Value::as_object) else {
        return;
    };
    let Some(layout_nodes) = layout.get("nodeIndex").and_then(Value::as_array) else {
        return;
    };
    let Some(layout_styles) = layout.get("styles").and_then(Value::as_array) else {
        return;
    };
    for (pos, style_arr) in layout_styles.iter().enumerate() {
        let is_editable_style = style_arr.as_array().is_some_and(|items| {
            items.iter().any(|v| {
                v.as_i64()
                    .and_then(|idx| string_at(strings, idx))
                    .is_some_and(|s| {
                        s.eq_ignore_ascii_case("read-write")
                            || s.eq_ignore_ascii_case("read-write-plaintext-only")
                    })
            })
        });
        if is_editable_style
            && let Some(node_idx) = layout_nodes
                .get(pos)
                .and_then(Value::as_i64)
                .and_then(|v| usize::try_from(v).ok())
            && node_idx < masks.len()
            && masks[node_idx] == NodeMask::None
        {
            let name = node_names
                .get(node_idx)
                .and_then(|&n| string_at(strings, n))
                .unwrap_or_default();
            if !matches!(
                name.to_ascii_uppercase().as_str(),
                "HEAD" | "TITLE" | "SCRIPT" | "STYLE"
            ) {
                masks[node_idx] = NodeMask::TypedInput;
            }
        }
    }
}

fn classify_document_nodes(
    doc_obj: &serde_json::Map<String, Value>,
    strings: &[String],
    mask_typed_input: bool,
) -> Vec<NodeMask> {
    let Some(nodes) = doc_obj.get("nodes").and_then(Value::as_object) else {
        return Vec::new();
    };
    let node_names: Vec<i64> = nodes
        .get("nodeName")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let count = node_names.len();
    if count == 0 {
        return Vec::new();
    }
    let mut masks = vec![NodeMask::None; count];
    let attrs_list = nodes.get("attributes").and_then(Value::as_array);

    let doc_design_mode_on = mask_typed_input
        && doc_obj.get("designMode").is_some_and(|v| {
            v.as_str().is_some_and(|s| s.eq_ignore_ascii_case("on"))
                || v.as_i64()
                    .and_then(|idx| string_at(strings, idx))
                    .is_some_and(|s| s.eq_ignore_ascii_case("on"))
        });

    for (idx, &name_idx) in node_names.iter().enumerate() {
        let name = string_at(strings, name_idx).unwrap_or_default();
        let attrs = attrs_list
            .and_then(|list| list.get(idx))
            .and_then(Value::as_array);
        if name.eq_ignore_ascii_case("input") {
            let input_type = find_attr(attrs, strings, "type").unwrap_or("text");
            if input_type.eq_ignore_ascii_case("password") {
                masks[idx] = NodeMask::Password;
            } else if mask_typed_input
                && !NON_TEXT_INPUT_TYPES
                    .iter()
                    .any(|t| input_type.eq_ignore_ascii_case(t))
            {
                masks[idx] = NodeMask::TypedInput;
            }
        } else if mask_typed_input
            && (name.eq_ignore_ascii_case("textarea")
                || find_attr(attrs, strings, "contenteditable").is_some_and(|ce| {
                    ce.is_empty()
                        || ce.eq_ignore_ascii_case("true")
                        || ce.eq_ignore_ascii_case("plaintext-only")
                })
                || find_attr(attrs, strings, "designmode")
                    .is_some_and(|dm| dm.eq_ignore_ascii_case("on"))
                || (doc_design_mode_on && name.eq_ignore_ascii_case("body")))
        {
            masks[idx] = NodeMask::TypedInput;
        }
    }

    if mask_typed_input {
        apply_computed_user_modify_masks(doc_obj, &node_names, strings, &mut masks);
    }

    // Any node that explicitly carries an `inputValue` in the snapshot is also
    // treated as typed input when `mask_typed_input` is enabled (unless already
    // marked `Password`).
    if mask_typed_input
        && let Some(iv_indices) = nodes
            .get("inputValue")
            .and_then(|v| v.get("index"))
            .and_then(Value::as_array)
    {
        for idx_val in iv_indices {
            if let Some(i) = idx_val.as_i64().and_then(|v| usize::try_from(v).ok())
                && i < masks.len()
                && masks[i] == NodeMask::None
            {
                masks[i] = NodeMask::TypedInput;
            }
        }
    }

    // Propagate classification downward through `parentIndex` so `#text` nodes
    // inside `<textarea>`, `contenteditable`, or `<input>`'s user-agent shadow
    // tree are masked too.
    if let Some(parents) = nodes.get("parentIndex").and_then(Value::as_array) {
        let parent_indices: Vec<i64> = parents.iter().map(|v| v.as_i64().unwrap_or(-1)).collect();
        for idx in 0..count {
            if masks[idx] == NodeMask::Password {
                continue;
            }
            let mut inherited = masks[idx];
            let mut cur = parent_indices.get(idx).copied().unwrap_or(-1);
            let mut depth = 0usize;
            while cur >= 0 && depth < 64 {
                let Ok(p) = usize::try_from(cur) else {
                    break;
                };
                if p >= count {
                    break;
                }
                if masks[p] > inherited {
                    inherited = masks[p];
                    if inherited == NodeMask::Password {
                        break;
                    }
                }
                cur = parent_indices.get(p).copied().unwrap_or(-1);
                depth += 1;
            }
            masks[idx] = inherited;
        }
    }

    masks
}

fn find_attr<'a>(
    attrs: Option<&Vec<Value>>,
    strings: &'a [String],
    wanted: &str,
) -> Option<&'a str> {
    let pairs = attrs?;
    let mut k = 0usize;
    while k + 1 < pairs.len() {
        let name = pairs[k].as_i64().and_then(|i| string_at(strings, i));
        if name.is_some_and(|n| n.eq_ignore_ascii_case(wanted)) {
            return pairs[k + 1].as_i64().and_then(|i| string_at(strings, i));
        }
        k += 2;
    }
    None
}

fn collect_referenced_string_indices(doc: &Value, out: &mut HashSet<usize>) {
    let mut record = |v: &Value| {
        if let Some(i) = v.as_i64().and_then(|n| usize::try_from(n).ok()) {
            out.insert(i);
        }
    };
    let Some(doc_obj) = doc.as_object() else {
        return;
    };
    for key in [
        "documentURL",
        "title",
        "baseURL",
        "contentLanguage",
        "encodingName",
        "publicId",
        "systemId",
        "frameId",
        "designMode",
    ] {
        if let Some(v) = doc_obj.get(key) {
            record(v);
        }
    }
    if let Some(nodes) = doc_obj.get("nodes").and_then(Value::as_object) {
        for arr_key in ["nodeName", "nodeValue"] {
            if let Some(arr) = nodes.get(arr_key).and_then(Value::as_array) {
                for v in arr {
                    record(v);
                }
            }
        }
        if let Some(attrs) = nodes.get("attributes").and_then(Value::as_array) {
            for attr_arr in attrs {
                if let Some(items) = attr_arr.as_array() {
                    for v in items {
                        record(v);
                    }
                }
            }
        }
        for rare_key in [
            "shadowRootType",
            "textValue",
            "inputValue",
            "pseudoType",
            "pseudoIdentifier",
            "currentSourceURL",
            "originURL",
        ] {
            if let Some(values) = nodes
                .get(rare_key)
                .and_then(|r| r.get("value"))
                .and_then(Value::as_array)
            {
                for v in values {
                    record(v);
                }
            }
        }
    }
    if let Some(layout) = doc_obj.get("layout").and_then(Value::as_object) {
        if let Some(styles) = layout.get("styles").and_then(Value::as_array) {
            for row in styles {
                if let Some(items) = row.as_array() {
                    for v in items {
                        record(v);
                    }
                }
            }
        }
        for arr_key in ["text", "blendedBackgroundColors"] {
            if let Some(arr) = layout.get(arr_key).and_then(Value::as_array) {
                for v in arr {
                    record(v);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use secrecy::SecretString;
    use serde_json::json;

    use super::mask_dom_snapshot;
    use crate::mask::{Masks, Reach, Redaction};

    fn sample_snapshot() -> Vec<u8> {
        serde_json::to_vec(&json!({
            "documents": [{
                "documentURL": 0,
                "title": 1,
                "baseURL": 0,
                "contentLanguage": 2,
                "encodingName": 2,
                "publicId": 2,
                "systemId": 2,
                "frameId": 2,
                "nodes": {
                    "parentIndex": [-1, 0, 0, 0, 3],
                    "nodeName": [3, 4, 4, 5, 6],
                    "nodeValue": [2, 2, 2, 2, 12],
                    "attributes": [
                        [],
                        [7, 8, 9, 10],
                        [7, 11, 9, 12],
                        [],
                        []
                    ],
                    "inputValue": { "index": [1, 2], "value": [10, 12] },
                    "textValue": { "index": [3], "value": [12] }
                },
                "layout": {
                    "nodeIndex": [1, 2, 4],
                    "styles": [[], [], []],
                    "bounds": [[0, 0, 100, 20], [0, 30, 100, 20], [0, 60, 100, 20]],
                    "text": [10, 12, 12],
                    "stackingContexts": { "index": [] }
                },
                "textBoxes": { "layoutIndex": [], "bounds": [], "start": [], "length": [] }
            }],
            "strings": [
                "https://example.test/login",
                "Sign in",
                "",
                "BODY",
                "INPUT",
                "TEXTAREA",
                "#text",
                "type",
                "password",
                "value",
                "plain-pw-canary-777",
                "text",
                "typed-note-canary-888"
            ]
        }))
        .unwrap()
    }

    #[test]
    fn masks_password_and_typed_input_values_and_scrubs_unreferenced_strings() {
        let masks = Masks::new();
        let out = mask_dom_snapshot(&sample_snapshot(), &masks, Redaction::On, true);
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("plain-pw-canary-777"), "{text}");
        assert!(!text.contains("typed-note-canary-888"), "{text}");
        assert!(text.contains("%password%"), "{text}");
        assert!(text.contains("%typed_input%"), "{text}");
        assert!(
            text.contains("Sign in"),
            "non-input page title stays intact: {text}"
        );
    }

    #[test]
    fn keeps_typed_input_visible_when_mask_typed_input_is_off_while_still_masking_password() {
        let masks = Masks::new();
        let out = mask_dom_snapshot(&sample_snapshot(), &masks, Redaction::On, false);
        let text = String::from_utf8(out).unwrap();
        assert!(
            !text.contains("plain-pw-canary-777"),
            "password must stay masked: {text}"
        );
        assert!(
            text.contains("typed-note-canary-888"),
            "ordinary typed input should stay visible when trace.mask_typed_input is false: {text}"
        );
    }

    #[test]
    fn redaction_off_lifts_snapshot_masking_except_variables() {
        let masks = Masks::new();
        let run = masks.for_run(Redaction::Off);
        run.join(
            "agent_var",
            &SecretString::from("typed-note-canary-888"),
            Reach::Variable,
        );
        let out = mask_dom_snapshot(&sample_snapshot(), &masks, Redaction::Off, true);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("plain-pw-canary-777"),
            "security.redaction=false lifts non-variable masking in trace output: {text}"
        );
        assert!(
            !text.contains("typed-note-canary-888") && text.contains("%agent_var%"),
            "variables stay masked whatever the setting: {text}"
        );
    }

    #[test]
    fn partial_secret_or_otp_substring_never_bypasses_password_or_typed_input_masking() {
        let masks = Masks::new();
        let run = masks.for_run(Redaction::On);
        run.join("otp", &SecretString::from("4242"), Reach::OneTimeCode);
        run.join(
            "exact_secret",
            &SecretString::from("exact-secret-value-999"),
            Reach::Value,
        );
        let snap = serde_json::to_vec(&json!({
            "documents": [{
                "documentURL": 0,
                "title": 1,
                "baseURL": 0,
                "contentLanguage": 2,
                "encodingName": 2,
                "publicId": 2,
                "systemId": 2,
                "frameId": 2,
                "nodes": {
                    "parentIndex": [-1, 0, 0, 0],
                    "nodeName": [3, 4, 4, 4],
                    "nodeValue": [2, 2, 2, 2],
                    "attributes": [
                        [],
                        [5, 6, 7, 9],
                        [5, 8, 7, 10],
                        [5, 8, 7, 11]
                    ],
                    "inputValue": { "index": [1, 2, 3], "value": [9, 10, 11] }
                },
                "layout": {
                    "nodeIndex": [1, 2, 3],
                    "styles": [[], [], []],
                    "bounds": [[0, 0, 100, 20], [0, 30, 100, 20], [0, 60, 100, 20]],
                    "text": [9, 10, 11],
                    "stackingContexts": { "index": [] }
                },
                "textBoxes": { "layoutIndex": [], "bounds": [], "start": [], "length": [] }
            }],
            "strings": [
                "https://example.test/login",
                "Sign in",
                "",
                "BODY",
                "INPUT",
                "type",
                "password",
                "value",
                "text",
                "pw-prefix-4242-pw-suffix",
                "typed-prefix-4242-typed-suffix",
                "exact-secret-value-999"
            ]
        }))
        .unwrap();

        let out = mask_dom_snapshot(&snap, &masks, Redaction::On, true);
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("4242"), "OTP leaked: {text}");
        assert!(
            !text.contains("pw-prefix") && !text.contains("pw-suffix"),
            "password surrounding plaintext leaked on partial OTP match: {text}"
        );
        assert!(
            !text.contains("typed-prefix") && !text.contains("typed-suffix"),
            "typed input surrounding plaintext leaked on partial OTP match: {text}"
        );
        assert!(text.contains("%password%"), "{text}");
        assert!(text.contains("%typed_input%"), "{text}");
        assert!(
            text.contains("%exact_secret%"),
            "exact whole-string Secret input should keep its named placeholder: {text}"
        );
    }

    #[test]
    fn masks_design_mode_documents_via_computed_user_modify_and_design_mode_flag() {
        let masks = Masks::new();
        let snap = serde_json::to_vec(&json!({
            "documents": [{
                "documentURL": 0,
                "title": 1,
                "baseURL": 0,
                "contentLanguage": 2,
                "encodingName": 2,
                "publicId": 2,
                "systemId": 2,
                "frameId": 2,
                "nodes": {
                    "parentIndex": [-1, 0, 1],
                    "nodeName": [3, 4, 5],
                    "nodeValue": [2, 2, 7],
                    "attributes": [[], [], []]
                },
                "layout": {
                    "nodeIndex": [0, 1, 2],
                    "styles": [[6], [6], [6]],
                    "bounds": [[0, 0, 500, 200], [0, 0, 400, 40], [0, 0, 200, 20]],
                    "text": [2, 2, 7],
                    "stackingContexts": { "index": [] }
                },
                "textBoxes": { "layoutIndex": [], "bounds": [], "start": [], "length": [] }
            }],
            "strings": [
                "https://example.test/editor",
                "Editor Title",
                "",
                "BODY",
                "P",
                "#text",
                "read-write",
                "design-mode-secret-draft-555"
            ]
        }))
        .unwrap();

        let out_on = mask_dom_snapshot(&snap, &masks, Redaction::On, true);
        let text_on = String::from_utf8(out_on).unwrap();
        assert!(
            !text_on.contains("design-mode-secret-draft-555"),
            "designMode text must be masked when trace.mask_typed_input=true: {text_on}"
        );
        assert!(text_on.contains("%typed_input%"), "{text_on}");
        assert!(
            text_on.contains("Editor Title"),
            "document title stays intact: {text_on}"
        );

        let out_off = mask_dom_snapshot(&snap, &masks, Redaction::On, false);
        let text_off = String::from_utf8(out_off).unwrap();
        assert!(
            text_off.contains("design-mode-secret-draft-555"),
            "designMode text stays visible when trace.mask_typed_input=false: {text_off}"
        );
    }

    #[test]
    fn literal_password_matching_dom_keywords_never_disables_structural_masking() {
        const DOM_KEYWORDS: &[&str] = &[
            "password",
            "value",
            "type",
            "INPUT",
            "#text",
            "read-write",
            "pass",
            "word",
            "typed",
            "input",
        ];
        let masks = Masks::new();
        let run = masks.for_run(Redaction::On);
        for &keyword in DOM_KEYWORDS {
            run.join(
                "password",
                &SecretString::from(keyword),
                Reach::PasswordInput,
            );
        }

        let snap = serde_json::to_vec(&json!({
            "documents": [{
                "documentURL": 0,
                "title": 1,
                "baseURL": 0,
                "contentLanguage": 2,
                "encodingName": 2,
                "publicId": 2,
                "systemId": 2,
                "frameId": 2,
                "nodes": {
                    "parentIndex": [-1, 0, 0, 0, 3, 0, 5],
                    "nodeName": [3, 4, 4, 5, 6, 7, 6],
                    "nodeValue": [2, 2, 2, 2, 13, 2, 15],
                    "attributes": [
                        [],
                        [8, 9, 10, 11],
                        [8, 12, 10, 13],
                        [],
                        [],
                        [],
                        []
                    ],
                    "inputValue": { "index": [1, 2], "value": [11, 13] },
                    "textValue": { "index": [3], "value": [13] }
                },
                "layout": {
                    "nodeIndex": [1, 2, 4, 5, 6],
                    "styles": [[], [], [], [14], [14]],
                    "bounds": [
                        [0, 0, 100, 20],
                        [0, 30, 100, 20],
                        [0, 60, 100, 20],
                        [0, 90, 200, 20],
                        [0, 90, 200, 20]
                    ],
                    "text": [11, 13, 13, 2, 15],
                    "stackingContexts": { "index": [] }
                },
                "textBoxes": { "layoutIndex": [], "bounds": [], "start": [], "length": [] }
            }],
            "strings": [
                "https://example.test/login",
                "Sign in",
                "",
                "BODY",
                "INPUT",
                "TEXTAREA",
                "#text",
                "P",
                "type",
                "password",
                "value",
                "other-pw-777",
                "text",
                "note-canary-666",
                "read-write",
                "design-canary-444"
            ]
        }))
        .unwrap();

        let out_on = mask_dom_snapshot(&snap, &masks, Redaction::On, true);
        let text_on = String::from_utf8(out_on).unwrap();
        assert!(!text_on.contains("other-pw-777"), "{text_on}");
        assert!(!text_on.contains("note-canary-666"), "{text_on}");
        assert!(!text_on.contains("design-canary-444"), "{text_on}");
        assert!(
            !text_on.contains("%%password%"),
            "appended placeholder must never be re-scanned by Masks: {text_on}"
        );
        assert!(text_on.contains("\"%password%\""), "{text_on}");
        assert!(text_on.contains("\"%typed_input%\""), "{text_on}");
        assert!(
            text_on.contains("Sign in"),
            "non-input title stays intact: {text_on}"
        );

        let out_off = mask_dom_snapshot(&snap, &masks, Redaction::On, false);
        let text_off = String::from_utf8(out_off).unwrap();
        assert!(
            !text_off.contains("other-pw-777"),
            "password input must stay masked when mask_typed_input=false: {text_off}"
        );
        assert!(
            !text_off.contains("%%password%"),
            "appended placeholder must never be re-scanned by Masks: {text_off}"
        );
        assert!(text_off.contains("\"%password%\""), "{text_off}");
        assert!(
            text_off.contains("note-canary-666"),
            "ordinary typed input stays visible when mask_typed_input=false: {text_off}"
        );
    }
}
