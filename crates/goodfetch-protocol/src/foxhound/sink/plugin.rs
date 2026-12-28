//! The Sink Plugin kind's `sink.*` method group, wire types, Error codes, and
//! framing fuzz entry (ADRs 0008, 0026, 0033, 0104 and 0129; spec #597,
//! issue 1129).

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{ARRIVED_IN, GuaranteeClass, SINKS, WriteMode};
use crate::catalog::{
    ErrorCodeDefinition, ErrorGroup, PluginKind, PluginMethod, Stability, schema_of,
};
use crate::plugin::PluginKindName;

/// The Sink Plugin kind's wire name (ADRs 0026, 0033 and 0104).
pub const SINK_KIND: PluginKindName = PluginKindName::from_static("sink");

/// The Sink Plugin method that probes destination reachability, Guarantee
/// class and per-Dataset watermarks (ADRs 0026 and 0033).
pub const SINK_PLUGIN_PROBE: &str = "sink.probe";

/// The Sink Plugin method that delivers one commit-ordered Record batch
/// (ADRs 0008, 0026, 0033 and 0104).
pub const SINK_PLUGIN_DELIVER: &str = "sink.deliver";

/// The Sink Plugin method that finalises delivery at the end of a Run
/// (such as swapping a `replace` staging target; ADRs 0026 and 0033).
pub const SINK_PLUGIN_FINISH: &str = "sink.finish";

/// One committed Record handed to a Sink Plugin or SDK handler inside
/// [`SinkPluginDeliverParams`] (ADRs 0008, 0026 and 0104).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SinkPluginRecord {
    /// Its deterministic delivery ID (`<run_id>/<sink>/<dataset>/<number>`),
    /// identical across retries and Run copies (ADR 0008).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub delivery_id: String,
    /// Its 1-based commit number in its Dataset.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub number: u64,
    /// When it was committed, RFC 3339 in UTC.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub committed_at: String,
    /// The committed Record value.
    #[serde(deserialize_with = "crate::jsonrpc::deserialize_plain_value")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub value: Value,
    /// Under a keyed write mode, the values of its key fields in order; absent
    /// under `append`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::jsonrpc::deserialize_option_plain_values"
    )]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub key: Option<Vec<Value>>,
}

/// What `sink.probe` hands a Sink Plugin or SDK handler (ADRs 0026 and 0033).
/// Fields a newer engine adds are ignored by the receiver (ADRs 0077 and 0082).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SinkPluginProbeParams {
    /// The Run's ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: String,
    /// The run epoch of this copy of the Run (ADR 0003).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_epoch: u64,
    /// The Sink's write mode (`append`, `upsert`, `insert_only`, `replace` or
    /// `history`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub write_mode: WriteMode,
    /// The Sink's key field names under a keyed write mode, when configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub key: Option<Vec<String>>,
    /// The registered SDK handler's name when routed to a Client's SDK handler;
    /// absent for a process Plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub handler: Option<String>,
}

/// What a Sink Plugin or SDK handler answers to `sink.probe` (ADR 0026).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SinkPluginProbeResult {
    /// The Guarantee class the destination holds.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub guarantee_class: GuaranteeClass,
    /// For each Dataset, the last Record number already held from this Run
    /// copy.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub delivered: BTreeMap<String, u64>,
    /// Set when the destination holds a higher run epoch and refused this copy
    /// as a zombie (ADR 0003).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub superseded_run_epoch: Option<u64>,
}

