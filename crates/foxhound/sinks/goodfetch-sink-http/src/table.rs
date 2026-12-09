//! Shared table/row helpers for table and notes Sink processes
//! (`google_sheets`, `airtable`, `notion`; ADR 0026; issue 1187).
//!
//! Provides canonical system column names, key serialization, optional dotted
//! flattening, lossless UTF-8 value conversion (preserving Unicode byte for
//! byte without normalization), and dlt-style schema contract enforcement
//! (`evolve`, `freeze`, `discard_row`, `discard_value`).

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_protocol::foxhound::sink::{
    SchemaContract, SinkPluginDeliverParams, SinkPluginRecord, WriteMode,
};
use serde_json::{Map, Value};

use crate::config::SchemaEnvConfig;

/// System column names required by ADR 0026.
pub const COL_DELIVERY_ID: &str = "_goodfetch_delivery_id";
/// Dataset name column.
pub const COL_DATASET: &str = "_goodfetch_dataset";
/// 1-based committed Record number column.
pub const COL_RECORD_NUMBER: &str = "_goodfetch_record_number";
/// Run ID column.
pub const COL_RUN_ID: &str = "_goodfetch_run_id";
/// Run epoch column.
pub const COL_RUN_EPOCH: &str = "_goodfetch_run_epoch";
/// Commit timestamp column (RFC 3339 UTC).
pub const COL_COMMITTED_AT: &str = "_goodfetch_committed_at";
/// Canonical key column (`"<dataset>:<json-array>"` or `""` under `append`).
pub const COL_KEY: &str = "_goodfetch_key";
/// Metadata column for nulled/truncated annotations.
pub const COL_META: &str = "_goodfetch_meta";
/// History valid-from timestamp column.
pub const COL_VALID_FROM: &str = "_goodfetch_valid_from";
/// History valid-to timestamp column (empty string / null when current).
pub const COL_VALID_TO: &str = "_goodfetch_valid_to";
/// Soft-delete marker column.
pub const COL_DELETED: &str = "_goodfetch_deleted";

/// Base system columns present on every table/notes row.
pub const BASE_SYSTEM_COLUMNS: [&str; 7] = [
    COL_DELIVERY_ID,
    COL_DATASET,
    COL_RECORD_NUMBER,
    COL_RUN_ID,
    COL_RUN_EPOCH,
    COL_COMMITTED_AT,
    COL_KEY,
];

/// Encodes a Record's key values (scoped by Dataset) into the canonical
/// `_goodfetch_key` string, returning `None` when `key` is absent or empty.
#[must_use]
pub fn encode_record_key(dataset: &str, record: &SinkPluginRecord) -> Option<String> {
    let key = record.key.as_ref()?;
    if key.is_empty() {
        return None;
    }
    let encoded = serde_json::to_string(key).expect("invariant: JSON values serialize");
    Some(format!("{dataset}:{encoded}"))
}

/// Flattens a JSON object into a `BTreeMap<String, Value>`, optionally
/// flattening nested JSON objects into dotted keys when `flatten` is true.
#[must_use]
pub fn extract_user_fields(value: &Value, flatten: bool) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                if flatten {
                    flatten_into(k, v, &mut out);
                } else {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
        other => {
            out.insert("value".to_owned(), other.clone());
        }
    }
    out
}

fn flatten_into(prefix: &str, value: &Value, out: &mut BTreeMap<String, Value>) {
    match value {
        Value::Object(map) if !map.is_empty() => {
            for (k, v) in map {
                let next = format!("{prefix}.{k}");
                flatten_into(&next, v, out);
            }
        }
        other => {
            out.insert(prefix.to_owned(), other.clone());
        }
    }
}

/// Result of applying a [`SchemaContract`] to one Record's fields against a
/// known column set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContractOutcome {
    /// Deliver the row with these fields (and newly evolved columns, if any).
    Accept {
        /// Accepted user fields.
        fields: BTreeMap<String, Value>,
        /// Any new columns introduced under `evolve`.
        added_columns: Vec<String>,
    },
    /// Drop the entire Record silently (`discard_row`).
    DiscardRow,
    /// Reject the Record to dead letters (`freeze`).
    Reject(String),
}

