//! Bounded sequence collection for `EngineLink` (`run.records` Record caps and
//! `export.stream` collection-time Base64 byte caps; ADRs 0024, 0038, 0055,
//! 0087; spec #5112, ticket #5120).
//!
//! Respects `crates/goodfetch-mcp/modules.toml` (`engine = ["sync"]`) and
//! names no Foxhound types (ADR 0087).

use goodfetch_protocol::jsonrpc::ErrorObject;
use serde_json::{Map, Value, json};

use super::admission::{connection_closed_error, invalid_params_error};
use super::{CHUNK_NOTIFICATION, RECORD_NOTIFICATION};

/// Wire-level sequence collection mode attached to an admitted call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SequenceSpec {
    /// Collects unwrapped `$/record` payloads up to `max_records`.
    Records { max_records: usize },
    /// Decodes `$/chunk` Base64 payloads directly into one byte buffer up to
    /// `max_bytes`.
    ExportBytes { max_bytes: u64 },
}

/// Actor action returned by [`SequenceCollector::ingest`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SequenceAction {
    /// Notification did not belong to this collector or local cancellation was
    /// already triggered; send no credit and no cancel.
    Ignore,
    /// Item was accepted; grant one replenishment credit.
    GrantCredit,
    /// Collector hit a cap or decode error; emit `$/cancel` once and stop
    /// granting credits.
    Cancel,
}

/// Typed terminal outcome produced by the engine actor for unary and sequence
/// calls.
#[derive(Debug)]
pub(super) enum CallOutcome {
    Unary(Value),
    Records(Value),
    ExportBytes(Vec<u8>),
}

impl CallOutcome {
    /// Consumes a unary or `run.records` JSON outcome without panicking.
    pub(super) fn into_value(self) -> Result<Value, ErrorObject> {
        match self {
            Self::Unary(value) | Self::Records(value) => Ok(value),
            Self::ExportBytes(_) => Err(connection_closed_error(
                "Unexpected export byte outcome for JSON call.",
            )),
        }
    }

    /// Consumes an `export.stream` byte outcome without panicking.
    pub(super) fn into_export_bytes(self) -> Result<Vec<u8>, ErrorObject> {
        match self {
            Self::ExportBytes(bytes) => Ok(bytes),
            Self::Unary(_) | Self::Records(_) => Err(connection_closed_error(
                "Unexpected JSON outcome for export stream.",
            )),
        }
    }
}

/// Per-call bounded sequence collector owned by the correlation actor.
pub(super) enum SequenceCollector {
    Records {
        max_records: usize,
        records: Vec<Value>,
        received_any: bool,
        truncated: bool,
    },
    ExportBytes {
        max_bytes: u64,
        bytes: Vec<u8>,
        received_any: bool,
        error: Option<ErrorObject>,
    },
}

impl SequenceCollector {
    /// Constructs a fresh collector for `spec`.
    pub(super) const fn new(spec: SequenceSpec) -> Self {
        match spec {
            SequenceSpec::Records { max_records } => Self::Records {
                max_records,
                records: Vec::new(),
                received_any: false,
                truncated: false,
            },
            SequenceSpec::ExportBytes { max_bytes } => Self::ExportBytes {
                max_bytes,
                bytes: Vec::new(),
                received_any: false,
                error: None,
            },
        }
    }

    /// Returns `true` once at least one matching sequence item notification
    /// (`$/record` or `$/chunk`) has been observed for this call.
    pub(super) const fn received_any(&self) -> bool {
        match self {
            Self::Records { received_any, .. } | Self::ExportBytes { received_any, .. } => {
                *received_any
            }
        }
    }

    /// Returns `true` once the collector itself has triggered local
    /// cancellation (Record cap truncation, Export byte cap, or Base64 error).
    pub(super) const fn locally_cancelled(&self) -> bool {
        match self {
            Self::Records { truncated, .. } => *truncated,
            Self::ExportBytes { error, .. } => error.is_some(),
        }
    }