/// What `sink.deliver` hands a Sink Plugin or SDK handler: one commit-ordered
/// batch of Records from one Dataset, carrying ADR 0008's delivery ID and run
/// epoch (ADRs 0008, 0026, 0033 and 0104). Fields a newer engine adds are
/// ignored by the receiver (ADRs 0077 and 0082).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SinkPluginDeliverParams {
    /// The batch's deterministic delivery ID (matching the leading Record's
    /// delivery ID, identical on every retry of this batch).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub delivery_id: String,
    /// The Run's ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: String,
    /// The run epoch of this copy of the Run (ADR 0003).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_epoch: u64,
    /// The Dataset these Records belong to.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub dataset: String,
    /// The Records to deliver, in commit order with no gap.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub records: Vec<SinkPluginRecord>,
    /// The Sink's write mode (`append`, `upsert`, `insert_only`, `replace` or
    /// `history`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub write_mode: WriteMode,
    /// The Sink's key field names under a keyed write mode, when configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub key: Option<Vec<String>>,
    /// The Dataset's declared JSON Schema, when declared.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::jsonrpc::deserialize_option_plain_value"
    )]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub declared_schema: Option<Value>,
    /// The registered SDK handler's name when routed to a Client's SDK handler;
    /// absent for a process Plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub handler: Option<String>,
}

/// One Record the destination rejected inside a `sink.deliver` answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SinkPluginRejectedRecord {
    /// The rejected Record's delivery ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub delivery_id: String,
    /// The rejected Record's number in its Dataset.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub number: u64,
    /// Why the destination rejected it.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: String,
}

/// What a Sink Plugin or SDK handler answers to `sink.deliver` (ADRs 0026, 0033
/// and 0104). Unknown fields are refused and become `sink_handler_failed`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SinkPluginDeliverResult {
    /// Whether the batch landed at the destination.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub delivered: bool,
    /// Set when the destination holds a higher run epoch and refused this copy
    /// as a zombie (ADR 0003).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub superseded_run_epoch: Option<u64>,
    /// Records the destination rejected into dead letters (ADR 0026).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub rejected: Vec<SinkPluginRejectedRecord>,
}

/// What `sink.finish` hands a Sink Plugin or SDK handler at the end of a Run
/// (ADRs 0026 and 0033).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SinkPluginFinishParams {
    /// The Run's ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: String,
    /// The run epoch of this copy of the Run.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_epoch: u64,
    /// The registered SDK handler's name when routed to a Client's SDK handler;
    /// absent for a process Plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub handler: Option<String>,
}

/// What a Sink Plugin or SDK handler answers to `sink.finish` (ADR 0026).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SinkPluginFinishResult {
    /// Whether finalisation succeeded.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub delivered: bool,
    /// Set when the destination holds a higher run epoch and refused this copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub superseded_run_epoch: Option<u64>,
}

crate::plugin::handler_failed_details_struct! {
    /// What `sink_handler_failed` details (ADRs 0104 and 0127).
    pub struct SinkHandlerFailedDetails {
        /// The Sink's name, its key under `sinks`.
        #[schemars(extend("arrived_in" = "0.1"))]
        pub sink: String,
        /// The delivery ID of the failed batch, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        pub delivery_id: Option<String>,
    }
    handler_doc = "The SDK handler's name when an SDK handler failed; absent for a process\nPlugin.",
    exception_type_doc = "The exception's type name when an SDK handler raised.",
    exception_message_doc = "The exception's message when an SDK handler raised.",
    exception_stack_doc = "The frames of the program's code when an SDK handler raised.",
}

/// What `sink_unavailable` details (ADR 0104; spec #597).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SinkUnavailableDetails {
    /// The Sink's name, its key under `sinks`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sink: String,
}

/// A Sink Plugin or SDK handler whose answer the engine cannot take or whose
/// handler raised (ADRs 0008, 0104 and 0127).
pub const SINK_HANDLER_FAILED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "sink_handler_failed",
    description: "The Sink Plugin or registered SDK Sink handler named by `sinks.<name>` raised an exception or answered a `sink.*` call with what the engine cannot take. For a process Plugin, its text is logged, never returned. Retried on ADR 0008's delivery schedule with the same delivery ID.",
    group: ErrorGroup::Program,
    retryable: true,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// A Sink Plugin, Bridge Sink container, or SDK handler that no one answers
