//! Decor-preserving TOML rewriting and removal for settings files (ADRs 0087
//! and 0098): sets or clears individual keys in `[settings]`, `[lock]`, or
//! `[cap]` while keeping comments, formatting, unknown keys, and the other
//! Product's entries byte-for-byte intact, and maintains `lowest_minor` and
//! top-level `clear = [...]` entries.

use goodfetch_protocol::catalog::ProtocolVersion;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::formats::Format;
use serde_json::Value;
use toml_edit::{DocumentMut, Item};

use super::super::error::SettingsError;
use super::super::keys;
use super::LOWEST_MINOR_KEY;
use crate::lowest_minor::{Marker, Opener};

/// Whether a `clear` entry `existing` is identical to `key`, lies beneath `key`
/// (`key` is a parent table of `existing`), or is an ancestor of `key`.
pub(super) fn clear_key_overlaps(existing: &str, key: &str) -> bool {
    existing == key
        || existing
            .strip_prefix(key)
            .is_some_and(|rest| rest.starts_with('.'))
        || key
            .strip_prefix(existing)
            .is_some_and(|rest| rest.starts_with('.'))
}

/// Removes any entries in top-level `clear` that overlap `key`, deleting the
/// `clear` key altogether if it becomes empty.
fn remove_from_clear_array(document: &mut DocumentMut, key: &str) {
    if let Some(clear) = document.get_mut("clear").and_then(Item::as_array_mut) {
        clear.retain(|item| !item.as_str().is_some_and(|s| clear_key_overlaps(s, key)));
        if clear.is_empty() {
            document.remove("clear");
        }
    }
}

/// Ensures `key` appears once in top-level `clear = [...]`, pruning any
/// overlapping ancestor/descendant entries.
fn ensure_in_clear_array(document: &mut DocumentMut, key: &str) {
    if let Some(clear) = document.get_mut("clear").and_then(Item::as_array_mut) {
        let mut already_present = false;
        clear.retain(|item| {
            if item.as_str() == Some(key) {
                if already_present {
                    return false;
                }
                already_present = true;
                return true;
            }
            !item.as_str().is_some_and(|s| clear_key_overlaps(s, key))
        });
        if !already_present {
            clear.push(key);
        }
    } else {
        let mut array = toml_edit::Array::new();
        array.push(key);
        document.insert("clear", Item::Value(toml_edit::Value::Array(array)));
    }
}

/// Whether `key` is a non-empty dotted setting key with no empty segments
/// (matching `parse_clear_keys`).
fn is_valid_dotted_key(key: &str) -> bool {
    !key.is_empty() && !key.split('.').any(str::is_empty)
}

/// Whether `candidate` is a literal quoted descendant of `key` (`"{key}.*"`),
/// respecting dot boundaries so `"foo"` never matches `"foobar"`.
fn is_quoted_descendant(candidate: &str, key: &str) -> bool {
    candidate
        .strip_prefix(key)
        .is_some_and(|rest| rest.starts_with('.'))
}

fn remove_quoted_descendants_from_table(table: &mut toml_edit::Table, key: &str) {
    let doomed: Vec<String> = table
        .iter()
        .map(|(k, _)| k)
        .filter(|k| is_quoted_descendant(k, key))
        .map(str::to_owned)
        .collect();
    for name in doomed {
        table.remove(&name);
    }
}

fn remove_quoted_descendants_from_inline(inline: &mut toml_edit::InlineTable, key: &str) {
    let doomed: Vec<String> = inline
        .iter()
        .map(|(k, _)| k)
        .filter(|k| is_quoted_descendant(k, key))
        .map(str::to_owned)
        .collect();
    for name in doomed {
        inline.remove(&name);
    }
}

