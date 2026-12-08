//! What both settings files' corpus writers share (ADR 0066): a file that
//! sets every key of either Product in each of its tables, each to a sample
//! value of its kind, written through the engine's own rewrite and read
//! back through its own reader, so the set covers every key the schema
//! holds and is a file the engine reads.

use goodfetch_engine::settings::{LOWEST_MINOR_KEY, rewrite};
use goodfetch_protocol::catalog::{Setting, ValueKind};
use goodfetch_protocol::entries::MODULES;
use goodfetch_protocol::model::AI_PROVIDERS;
use serde_json::{Value, json};

/// The key of a table's one entry in a sample.
const MAP_KEY: &str = "example.test";

/// The key of a table's one entry for `setting`: `ai.providers` keys are
/// provider names (`is_valid_provider_name`, no dots), while other maps use
/// a host-like key (`example.test`).
fn map_key_for(setting: &Setting) -> &'static str {
    if setting.name == AI_PROVIDERS.name {
        "example"
    } else {
        MAP_KEY
    }
}

/// A value of `kind`, with an entry in each list and table.
fn sample(kind: &ValueKind, map_key: &str) -> Value {
    match kind {
        ValueKind::Boolean => json!(true),
        ValueKind::Count | ValueKind::CountUpTo(_) | ValueKind::CountFromOne => json!(4),
        ValueKind::Duration => json!(30_000),
        ValueKind::Text => json!("example"),
        ValueKind::Choice(words) => json!(words.first().copied().unwrap_or_default()),
        ValueKind::Price => json!("0.05 USD"),
        ValueKind::Address => json!("127.0.0.1"),
        ValueKind::List(kind) => json!([sample(kind, map_key)]),
        ValueKind::Map(kind) => json!({ map_key: sample(kind, map_key) }),
        ValueKind::Optional(kind) => sample(kind, map_key),
        ValueKind::SecretReference => json!("env:EXAMPLE"),
        ValueKind::Shape(shape) => (shape.examples)().into_iter().next().unwrap_or(Value::Null),
    }
}

/// Further files of version `0.1`, one for each example of a shaped key
/// `holds` accepts past its first, or of the shape a table of that key
/// maps to, each setting that key alone in `table`, so that every field of
/// the shape is given in some file: each named by the table, the key and
/// the example's place, from 2.
pub(crate) fn shaped_examples(table: &str, holds: Holds) -> Vec<(String, String)> {
    shaped_examples_under(table, None, holds)
}

/// Same as [`shaped_examples`], nesting each key under `prefix` inside `table`
/// (such as `group_member` -> `member-a.<key>`).
pub(crate) fn shaped_examples_under(
    table: &str,
    prefix: Option<&str>,
    holds: Holds,
) -> Vec<(String, String)> {
    let header = format!("version = \"0.1\"\n{LOWEST_MINOR_KEY} = 0\n");
    MODULES
        .iter()
        .flat_map(|entries| entries.settings)
        .filter(|setting| holds(setting))
        .filter_map(|setting| match setting.kind {
            ValueKind::Shape(shape) => Some((setting, (shape.examples)())),
            ValueKind::Map(ValueKind::Shape(shape)) => {
                let map_key = map_key_for(setting);
                Some((
                    setting,
                    (shape.examples)()
                        .into_iter()
                        .map(|example| json!({ map_key: example }))
                        .collect(),
                ))
            }
            ValueKind::List(ValueKind::Shape(shape)) => Some((
                setting,
                (shape.examples)()
                    .into_iter()
                    .map(|example| json!([example]))
                    .collect(),
            )),
            _ => None,
        })
        .flat_map(|(setting, examples)| {
            let header = header.clone();
            let key = match prefix {
                Some(p) => format!("{p}.{}", setting.name),
                None => setting.name.to_owned(),
            };
            let file_prefix = match prefix {
                Some(p) => format!("{table}-{p}"),
                None => table.to_owned(),
            };
            examples
                .into_iter()
                .zip(1_usize..)
                .skip(1)
                .map(move |(example, place)| {
                    let text = rewrite(&header, table, &key, &example)
                        .expect("invariant: an example value is one TOML holds");
                    (format!("{file_prefix}-{}-{place}", setting.name), text)
                })
        })
        .collect()
}

/// Which keys a table of the file holds.
pub(crate) type Holds = fn(&Setting) -> bool;

/// The text of a file of version `0.1`, which every minor of its major can
/// use (ADR 0098), with each key `holds` accepts set in each of `tables`.
pub(crate) fn every_key(tables: &[(&str, Holds)]) -> String {
    let mut text = format!("version = \"0.1\"\n{LOWEST_MINOR_KEY} = 0\n");
    for (table, holds) in tables {
        text = add_keys(text, table, None, *holds);
    }
    text
}

/// Appends every key `holds` accepts into `table` (optionally under `prefix`).
pub(crate) fn add_keys(
    mut text: String,
    table: &str,
    prefix: Option<&str>,
    holds: Holds,
) -> String {
    for setting in MODULES
        .iter()
        .flat_map(|entries| entries.settings)
        .filter(|setting| holds(setting))
    {
        let key = match prefix {
            Some(p) => format!("{p}.{}", setting.name),
            None => setting.name.to_owned(),
        };
        text = rewrite(
            &text,
            table,
            &key,
            &sample(&setting.kind, map_key_for(setting)),
        )
        .expect("invariant: a sample value is one TOML holds");
    }
    text
}