/// for (ADRs 0008, 0033 and 0104; spec #597).
pub const SINK_UNAVAILABLE: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "sink_unavailable",
    description: "No one answers for the Sink named by `sinks.<name>`: no installed `sink` Plugin has its name, its process or Bridge Sink container cannot start or exited, or its registered SDK handler dropped the delivery. Retried on ADR 0008's delivery schedule with the same delivery ID.",
    group: ErrorGroup::Unavailable,
    retryable: true,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// The Sink Plugin kind (ADRs 0026, 0033, 0104 and 0129).
pub const SINK_PLUGIN_KIND: PluginKind = PluginKind {
    name: "sink",
    description: "Delivers a crawl's committed Records to an outside destination with ADR 0008's delivery ID and run epoch and ADR 0026's Guarantee-class probe.",
    methods: &[
        PluginMethod {
            name: "probe",
            description: "Probes the destination and reports its Guarantee class and per-Dataset watermarks for the Run copy.",
            params: schema_of::<SinkPluginProbeParams>,
            result: schema_of::<SinkPluginProbeResult>,
        },
        PluginMethod {
            name: "deliver",
            description: "Delivers one commit-ordered Record batch carrying its delivery ID, run epoch, write mode and key.",
            params: schema_of::<SinkPluginDeliverParams>,
            result: schema_of::<SinkPluginDeliverResult>,
        },
        PluginMethod {
            name: "finish",
            description: "Finalises delivery at the end of a finished Run (such as swapping a `replace` staging target).",
            params: schema_of::<SinkPluginFinishParams>,
            result: schema_of::<SinkPluginFinishResult>,
        },
    ],
    chosen_by: Some(&SINKS),
    sdk_option: Some("sinks"),
    sdk_builder: Some("sink"),
    sdk_stream: None,
    handler_failed: Some(&SINK_HANDLER_FAILED),
    unavailable: Some(&SINK_UNAVAILABLE),
    stability: Stability::Experimental,
    arrived_in: ARRIVED_IN,
};