/// Removes every dotted prefix/suffix split of `key` (skipping the first
/// `skip_dots` dot positions) from `table`, pruning any sub-table or inline
/// table that becomes empty.
fn remove_dotted_splits_from_table(table: &mut toml_edit::Table, key: &str, skip_dots: usize) {
    for (idx, _) in key.match_indices('.').skip(skip_dots) {
        let (head, tail) = (&key[..idx], &key[idx + 1..]);
        let mut remove_head = false;
        if let Some(item) = table.get_mut(head) {
            match item {
                Item::Table(sub) => {
                    remove_dotted_key_from_table(sub, tail);
                    if sub.is_empty() {
                        remove_head = true;
                    }
                }
                Item::Value(toml_edit::Value::InlineTable(inline)) => {
                    remove_dotted_key_from_inline(inline, tail);
                    if inline.is_empty() {
                        remove_head = true;
                    }
                }
                _ => {}
            }
        }
        if remove_head {
            table.remove(head);
        }
    }
}

/// Removes every dotted prefix/suffix split of `key` (skipping the first
/// `skip_dots` dot positions) from `inline`, pruning any sub-inline-table that
/// becomes empty.
fn remove_dotted_splits_from_inline(
    inline: &mut toml_edit::InlineTable,
    key: &str,
    skip_dots: usize,
) {
    for (idx, _) in key.match_indices('.').skip(skip_dots) {
        let (head, tail) = (&key[..idx], &key[idx + 1..]);
        let mut remove_head = false;
        if let Some(toml_edit::Value::InlineTable(sub)) = inline.get_mut(head) {
            remove_dotted_key_from_inline(sub, tail);
            if sub.is_empty() {
                remove_head = true;
            }
        }
        if remove_head {
            inline.remove(head);
        }
    }
}

/// Removes `key` from `table` under every TOML spelling: nested tables
/// (`[a.b]\nc = ...`), flat quoted keys (`"a.b.c" = ...`), quoted descendants
/// (`"a.b.c.d" = ...`), partially quoted paths (`[a]\n"b.c" = ...`), and inline
/// tables (`a = { b = ... }`).
fn remove_dotted_key_from_table(table: &mut toml_edit::Table, key: &str) {
    table.remove(key);
    remove_quoted_descendants_from_table(table, key);
    remove_dotted_splits_from_table(table, key, 0);
}

fn remove_dotted_key_from_inline(inline: &mut toml_edit::InlineTable, key: &str) {
    inline.remove(key);
    remove_quoted_descendants_from_inline(inline, key);
    remove_dotted_splits_from_inline(inline, key, 0);
}

/// Removes any quoted/flattened alternate spellings or quoted descendants of
/// `key` inside `table` (e.g. `"a.b"`, `"a.b.c"`, `[a]\n"b.c"`, or
/// `a = { "b.c" = ... }` when setting canonical nested `a.b`), while leaving
/// the canonical single-segment nested path untouched so [`set_keeping_decor`]
/// preserves its comments and formatting.
fn remove_alternate_quoted_spellings(table: &mut toml_edit::Table, key: &str) {
    remove_quoted_descendants_from_table(table, key);
    let Some((first, rest)) = key.split_once('.') else {
        return;
    };
    table.remove(key);
    // Remove any partially quoted prefixes like `"a.b"` -> `c`.
    remove_dotted_splits_from_table(table, key, 1);
    // Recurse down the canonical first segment (Table or InlineTable) for any
    // quoted remainder or quoted descendant like `[settings.a]\n"b.c" = ...`
    // or `[settings]\na = { "b.c" = ... }`.
    match table.get_mut(first) {
        Some(Item::Table(sub)) => remove_alternate_quoted_spellings(sub, rest),
        Some(Item::Value(toml_edit::Value::InlineTable(inline))) => {
            remove_alternate_quoted_spellings_inline(inline, rest);
        }
        _ => {}
    }
}

fn remove_alternate_quoted_spellings_inline(inline: &mut toml_edit::InlineTable, key: &str) {
    remove_quoted_descendants_from_inline(inline, key);
    let Some((first, rest)) = key.split_once('.') else {
        return;
    };
    inline.remove(key);
    remove_dotted_splits_from_inline(inline, key, 1);
    if let Some(toml_edit::Value::InlineTable(sub)) = inline.get_mut(first) {
        remove_alternate_quoted_spellings_inline(sub, rest);
    }
}

