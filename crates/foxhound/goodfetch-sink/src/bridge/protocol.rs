//! Airbyte destination and Singer target JSONL wire framing for Bridge Sinks
//! (ADR 0026).
//!
//! Every Record delivered through either protocol carries Goodfetch's delivery
//! ID (`_goodfetch_delivery_id`) and run epoch (`_goodfetch_run_epoch`), with
//! `_goodfetch_delivery_id` declared as primary key so retrying the same
//! delivery lands cleanly.

use std::str::FromStr as _;

use goodfetch_protocol::foxhound::sink::WriteMode;
use serde_json::{Map, Value, json};

use crate::contract::Batch;

/// Field carrying ADR 0008's delivery ID inside each Airbyte/Singer record.
pub(crate) const DELIVERY_ID_FIELD: &str = "_goodfetch_delivery_id";
/// Field carrying ADR 0008's run epoch inside each Airbyte/Singer record.
pub(crate) const RUN_EPOCH_FIELD: &str = "_goodfetch_run_epoch";
/// Field carrying the Dataset record number inside each Airbyte/Singer record.
pub(crate) const RECORD_NUMBER_FIELD: &str = "_goodfetch_record_number";

/// Which Bridge Sink wire protocol the container speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgeProtocol {
    /// Airbyte Destination Protocol (`check` / `write` with JSONL messages).
    Airbyte,
    /// Singer Target Protocol (`SCHEMA` / `RECORD` / `STATE` JSONL on stdin).
    Singer,
}

/// Builds an Airbyte `ConfiguredAirbyteCatalog` JSON document for one batch's
/// Dataset stream, declaring [`DELIVERY_ID_FIELD`] as primary key (ADR 0026).
#[must_use]
pub(crate) fn airbyte_catalog(
    dataset: &str,
    mode: WriteMode,
    key_fields: Option<&[String]>,
) -> Value {
    let destination_sync_mode = match mode {
        WriteMode::Append | WriteMode::History => "append",
        WriteMode::Upsert | WriteMode::InsertOnly => "append_dedup",
        WriteMode::Replace => "overwrite",
    };
    let mut primary_key: Vec<Vec<String>> = vec![vec![DELIVERY_ID_FIELD.to_owned()]];
    if let Some(fields) = key_fields {
        for field in fields {
            if field != DELIVERY_ID_FIELD {
                primary_key.push(vec![field.clone()]);
            }
        }
    }
    json!({
        "streams": [{
            "stream": {
                "name": dataset,
                "json_schema": {
                    "type": "object",
                    "additionalProperties": true,
                },
                "supported_sync_modes": ["full_refresh", "incremental"],
            },
            "sync_mode": "incremental",
            "destination_sync_mode": destination_sync_mode,
            "primary_key": primary_key,
        }]
    })
}

/// Encodes `batch` into Airbyte destination JSONL lines (`RECORD` messages
/// followed by one `STATE` message carrying the delivery ID and run epoch).
#[must_use]
pub(crate) fn encode_airbyte_batch(batch: &Batch) -> String {
    let mut out = String::new();
    for record in batch.records.iter() {
        let emitted_at = millis_from_rfc3339(&record.committed_at);
        let data = enrich_record(
            &record.value,
            record.delivery_id.as_str(),
            batch.run.run_epoch,
            record.number,
        );
        let message = json!({
            "type": "RECORD",
            "record": {
                "stream": batch.dataset,
                "data": data,
                "emitted_at": emitted_at,
            }
        });
        out.push_str(&message.to_string());
        out.push('\n');
    }
    let last_delivery_id = batch
        .records
        .last()
        .map_or("", |record| record.delivery_id.as_str());
    let state = json!({
        "type": "STATE",
        "state": {
            "type": "GLOBAL",
            "data": {
                "dataset": batch.dataset,
                "delivery_id": last_delivery_id,
                "run_epoch": batch.run.run_epoch,
            }
        }
    });
    out.push_str(&state.to_string());
    out.push('\n');
    out
}

/// Encodes `batch` into Singer target JSONL lines (`SCHEMA`, `RECORD`s, then
/// `STATE` carrying the delivery ID and run epoch).
#[must_use]
pub(crate) fn encode_singer_batch(batch: &Batch, key_fields: Option<&[String]>) -> String {
    let mut out = String::new();
    let mut key_properties = vec![DELIVERY_ID_FIELD.to_owned()];
    if let Some(fields) = key_fields {
        for field in fields {
            if !key_properties.contains(field) {
                key_properties.push(field.clone());
            }
        }
    }
    let schema = json!({
        "type": "SCHEMA",
        "stream": batch.dataset,
        "schema": {
            "type": "object",
            "additionalProperties": true,
        },
        "key_properties": key_properties,
    });
    out.push_str(&schema.to_string());
    out.push('\n');

    for record in batch.records.iter() {
        let data = enrich_record(
            &record.value,
            record.delivery_id.as_str(),
            batch.run.run_epoch,
            record.number,
        );
        let message = json!({
            "type": "RECORD",
            "stream": batch.dataset,
            "record": data,
        });
        out.push_str(&message.to_string());
        out.push('\n');
    }
    let last_delivery_id = batch
        .records
        .last()
        .map_or("", |record| record.delivery_id.as_str());
    let state = json!({
        "type": "STATE",
        "value": {
            "dataset": batch.dataset,
            "delivery_id": last_delivery_id,
            "run_epoch": batch.run.run_epoch,
        }
    });
    out.push_str(&state.to_string());
    out.push('\n');
    out
}