    /// Ingests one inbound sequence notification for this call.
    pub(super) fn ingest(&mut self, method: &str, mut params: Value) -> SequenceAction {
        match self {
            Self::Records {
                max_records,
                records,
                received_any,
                truncated,
            } => {
                if method != RECORD_NOTIFICATION {
                    return SequenceAction::Ignore;
                }
                *received_any = true;
                if *truncated {
                    return SequenceAction::Ignore;
                }
                if records.len() < *max_records {
                    let record = params
                        .as_object_mut()
                        .and_then(|map| map.remove("record"))
                        .unwrap_or(params);
                    records.push(record);
                    SequenceAction::GrantCredit
                } else {
                    *truncated = true;
                    SequenceAction::Cancel
                }
            }
            Self::ExportBytes {
                max_bytes,
                bytes,
                received_any,
                error,
            } => {
                if method != CHUNK_NOTIFICATION {
                    return SequenceAction::Ignore;
                }
                *received_any = true;
                if error.is_some() {
                    return SequenceAction::Ignore;
                }
                let Some(data) = params.get("data").and_then(Value::as_str) else {
                    return SequenceAction::GrantCredit;
                };
                match data_encoding::BASE64.decode(data.as_bytes()) {
                    Ok(decoded) => {
                        let next_len = u64::try_from(bytes.len().saturating_add(decoded.len()))
                            .unwrap_or(u64::MAX);
                        if next_len > *max_bytes {
                            *bytes = Vec::new();
                            *error = Some(invalid_params_error(
                                format!(
                                    "Export exceeds MCP resource size cap ({max_bytes} bytes)."
                                ),
                                None,
                            ));
                            SequenceAction::Cancel
                        } else {
                            bytes.extend_from_slice(&decoded);
                            SequenceAction::GrantCredit
                        }
                    }
                    Err(err) => {
                        *bytes = Vec::new();
                        *error = Some(connection_closed_error(&format!(
                            "invalid base64 in export chunk: {err}"
                        )));
                        SequenceAction::Cancel
                    }
                }
            }
        }
    }

    /// Settles a normal `Message::Response` (including one that raced ahead of
    /// collector-initiated `$/cancel`).
    pub(super) fn finish_response(self, result: Value) -> Result<CallOutcome, ErrorObject> {
        match self {
            Self::Records {
                records, truncated, ..
            } => {
                let mut object = into_result_object(result);
                if truncated {
                    write_truncated_records(&mut object, records);
                } else if !object.contains_key("records") {
                    if !object.contains_key("count") {
                        object.insert("count".to_owned(), json!(records.len()));
                    }
                    object.insert("records".to_owned(), Value::Array(records));
                }
                Ok(CallOutcome::Records(Value::Object(object)))
            }
            Self::ExportBytes { bytes, error, .. } => match error {
                Some(err) => Err(err),
                None => Ok(CallOutcome::ExportBytes(bytes)),
            },
        }
    }

    /// Settles an engine `Message::Error(call_cancelled)` when the collector
    /// itself initiated cancellation (and the caller did not cancel first).
    /// Returns `None` if no local collector cancellation occurred.
    pub(super) fn finish_cancelled(self) -> Option<Result<CallOutcome, ErrorObject>> {
        match self {
            Self::Records {
                records,
                truncated: true,
                ..
            } => {
                let mut object = Map::new();
                write_truncated_records(&mut object, records);
                Some(Ok(CallOutcome::Records(Value::Object(object))))
            }
            Self::Records {
                truncated: false, ..
            } => None,
            Self::ExportBytes { error, .. } => error.map(Err),
        }
    }
}

fn into_result_object(result: Value) -> Map<String, Value> {
    match result {
        Value::Object(map) => map,
        other => {
            let mut map = Map::new();
            map.insert("result".to_owned(), other);
            map
        }
    }
}

fn write_truncated_records(object: &mut Map<String, Value>, records: Vec<Value>) {
    object.insert("count".to_owned(), json!(records.len()));
    match last_record_number(&records) {
        Some(last) => {
            object.insert("last".to_owned(), json!(last));
        }
        None => {
            object.remove("last");
        }
    }
    object.insert("records".to_owned(), Value::Array(records));
    object.insert("truncated".to_owned(), Value::Bool(true));
}

fn last_record_number(records: &[Value]) -> Option<u64> {
    records
        .last()
        .and_then(|record| record.get("number"))
        .and_then(Value::as_u64)
}