fn remove_key_from_section(document: &mut DocumentMut, table: &str, key: &str) {
    match document.get_mut(table) {
        Some(Item::Table(section)) => remove_dotted_key_from_table(section, key),
        Some(Item::Value(toml_edit::Value::InlineTable(inline))) => {
            remove_dotted_key_from_inline(inline, key);
        }
        _ => {}
    }
}

fn remove_alternate_spellings_from_section(document: &mut DocumentMut, table: &str, key: &str) {
    match document.get_mut(table) {
        Some(Item::Table(section)) => remove_alternate_quoted_spellings(section, key),
        Some(Item::Value(toml_edit::Value::InlineTable(inline))) => {
            remove_alternate_quoted_spellings_inline(inline, key);
        }
        _ => {}
    }
}

fn parse_document_for_key(text: &str, key: &str) -> Result<DocumentMut, SettingsError> {
    let invalid = |reason: String| SettingsError::Invalid {
        key: key.to_owned(),
        layer: None,
        reason,
    };
    if !is_valid_dotted_key(key) {
        return Err(invalid(if key.is_empty() {
            "an empty key".to_owned()
        } else {
            format!("`{key}` contains an empty segment")
        }));
    }
    text.parse()
        .map_err(|error: toml_edit::TomlError| invalid(error.message().to_owned()))
}

/// `text`, a settings file, with `key` set to `value` in its `table`
/// (`settings`, or an Operator policy's `lock` or `cap`), every other byte
/// kept: the other Product's entries, unknown ones and comments too
/// (ADRs 0087 and 0098).
///
/// For a clearable setting in `settings`, `Value::Null` explicitly clears the
/// key to `null` by removing it from `[settings]` and listing it in top-level
/// `clear = [...]`. For a non-clearable setting or another table (`lock`,
/// `cap`), `Value::Null` removes the key (use [`remove`] to remove a clearable
/// setting from both `[settings]` and `clear`).
///
/// # Errors
///
/// `setting_invalid` for text that does not parse, a malformed key, or a value
/// TOML cannot hold.
pub fn rewrite(text: &str, table: &str, key: &str, value: &Value) -> Result<String, SettingsError> {
    let invalid = |reason: String| SettingsError::Invalid {
        key: key.to_owned(),
        layer: None,
        reason,
    };
    let mut document = parse_document_for_key(text, key)?;
    if value.is_null() {
        if table == "settings" && keys::find(key).is_some_and(|found| found.setting.clearable) {
            remove_key_from_section(&mut document, "settings", key);
            ensure_in_clear_array(&mut document, key);
            return Ok(document.to_string());
        }
        remove_from_document(&mut document, table, key);
        return Ok(document.to_string());
    }
    if table == "settings" {
        remove_from_clear_array(&mut document, key);
    }
    remove_alternate_spellings_from_section(&mut document, table, key);
    let mut segments: Vec<&str> = std::iter::once(table).chain(key.split('.')).collect();
    let last = segments
        .pop()
        .ok_or_else(|| invalid("an empty key".to_owned()))?;
    let mut current = document.as_table_mut();
    for segment in segments {
        let entry = current.entry(segment).or_insert_with(|| {
            let mut table = toml_edit::Table::new();
            table.set_implicit(true);
            Item::Table(table)
        });
        if let Item::Value(toml_edit::Value::InlineTable(inline)) = entry {
            let mut expanded = std::mem::take(inline).into_table();
            expanded.set_implicit(true);
            *entry = Item::Table(expanded);
        }
        current = entry
            .as_table_mut()
            .ok_or_else(|| invalid(format!("`{segment}` is not a table")))?;
    }
    let written = toml_of(value).ok_or_else(|| invalid("TOML holds no `null`".to_owned()))?;
    set_keeping_decor(current, last, written);
    Ok(document.to_string())
}

