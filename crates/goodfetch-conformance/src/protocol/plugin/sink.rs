//! The Sink kind's cases (`conformance/sink/cases.toml`): the `sink.probe`,
//! `sink.deliver` and `sink.finish` exchanges and checks of what a Sink Plugin
//! answers (ADRs 0008, 0026 and 0033; spec #597, issue 1129).

use std::collections::BTreeMap;

use goodfetch_protocol::result_document::CaseCheck;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::protocol::foxhound::SINK_KIND;

/// The Plugin kind name, validated at compile time against `foxhound_names`.
pub(super) const KIND: &str = SINK_KIND;

/// The Sink Plugin methods called by the suite.
pub(super) const PROBE: &str = "sink.probe";
pub(super) const DELIVER: &str = "sink.deliver";
pub(super) const FINISH: &str = "sink.finish";

/// Valid ADR 0026 Guarantee classes on the wire.
const GUARANTEE_CLASSES: [&str; 4] = ["fenced", "record_fenced", "keyed", "at_least_once"];

/// Local wire shape matching `SinkPluginProbeResult` without importing
/// `goodfetch_protocol::foxhound` outside `crates/foxhound/` (ADR 0099).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProbeResultShape {
    guarantee_class: String,
    #[serde(default)]
    #[expect(
        dead_code,
        reason = "deserialized to enforce that `delivered` is a map of dataset -> u64"
    )]
    delivered: BTreeMap<String, u64>,
    #[serde(default)]
    #[expect(
        dead_code,
        reason = "deserialized to enforce that `superseded_run_epoch` is an optional u64"
    )]
    superseded_run_epoch: Option<u64>,
}

/// Local wire shape matching `SinkPluginDeliverResult`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeliverResultShape {
    delivered: bool,
    #[serde(default)]
    superseded_run_epoch: Option<u64>,
    #[serde(default)]
    rejected: Vec<Value>,
}

/// Local wire shape matching `SinkPluginFinishResult`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FinishResultShape {
    delivered: bool,
    #[serde(default)]
    superseded_run_epoch: Option<u64>,
}

/// Params of `sink.probe`.
pub(super) fn probe_params() -> Value {
    json!({
        "run_id": "conformance",
        "run_epoch": 1,
        "write_mode": "append",
    })
}

/// Params of `sink.deliver`, with a field a newer engine adds when `newer`.
pub(super) fn deliver_params(newer: bool) -> Value {
    let mut params = json!({
        "delivery_id": "conformance/sink/items/1",
        "run_id": "conformance",
        "run_epoch": 1,
        "dataset": "items",
        "records": [
            {
                "delivery_id": "conformance/sink/items/1",
                "number": 1,
                "committed_at": "2026-11-29T00:00:00Z",
                "value": { "id": "item-1", "name": "Kettle" },
            },
            {
                "delivery_id": "conformance/sink/items/2",
                "number": 2,
                "committed_at": "2026-11-29T00:00:01Z",
                "value": { "id": "item-2", "name": "Mug" },
            }
        ],
        "write_mode": "append",
    });
    if newer {
        params["added_in_a_minor"] = json!(1);
    }
    params
}

/// Params of `sink.finish`.
pub(super) fn finish_params() -> Value {
    json!({
        "run_id": "conformance",
        "run_epoch": 1,
    })
}

/// Checks `sink.probe`'s answer.
pub(super) fn probe_checks(answer: &Value) -> Vec<CaseCheck> {
    let result = answer
        .get("result")
        .and_then(|value| ProbeResultShape::deserialize(value).ok());
    vec![
        CaseCheck {
            name: "the probe answer is `{ guarantee_class, delivered?, superseded_run_epoch? }` and no other field"
                .to_owned(),
            passed: result.is_some(),
        },
        CaseCheck {
            name: "the Guarantee class is one of ADR 0026's four classes".to_owned(),
            passed: result
                .as_ref()
                .is_some_and(|r| GUARANTEE_CLASSES.contains(&r.guarantee_class.as_str())),
        },
    ]
}

/// Checks `sink.deliver`'s answer.
pub(super) fn deliver_checks(label: &str, answer: &Value) -> Vec<CaseCheck> {
    let result = answer
        .get("result")
        .and_then(|value| DeliverResultShape::deserialize(value).ok());
    vec![
        CaseCheck {
            name: format!(
                "{label}: answer matches `{{ delivered, superseded_run_epoch?, rejected? }}`"
            ),
            passed: result.is_some(),
        },
        CaseCheck {
            name: format!("{label}: `delivered` is true with no superseded epoch or rejections"),
            passed: result.as_ref().is_some_and(|r| {
                r.delivered && r.superseded_run_epoch.is_none() && r.rejected.is_empty()
            }),
        },
    ]
}

/// Checks `sink.finish`'s answer.
pub(super) fn finish_checks(answer: &Value) -> Vec<CaseCheck> {
    let result = answer
        .get("result")
        .and_then(|value| FinishResultShape::deserialize(value).ok());
    vec![CaseCheck {
        name: "sink.finish answers `{ delivered: true }` with no unknown field".to_owned(),
        passed: result
            .as_ref()
            .is_some_and(|r| r.delivered && r.superseded_run_epoch.is_none()),
    }]
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::probe_checks;

    #[test]
    fn probe_checks_accept_optional_superseded_run_epoch_and_refuse_unknown_fields() {
        let superseded = json!({
            "result": {
                "guarantee_class": "fenced",
                "superseded_run_epoch": 2
            }
        });
        assert!(probe_checks(&superseded).iter().all(|check| check.passed));

        let unknown = json!({
            "result": {
                "guarantee_class": "fenced",
                "unexpected": true
            }
        });
        assert!(!probe_checks(&unknown)[0].passed);
    }
}