/// Reads each line of `data` as a JSON-RPC message and exercises the `sink.*`
/// plugin-protocol params and result decoders (ADR 0067; spec #597, issue 1129).
pub fn fuzz_sink_deliver_messages(data: &[u8]) {
    use crate::jsonrpc::{Message, Request, Response};

    for line in data.split(|byte| *byte == b'\n') {
        let Ok(message) = serde_json::from_slice::<Message>(line) else {
            continue;
        };
        match message {
            Message::Request(Request { method, params, .. }) => {
                let params = params.unwrap_or_default();
                match method.as_str() {
                    SINK_PLUGIN_PROBE => {
                        let _ = SinkPluginProbeParams::deserialize(params);
                    }
                    SINK_PLUGIN_DELIVER => {
                        let _ = SinkPluginDeliverParams::deserialize(params);
                    }
                    SINK_PLUGIN_FINISH => {
                        let _ = SinkPluginFinishParams::deserialize(params);
                    }
                    _ => {}
                }
            }
            Message::Response(Response { result, .. }) => {
                let _ = SinkPluginDeliverResult::deserialize(&result);
                let _ = SinkPluginProbeResult::deserialize(&result);
                let _ = SinkPluginFinishResult::deserialize(&result);
            }
            Message::Notification(_) | Message::Error(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        SinkPluginDeliverParams, SinkPluginDeliverResult, SinkPluginProbeResult, SinkPluginRecord,
    };
    use crate::foxhound::sink::{GuaranteeClass, WriteMode};

    #[test]
    fn sink_deliver_params_ignore_fields_from_a_newer_engine() {
        let params: SinkPluginDeliverParams = serde_json::from_value(json!({
            "delivery_id": "run-1/toy/items/1",
            "run_id": "run-1",
            "run_epoch": 2,
            "dataset": "items",
            "records": [{
                "delivery_id": "run-1/toy/items/1",
                "number": 1,
                "committed_at": "2026-11-29T00:00:00Z",
                "value": { "sku": "k-1" },
                "key": ["k-1"],
            }],
            "write_mode": "upsert",
            "key": ["sku"],
            "added_in_a_minor": true
        }))
        .unwrap();
        assert_eq!(params.delivery_id, "run-1/toy/items/1");
        assert_eq!(params.run_epoch, 2);
        assert_eq!(params.write_mode, WriteMode::Upsert);
        assert_eq!(params.key, Some(vec!["sku".to_owned()]));
        assert_eq!(
            params.records,
            vec![SinkPluginRecord {
                delivery_id: "run-1/toy/items/1".to_owned(),
                number: 1,
                committed_at: "2026-11-29T00:00:00Z".to_owned(),
                value: json!({ "sku": "k-1" }),
                key: Some(vec![json!("k-1")]),
            }]
        );
    }

    #[test]
    fn sink_results_refuse_unknown_fields_and_round_trip() {
        let deliver = SinkPluginDeliverResult {
            delivered: true,
            superseded_run_epoch: None,
            rejected: Vec::new(),
        };
        let wire = serde_json::to_value(&deliver).unwrap();
        assert_eq!(
            serde_json::from_value::<SinkPluginDeliverResult>(wire.clone()).unwrap(),
            deliver
        );
        let mut extra = wire;
        extra["unexpected"] = json!(1);
        assert!(serde_json::from_value::<SinkPluginDeliverResult>(extra).is_err());

        let probe = SinkPluginProbeResult {
            guarantee_class: GuaranteeClass::Keyed,
            delivered: std::collections::BTreeMap::from([("items".to_owned(), 3)]),
            superseded_run_epoch: None,
        };
        let probe_wire = serde_json::to_value(&probe).unwrap();
        assert!(probe_wire.get("superseded_run_epoch").is_none());
        assert_eq!(
            serde_json::from_value::<SinkPluginProbeResult>(probe_wire.clone()).unwrap(),
            probe
        );
        let superseded_probe = SinkPluginProbeResult {
            guarantee_class: GuaranteeClass::Fenced,
            delivered: std::collections::BTreeMap::new(),
            superseded_run_epoch: Some(4),
        };
        let superseded_wire = serde_json::to_value(&superseded_probe).unwrap();
        assert_eq!(superseded_wire["superseded_run_epoch"], json!(4));
        assert_eq!(
            serde_json::from_value::<SinkPluginProbeResult>(superseded_wire).unwrap(),
            superseded_probe
        );
        let mut extra_probe = probe_wire;
        extra_probe["unexpected"] = json!(true);
        assert!(serde_json::from_value::<SinkPluginProbeResult>(extra_probe).is_err());
    }

    #[test]
    fn sink_deliver_params_preserve_raw_value_sentinel_keys() {
        let raw = br#"{
            "delivery_id": "run-1/toy/items/1",
            "run_id": "run-1",
            "run_epoch": 2,
            "dataset": "items",
            "records": [{
                "delivery_id": "run-1/toy/items/1",
                "number": 1,
                "committed_at": "2026-11-29T00:00:00Z",
                "value": {"z":1,"$serde_json::private::RawValue":"  1"},
                "key": [{"$serde_json::private::RawValue":"  2"}]
            }],
            "write_mode": "upsert",
            "key": ["sku"],
            "declared_schema": {"z":1,"$serde_json::private::RawValue":"  3"}
        }"#;

        let params: SinkPluginDeliverParams = serde_json::from_slice(raw).unwrap();
        let written = serde_json::to_vec(&params).unwrap();
        let again: SinkPluginDeliverParams = serde_json::from_slice(&written).unwrap();

        assert_eq!(again, params);
        assert_eq!(
            again.records[0].value,
            json!({ "z": 1, "$serde_json::private::RawValue": "  1" })
        );
        assert_eq!(
            again.records[0].key,
            Some(vec![json!({ "$serde_json::private::RawValue": "  2" })])
        );
        assert_eq!(
            again.declared_schema,
            Some(json!({ "z": 1, "$serde_json::private::RawValue": "  3" }))
        );
    }

    mod sink_messages_fuzz {
        goodfetch_test_support::fuzz_replay!(
            super::super::fuzz_sink_deliver_messages,
            "fuzz/plugin_messages"
        );
    }
}