/// `text`, a settings file, with `key` removed from `table` (and from top-level
/// `clear` when `table == "settings"`), keeping every other entry intact.
///
/// # Errors
///
/// `setting_invalid` for text that does not parse or an empty/malformed key.
pub fn remove(text: &str, table: &str, key: &str) -> Result<String, SettingsError> {
    let mut document = parse_document_for_key(text, key)?;
    remove_from_document(&mut document, table, key);
    Ok(document.to_string())
}

fn remove_from_document(document: &mut DocumentMut, table: &str, key: &str) {
    if table == "settings" {
        remove_from_clear_array(document, key);
    }
    remove_key_from_section(document, table, key);
}

/// `text`, a shared settings file (user configuration or an Operator
/// policy), with `key` set to `value` in its `table` as [`rewrite`] sets
/// it, written by an engine of `format` at the Product version `version`:
/// it records its format version, and raises the file's lowest minor to
/// the minor that added `key`, `added_in` (the Product major and minor the
/// catalog records), when that is its own major's (ADR 0098).
///
/// # Errors
///
/// As [`rewrite`], and `setting_invalid` for a `version` or
/// `lowest_minor` that does not read.
pub fn set(
    text: &str,
    table: &str,
    key: &str,
    value: &Value,
    format: &'static Format,
    version: &ProductVersion,
    added_in: ProtocolVersion,
) -> Result<String, SettingsError> {
    let rewritten = rewrite(text, table, key, value)?;
    let invalid = |reason: String| SettingsError::Invalid {
        key: format.name.to_owned(),
        layer: None,
        reason,
    };
    let mut document: DocumentMut = rewritten
        .parse()
        .map_err(|error: toml_edit::TomlError| invalid(error.message().to_owned()))?;
    let opener = Opener::new(format, version.major_minor());
    let found = Marker {
        version: match document.get("version").and_then(Item::as_str) {
            Some(version) => version
                .parse()
                .map_err(|_| invalid(format!("`{version}` is no `major.minor` version")))?,
            None => format.version,
        },
        lowest_minor: match document.get(LOWEST_MINOR_KEY) {
            None => 0,
            Some(item) => item
                .as_integer()
                .and_then(|minor| u16::try_from(minor).ok())
                .ok_or_else(|| invalid(format!("`{LOWEST_MINOR_KEY}` is no minor")))?,
        },
    };
    let marked = opener.written(found, Some(added_in));
    if marked.version != found.version {
        set_keeping_decor(
            document.as_table_mut(),
            "version",
            toml_edit::Value::from(marked.version.to_string()),
        );
    }
    if marked.lowest_minor != found.lowest_minor {
        set_keeping_decor(
            document.as_table_mut(),
            LOWEST_MINOR_KEY,
            toml_edit::Value::from(i64::from(marked.lowest_minor)),
        );
    }
    Ok(document.to_string())
}

/// Sets `key` of `table` to `value`, keeping its decor, the comments and
/// spaces around it, when it has one.
fn set_keeping_decor(table: &mut toml_edit::Table, key: &str, value: toml_edit::Value) {
    match table.get_mut(key).and_then(Item::as_value_mut) {
        Some(existing) => {
            let decor = existing.decor().clone();
            *existing = value;
            *existing.decor_mut() = decor;
        }
        None => {
            table.insert(key, Item::Value(value));
        }
    }
}

fn toml_of(value: &Value) -> Option<toml_edit::Value> {
    Some(match value {
        Value::Null => return None,
        Value::Bool(boolean) => toml_edit::Value::from(*boolean),
        Value::Number(number) => match number.as_i64() {
            Some(integer) => toml_edit::Value::from(integer),
            None => toml_edit::Value::from(number.as_f64()?),
        },
        Value::String(text) => toml_edit::Value::from(text.as_str()),
        Value::Array(items) => {
            let mut array = toml_edit::Array::new();
            for item in items {
                array.push(toml_of(item)?);
            }
            toml_edit::Value::Array(array)
        }
        Value::Object(entries) => {
            let mut table = toml_edit::InlineTable::new();
            for (name, entry) in entries {
                table.insert(name, toml_of(entry)?);
            }
            toml_edit::Value::InlineTable(table)
        }
    })
}