/// Applies `schema.contract` to `fields` against `existing_columns` (if
/// non-empty).
#[must_use]
pub fn apply_schema_contract(
    schema: SchemaEnvConfig,
    existing_columns: &BTreeSet<String>,
    mut fields: BTreeMap<String, Value>,
) -> ContractOutcome {
    if existing_columns.is_empty() {
        let added: Vec<String> = fields.keys().cloned().collect();
        return ContractOutcome::Accept {
            fields,
            added_columns: added,
        };
    }
    let unknown: Vec<String> = fields
        .keys()
        .filter(|k| !existing_columns.contains(*k))
        .cloned()
        .collect();
    if unknown.is_empty() {
        return ContractOutcome::Accept {
            fields,
            added_columns: Vec::new(),
        };
    }
    match schema.contract {
        SchemaContract::Evolve => ContractOutcome::Accept {
            fields,
            added_columns: unknown,
        },
        SchemaContract::Freeze => ContractOutcome::Reject(format!(
            "schema contract `freeze` rejected unknown field(s): {}",
            unknown.join(", ")
        )),
        SchemaContract::DiscardRow => ContractOutcome::DiscardRow,
        SchemaContract::DiscardValue => {
            for key in unknown {
                fields.remove(&key);
            }
            ContractOutcome::Accept {
                fields,
                added_columns: Vec::new(),
            }
        }
    }
}

/// Builds a complete row map containing ADR 0026 system columns plus user
/// fields.
#[must_use]
pub fn build_row_map(
    params: &SinkPluginDeliverParams,
    record: &SinkPluginRecord,
    user_fields: &BTreeMap<String, Value>,
) -> Map<String, Value> {
    let mut row = Map::new();
    row.insert(
        COL_DELIVERY_ID.to_owned(),
        Value::String(record.delivery_id.clone()),
    );
    row.insert(
        COL_DATASET.to_owned(),
        Value::String(params.dataset.clone()),
    );
    row.insert(COL_RECORD_NUMBER.to_owned(), Value::from(record.number));
    row.insert(COL_RUN_ID.to_owned(), Value::String(params.run_id.clone()));
    row.insert(COL_RUN_EPOCH.to_owned(), Value::from(params.run_epoch));
    row.insert(
        COL_COMMITTED_AT.to_owned(),
        Value::String(record.committed_at.clone()),
    );
    row.insert(
        COL_KEY.to_owned(),
        Value::String(encode_record_key(&params.dataset, record).unwrap_or_default()),
    );
    if params.write_mode == WriteMode::History {
        row.insert(
            COL_VALID_FROM.to_owned(),
            Value::String(record.committed_at.clone()),
        );
        row.insert(COL_VALID_TO.to_owned(), Value::String(String::new()));
    }
    for (k, v) in user_fields {
        row.insert(k.clone(), v.clone());
    }
    row
}

/// Converts a JSON value to a lossless UTF-8 string cell without normalizing
/// or escaping strings (ADR 0067 & ADR 0119).
#[must_use]
pub fn value_to_cell_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Array(_) | Value::Object(_) => {
            serde_json::to_string(value).expect("invariant: JSON value serializes")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use goodfetch_protocol::foxhound::sink::SchemaContract;
    use serde_json::json;

    use super::{
        ContractOutcome, apply_schema_contract, extract_user_fields, value_to_cell_string,
    };
    use crate::config::SchemaEnvConfig;

    #[test]
    fn flattens_nested_objects_and_preserves_unicode_verbatim() {
        let val = json!({
            "title": "café \u{200d} 👩🏽‍🔬 e\u{0301}",
            "nested": { "price": 42, "currency": "EUR" }
        });
        let fields = extract_user_fields(&val, true);
        assert_eq!(
            value_to_cell_string(&fields["title"]).as_bytes(),
            "café \u{200d} 👩🏽‍🔬 e\u{0301}".as_bytes()
        );
        assert_eq!(fields["nested.price"], json!(42));
        assert_eq!(fields["nested.currency"], json!("EUR"));
    }

    #[test]
    fn enforces_freeze_discard_row_and_discard_value_contracts() {
        let existing: BTreeSet<String> = ["sku".to_owned()].into_iter().collect();
        let fields = extract_user_fields(&json!({ "sku": "A1", "extra": 9 }), false);

        assert!(matches!(
            apply_schema_contract(
                SchemaEnvConfig {
                    contract: SchemaContract::Freeze,
                    flatten: false,
                },
                &existing,
                fields.clone()
            ),
            ContractOutcome::Reject(_)
        ));
        assert_eq!(
            apply_schema_contract(
                SchemaEnvConfig {
                    contract: SchemaContract::DiscardRow,
                    flatten: false,
                },
                &existing,
                fields.clone()
            ),
            ContractOutcome::DiscardRow
        );
        let ContractOutcome::Accept {
            fields: kept,
            added_columns,
        } = apply_schema_contract(
            SchemaEnvConfig {
                contract: SchemaContract::DiscardValue,
                flatten: false,
            },
            &existing,
            fields,
        )
        else {
            panic!("expected Accept");
        };
        assert!(added_columns.is_empty());
        assert_eq!(kept.len(), 1);
        assert_eq!(kept["sku"], json!("A1"));
    }
}