/// Encodes a probe-only Singer `STATE` handshake carrying the run epoch.
#[must_use]
pub(crate) fn encode_singer_probe(run_id: &str, run_epoch: u64) -> String {
    let state = json!({
        "type": "STATE",
        "value": {
            "probe": true,
            "run_id": run_id,
            "run_epoch": run_epoch,
        }
    });
    format!("{state}\n")
}

/// Outcome parsed from an Airbyte `check` stdout stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AirbyteCheckOutcome {
    /// `CONNECTION_STATUS` reported `SUCCEEDED`.
    Succeeded,
    /// `CONNECTION_STATUS` reported `FAILED` with a message.
    Failed(String),
    /// No `CONNECTION_STATUS` message appeared on stdout.
    MissingStatus,
}

/// Parses stdout lines of an Airbyte `check` invocation.
#[must_use]
pub(crate) fn parse_airbyte_check(stdout: &str) -> AirbyteCheckOutcome {
    for line in stdout.lines().filter(|line| !line.trim().is_empty()) {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) == Some("CONNECTION_STATUS") {
            let status = value
                .pointer("/connectionStatus/status")
                .and_then(Value::as_str);
            return match status {
                Some("SUCCEEDED") => AirbyteCheckOutcome::Succeeded,
                Some("FAILED") => {
                    let message = value
                        .pointer("/connectionStatus/message")
                        .and_then(Value::as_str)
                        .unwrap_or("Airbyte destination check failed")
                        .to_owned();
                    AirbyteCheckOutcome::Failed(message)
                }
                _ => AirbyteCheckOutcome::Failed(
                    "Airbyte destination returned an invalid CONNECTION_STATUS".to_owned(),
                ),
            };
        }
    }
    AirbyteCheckOutcome::MissingStatus
}

/// Outcome parsed from an Airbyte `write` stdout stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AirbyteWriteOutcome {
    /// A `STATE` message confirmed the batch was flushed.
    StateConfirmed,
    /// A `TRACE` `ERROR` message reported a connector failure.
    ErrorTrace(String),
    /// The container exited cleanly without emitting a `STATE` confirmation.
    MissingState,
}

/// Parses stdout lines of an Airbyte `write` invocation.
#[must_use]
pub(crate) fn parse_airbyte_write(stdout: &str) -> AirbyteWriteOutcome {
    let mut confirmed = false;
    for line in stdout.lines().filter(|line| !line.trim().is_empty()) {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match value.get("type").and_then(Value::as_str) {
            Some("STATE") => confirmed = true,
            Some("TRACE")
                if value.pointer("/trace/type").and_then(Value::as_str) == Some("ERROR") =>
            {
                let message = value
                    .pointer("/trace/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("Airbyte destination emitted an error trace")
                    .to_owned();
                return AirbyteWriteOutcome::ErrorTrace(message);
            }
            _ => {}
        }
    }
    if confirmed {
        AirbyteWriteOutcome::StateConfirmed
    } else {
        AirbyteWriteOutcome::MissingState
    }
}

/// Whether Singer target stdout emitted a JSON state line confirming flush.
#[must_use]
pub(crate) fn singer_state_confirmed(stdout: &str, expected_delivery_id: Option<&str>) -> bool {
    stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .any(|line| {
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                return false;
            };
            if !value.is_object() {
                return false;
            }
            match expected_delivery_id {
                Some(delivery_id) => {
                    value.get("delivery_id").and_then(Value::as_str) == Some(delivery_id)
                        || value.pointer("/value/delivery_id").and_then(Value::as_str)
                            == Some(delivery_id)
                }
                None => true,
            }
        })
}

fn enrich_record(value: &Value, delivery_id: &str, run_epoch: u64, number: u64) -> Value {
    let mut object = match value {
        Value::Object(map) => map.clone(),
        other => {
            let mut map = Map::new();
            map.insert("value".to_owned(), other.clone());
            map
        }
    };
    object.insert(
        DELIVERY_ID_FIELD.to_owned(),
        Value::String(delivery_id.to_owned()),
    );
    object.insert(RUN_EPOCH_FIELD.to_owned(), json!(run_epoch));
    object.insert(RECORD_NUMBER_FIELD.to_owned(), json!(number));
    Value::Object(object)
}

fn millis_from_rfc3339(committed_at: &str) -> i64 {
    jiff::Timestamp::from_str(committed_at).map_or(0, jiff::Timestamp::as_millisecond)
}
