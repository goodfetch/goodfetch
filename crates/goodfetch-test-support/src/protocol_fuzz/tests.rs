//! Protocol fuzzing against a fixture server of a fixture schema, in
//! process (spec #327's Seam B): a correct server passes, and a server that
//! accepts one malformed call, changes state on one or answers one with no
//! typed error fails, shrunk to that call.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;

use proptest::test_runner::Config;
use rstest::rstest;
use serde_json::{Map, Value, json};

use super::schema::Answer;
use super::{
    Broken, Invalidity, ProtocolFuzz, ProtocolFuzzError, ProtocolSchema, ProtocolTransport,
    TransportFailure,
};
use crate::runtime::proptest_config;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/protocol_fuzz/fixtures");

/// What the fixture server keeps: its values by key.
type Kept = BTreeMap<String, Value>;

/// The one way the fixture server mishandles a call, if any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flaw {
    None,
    /// Takes any number as `fixture.put`'s value, not only one of 0 or
    /// more.
    AcceptsAnyNumberAsValue,
    /// Keeps a `fixture.put` with an unknown property, then refuses it.
    KeepsAPutWithAnUnknownProperty,
    /// Refuses a `fixture.put` with an unknown property as an internal
    /// error.
    RefusesAnUnknownPropertyAsInternal,
    /// Refuses a `fixture.put` with an unknown property without its
    /// `data`.
    RefusesAnUnknownPropertyWithoutData,
    /// Closes the connection on a `fixture.put` with an unknown property.
    ClosesOnAnUnknownProperty,
    /// Answers `fixture.count` with its count as text.
    CountsAsText,
}

/// The fixture schema's server, written by hand from it.
struct FixtureServer {
    flaw: Flaw,
    kept: Kept,
}

impl FixtureServer {
    fn new(flaw: Flaw) -> Self {
        Self {
            flaw,
            kept: Kept::new(),
        }
    }

    fn put(&mut self, id: &Value, params: &Value) -> Option<Value> {
        let Some(object) = params.as_object() else {
            return Some(failure(id, -32602, "invalid_params"));
        };
        let key = object.get("key").and_then(Value::as_str).filter(|key| {
            (1..=8).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_lowercase())
        });
        let value = object.get("value").filter(|value| match self.flaw {
            Flaw::AcceptsAnyNumberAsValue => value.is_number(),
            _ => value.as_u64().is_some(),
        });
        let unknown = object.keys().any(|name| name != "key" && name != "value");
        let (Some(key), Some(value)) = (key, value) else {
            return Some(failure(id, -32602, "invalid_params"));
        };
        if unknown {
            return match self.flaw {
                Flaw::KeepsAPutWithAnUnknownProperty => {
                    self.kept.insert(key.to_owned(), value.clone());
                    Some(failure(id, -32602, "invalid_params"))
                }
                Flaw::RefusesAnUnknownPropertyAsInternal => {
                    Some(failure(id, -32603, "internal_error"))
                }
                Flaw::RefusesAnUnknownPropertyWithoutData => Some(json!({
                    "jsonrpc": "2.0", "id": id, "error": { "code": -32602, "message": "unknown" },
                })),
                Flaw::ClosesOnAnUnknownProperty => None,
                _ => Some(failure(id, -32602, "invalid_params")),
            };
        }
        if self.kept.contains_key(key) {
            return Some(failure(id, -32001, "key_taken"));
        }
        self.kept.insert(key.to_owned(), value.clone());
        Some(success(id, &json!({ "stored": true })))
    }

    fn count(&self, id: &Value, params: &Value) -> Value {
        if !params.as_object().is_some_and(Map::is_empty) {
            return failure(id, -32602, "invalid_params");
        }
        let count = if self.flaw == Flaw::CountsAsText {
            json!(self.kept.len().to_string())
        } else {
            json!(self.kept.len())
        };
        success(id, &json!({ "count": count }))
    }
}

impl ProtocolTransport for FixtureServer {
    fn call(&mut self, request: &Value) -> Result<Value, TransportFailure> {
        let id = &request["id"];
        let params = &request["params"];
        let reply = match request["method"].as_str() {
            Some("fixture.put") => self.put(id, params),
            Some("fixture.count") => Some(self.count(id, params)),
            _ => Some(failure(id, -32601, "method_not_found")),
        };
        reply.ok_or_else(|| TransportFailure::new("closed"))
    }
}

fn success(id: &Value, result: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn failure(id: &Value, class: i64, code: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": class, "message": code, "data": { "code": code, "retryable": false } },
    })
}

/// Fuzzing of the fixture schema whose bundle is `bundle`, with valid calls
/// of both its operations.
fn fixture_fuzz(bundle: &str) -> ProtocolFuzz {
    let fixtures = Path::new(FIXTURES);
    let schema =
        ProtocolSchema::read(&fixtures.join(bundle), &fixtures.join("catalog.json")).unwrap();
    ProtocolFuzz::new(schema).with_valid_calls(&["fixture.put", "fixture.count"])
}

/// Proptest's configuration on the test's seed, with enough cases that a
/// flaw one call in a few hundred meets is found on every seed, and no
/// regression file: these failures are the tests' expected outcome.
fn config() -> Config {
    Config {
        cases: 256,
        failure_persistence: None,
        ..proptest_config()
    }
}

fn fuzz_server(bundle: &str, flaw: Flaw) -> Result<(), ProtocolFuzzError<Kept>> {
    fixture_fuzz(bundle).run(
        config(),
        || FixtureServer::new(flaw),
        |server| server.kept.clone(),
    )
}

#[test]
fn a_correct_server_passes() {
    let fuzzed = fuzz_server("bundle.json", Flaw::None);

    assert_eq!(fuzzed, Ok(()));
}

#[test]
fn a_server_that_accepts_a_malformed_call_fails_shrunk_to_that_call() {
    let fuzzed = fuzz_server("bundle.json", Flaw::AcceptsAnyNumberAsValue);

    let Err(ProtocolFuzzError::Broken { calls, broken }) = fuzzed else {
        panic!("the property held or was abandoned: {fuzzed:?}");
    };
    assert_eq!(
        (
            calls.len(),
            calls[0].method(),
            calls[0].invalidity(),
            broken
        ),
        (
            1,
            "fixture.put",
            Some(&Invalidity::RefusedValue {
                property: "value".to_owned()
            }),
            Broken::Accepted {
                reply: json!({ "jsonrpc": "2.0", "id": 1, "result": { "stored": true } })
            }
        )
    );
}

#[test]
fn a_server_that_changes_state_on_a_malformed_call_fails_shrunk_to_that_call() {
    let fuzzed = fuzz_server("bundle.json", Flaw::KeepsAPutWithAnUnknownProperty);

    let Err(ProtocolFuzzError::Broken { calls, broken }) = fuzzed else {
        panic!("the property held or was abandoned: {fuzzed:?}");
    };
    assert_eq!(
        (
            calls.len(),
            calls[0].method(),
            matches!(
                calls[0].invalidity(),
                Some(Invalidity::UnknownProperty { .. })
            ),
            matches!(&broken, Broken::StateChanged { before, after } if before.is_empty() && after.len() == 1),
        ),
        (1, "fixture.put", true, true),
        "{broken:?}"
    );
}

#[rstest]
#[case::refused_as_internal(
    Flaw::RefusesAnUnknownPropertyAsInternal,
    Broken::Internal {
        reply: json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": {
                "code": -32603,
                "message": "internal_error",
                "data": { "code": "internal_error", "retryable": false },
            },
        }),
    }
)]
#[case::refused_without_data(
    Flaw::RefusesAnUnknownPropertyWithoutData,
    Broken::Untyped {
        reply: json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": -32602, "message": "unknown" } }),
    }
)]
#[case::closed(
    Flaw::ClosesOnAnUnknownProperty,
    Broken::Transport { failure: TransportFailure::new("closed") }
)]
fn a_server_that_answers_a_malformed_call_with_no_typed_refusal_fails_shrunk_to_that_call(
    #[case] flaw: Flaw,
    #[case] expected: Broken<Kept>,
) {
    let fuzzed = fuzz_server("bundle.json", flaw);

    let Err(ProtocolFuzzError::Broken { calls, broken }) = fuzzed else {
        panic!("the property held or was abandoned: {fuzzed:?}");
    };
    assert_eq!(
        (
            calls.len(),
            calls[0].method(),
            matches!(
                calls[0].invalidity(),
                Some(Invalidity::UnknownProperty { .. })
            ),
            broken,
        ),
        (1, "fixture.put", true, expected)
    );
}

#[test]
fn a_server_whose_valid_answer_breaks_its_result_schema_fails_shrunk_to_that_call() {
    let fuzzed = fuzz_server("bundle.json", Flaw::CountsAsText);

    let Err(ProtocolFuzzError::Broken { calls, broken }) = fuzzed else {
        panic!("the property held or was abandoned: {fuzzed:?}");
    };
    assert_eq!(
        (
            calls.len(),
            calls[0].method(),
            calls[0].invalidity(),
            broken
        ),
        (
            1,
            "fixture.count",
            None,
            Broken::ResultBreaksSchema {
                reply: json!({ "jsonrpc": "2.0", "id": 1, "result": { "count": "0" } })
            }
        )
    );
}

/// The correct server was written for `bundle.json`; the bundle that also
/// requires `label` makes the generated calls lack it, which that server
/// accepts.
#[test]
fn a_schema_change_in_the_bundle_changes_the_generated_calls() {
    let fuzzed = fuzz_server("bundle-label-required.json", Flaw::None);

    let Err(ProtocolFuzzError::Broken { calls, broken }) = fuzzed else {
        panic!("the property held or was abandoned: {fuzzed:?}");
    };
    assert_eq!(
        (
            calls.len(),
            calls[0].method(),
            calls[0].invalidity(),
            broken
        ),
        (
            1,
            "fixture.put",
            Some(&Invalidity::MissingProperty {
                property: "label".to_owned()
            }),
            Broken::Accepted {
                reply: json!({ "jsonrpc": "2.0", "id": 1, "result": { "stored": true } })
            }
        )
    );
}

#[test]
fn a_missing_bundle_is_unreadable() {
    let fixtures = Path::new(FIXTURES);

    let read = ProtocolSchema::read(
        &fixtures.join("absent.json"),
        &fixtures.join("catalog.json"),
    );

    assert_eq!(
        read.map(|_| ()),
        Err(super::SchemaUnreadable::Unreadable {
            path: fixtures.join("absent.json"),
            kind: std::io::ErrorKind::NotFound,
        })
    );
}

struct OpenEnumServer {
    accept_empty: bool,
}

impl ProtocolTransport for OpenEnumServer {
    fn call(&mut self, request: &Value) -> Result<Value, TransportFailure> {
        let id = &request["id"];
        if request["method"].as_str() != Some("fixture.search") {
            return Ok(failure(id, -32601, "method_not_found"));
        }
        let Some(object) = request["params"].as_object() else {
            return Ok(failure(id, -32602, "invalid_params"));
        };
        if object.keys().any(|k| k != "kind") {
            return Ok(failure(id, -32602, "invalid_params"));
        }
        if let Some(kind) = object.get("kind")
            && !kind.is_null()
        {
            let Some(text) = kind.as_str() else {
                return Ok(failure(id, -32602, "invalid_params"));
            };
            let valid_snake = !text.is_empty()
                && text.len() <= 63
                && text.as_bytes()[0].is_ascii_lowercase()
                && text
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
            if !(valid_snake || (self.accept_empty && text.is_empty())) {
                return Ok(failure(id, -32602, "invalid_params"));
            }
        }
        Ok(success(id, &json!({ "kind": "a_future_kind" })))
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test writes fixture schema files into a temporary directory (ADR 0062)"
)]
fn open_enum_schema() -> ProtocolSchema {
    let dir = tempfile::tempdir().unwrap();
    let mut bundle: Value = serde_json::from_str(include_str!("fixtures/bundle.json")).unwrap();
    bundle["$defs"]["FixtureKind"] = json!({
        "description": "An open kind name.",
        "open": true,
        "pattern": "^[a-z][a-z0-9_]{0,62}$",
        "oneOf": [
            { "type": "string", "const": "hook", "description": "Hook." },
            { "type": "string", "const": "extract", "description": "Extract." }
        ]
    });
    bundle["$defs"]["FixtureSearchParams"] = json!({
        "additionalProperties": false,
        "description": "Search params.",
        "properties": {
            "kind": {
                "anyOf": [
                    { "$ref": "#/$defs/FixtureKind" },
                    { "type": "null" }
                ]
            }
        },
        "type": "object"
    });
    bundle["$defs"]["FixtureSearchResult"] = json!({
        "description": "Search result.",
        "properties": {
            "kind": { "$ref": "#/$defs/FixtureKind" }
        },
        "type": "object"
    });
    let catalog = json!({
        "error_codes": [],
        "operations": [
            {
                "name": "fixture.search",
                "params": { "$ref": "#/$defs/FixtureSearchParams" },
                "result": { "$ref": "#/$defs/FixtureSearchResult" }
            }
        ]
    });
    let bundle_path = dir.path().join("bundle.json");
    let catalog_path = dir.path().join("catalog.json");
    std::fs::write(&bundle_path, serde_json::to_vec(&bundle).unwrap()).unwrap();
    std::fs::write(&catalog_path, serde_json::to_vec(&catalog).unwrap()).unwrap();
    ProtocolSchema::read(&bundle_path, &catalog_path).unwrap()
}

#[test]
fn an_open_string_enum_accepts_unknown_snake_case_values_and_refuses_empty_or_malformed_ones() {
    let schema = open_enum_schema();
    let search = schema.contract.operation("fixture.search").unwrap();
    assert!(search.takes(&json!({ "kind": "hook" })));
    assert!(search.takes(&json!({ "kind": "sink" })));
    assert!(search.takes(&json!({ "kind": "a_newer_kind_2" })));
    assert!(search.takes(&json!({ "kind": null })));
    assert!(!search.takes(&json!({ "kind": "" })));
    assert!(!search.takes(&json!({ "kind": "Hook" })));
    assert!(!search.takes(&json!({ "kind": "bad-kind" })));
    assert!(!search.takes(&json!({ "kind": "a".repeat(64) })));
    assert!(!search.takes(&json!({ "kind": 42 })));

    let fuzz = ProtocolFuzz::new(schema).with_valid_calls(&["fixture.search"]);
    assert_eq!(
        fuzz.run(
            config(),
            || OpenEnumServer {
                accept_empty: false
            },
            |_| ()
        ),
        Ok(())
    );
    let broken = fuzz.run(config(), || OpenEnumServer { accept_empty: true }, |_| ());
    assert!(
        matches!(
            broken,
            Err(ProtocolFuzzError::Broken {
                broken: Broken::Accepted { .. },
                ..
            })
        ),
        "expected server accepting empty open-enum value to fail: {broken:?}"
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test filters the committed catalog to the 4 exercised operations so unit tests stay well under nextest quick timeout"
)]
fn committed_schema() -> &'static ProtocolSchema {
    static SCHEMA: OnceLock<ProtocolSchema> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        const EXERCISED: &[&str] = &[
            "plugin.search",
            "notification.subscribe",
            "run.list",
            "run.outcomes",
        ];
        let generated =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../goodfetch-protocol/generated");
        let bundle_path = generated.join("bundle.json");
        let catalog_bytes = std::fs::read(generated.join("catalog.json")).unwrap();
        let mut catalog: Value = serde_json::from_slice(&catalog_bytes).unwrap();
        let operations = catalog["operations"].as_array_mut().unwrap();
        operations.retain(|entry| {
            entry["name"]
                .as_str()
                .is_some_and(|name| EXERCISED.contains(&name))
        });
        assert_eq!(
            operations.len(),
            EXERCISED.len(),
            "expected all exercised operations in committed catalog"
        );
        let dir = tempfile::tempdir().unwrap();
        let filtered_catalog = dir.path().join("catalog.json");
        std::fs::write(&filtered_catalog, serde_json::to_vec(&catalog).unwrap()).unwrap();
        ProtocolSchema::read(&bundle_path, &filtered_catalog).unwrap()
    })
}

#[test]
fn committed_bundle_accepts_unknown_inline_open_values_in_params() {
    let schema = committed_schema();
    let plugin_search = schema.contract.operation("plugin.search").unwrap();
    assert!(plugin_search.takes(&json!({ "kind": "hook" })));
    assert!(plugin_search.takes(&json!({ "kind": "custom_plugin_kind" })));
    assert!(!plugin_search.takes(&json!({ "kind": "" })));
    assert!(!plugin_search.takes(&json!({ "kind": "Custom-Kind" })));
    assert!(!plugin_search.takes(&json!({ "kind": "a".repeat(64) })));
    assert!(!plugin_search.takes(&json!({ "kind": 42 })));

    let subscribe = schema.contract.operation("notification.subscribe").unwrap();
    assert!(subscribe.takes(&json!({
        "channel": "alerts",
        "url": "https://example.com/hook",
        "events": ["custom_event"]
    })));
    assert!(!subscribe.takes(&json!({
        "channel": "alerts",
        "url": "https://example.com/hook",
        "events": ["Bad-Event"]
    })));

    let search_reply = |kind: Value| {
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "expired": false,
                "plugins": [{
                    "name": "kettle",
                    "reference": "ghcr.io/goodfetch/plugins/kettle",
                    "digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
                    "kinds": [kind],
                    "signer": {
                        "issuer": "https://token.actions.githubusercontent.com",
                        "repository": "github.com/goodfetch/goodfetch",
                        "workflow": "release.yml"
                    }
                }]
            }
        })
    };
    assert_eq!(
        schema.contract.answer(
            1,
            "plugin.search",
            &search_reply(json!("custom_plugin_kind"))
        ),
        Answer::Result { meets_schema: true }
    );
    assert_eq!(
        schema
            .contract
            .answer(1, "plugin.search", &search_reply(json!("Bad-Kind"))),
        Answer::Result {
            meets_schema: false
        }
    );
}

#[test]
fn committed_bundle_refuses_unknown_non_inline_open_enums_in_params() {
    let schema = committed_schema();
    let run_list = schema.contract.operation("run.list").unwrap();
    assert!(run_list.takes(&json!({ "verdict": "verified" })));
    assert!(!run_list.takes(&json!({ "verdict": "future_verdict" })));
    assert!(!run_list.takes(&json!({ "verdict": "Future-Verdict" })));

    let run_outcomes = schema.contract.operation("run.outcomes").unwrap();
    assert!(run_outcomes.takes(&json!({ "run_id": "run-1", "kinds": ["failed"] })));
    assert!(!run_outcomes.takes(&json!({ "run_id": "run-1", "kinds": ["future_outcome"] })));
}

#[test]
fn committed_bundle_accepts_arbitrary_unknown_verdict_on_output() {
    let schema = committed_schema();
    let reply = |verdict: Value| {
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "runs": [{
                    "run_id": "run-1",
                    "location": "runs/run-1",
                    "kind": "collie",
                    "needs": "collie",
                    "tags": [],
                    "lifecycle": "finished",
                    "verdict": verdict,
                    "completeness": "complete",
                    "started_at": "2026-12-09T00:00:00Z",
                    "ended_at": "2026-12-09T00:01:00Z",
                    "presence": "present",
                    "replayed": false
                }]
            }
        })
    };

    assert_eq!(
        schema
            .contract
            .answer(1, "run.list", &reply(json!("verified"))),
        Answer::Result { meets_schema: true }
    );
    assert_eq!(
        schema
            .contract
            .answer(1, "run.list", &reply(json!("future_verdict"))),
        Answer::Result { meets_schema: true }
    );
    assert_eq!(
        schema
            .contract
            .answer(1, "run.list", &reply(json!("Future-Verdict"))),
        Answer::Result { meets_schema: true }
    );
    assert_eq!(
        schema.contract.answer(1, "run.list", &reply(json!(42))),
        Answer::Result {
            meets_schema: false
        }
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test writes fixture schema files into a temporary directory (ADR 0062)"
)]
#[test]
fn relaxing_an_open_string_enum_preserves_sibling_keywords() {
    let dir = tempfile::tempdir().unwrap();
    let mut bundle: Value = serde_json::from_str(include_str!("fixtures/bundle.json")).unwrap();
    bundle["$defs"]["FixtureKind"] = json!({
        "description": "An open kind name with sibling constraints.",
        "default": "hook",
        "minLength": 4,
        "pattern": "^[a-z][a-z0-9_]{0,62}$",
        "open": true,
        "oneOf": [
            { "type": "string", "const": "hook", "description": "Hook." },
            { "type": "string", "const": "extract", "description": "Extract." }
        ]
    });
    bundle["$defs"]["FixtureSearchParams"] = json!({
        "additionalProperties": false,
        "properties": {
            "kind": { "$ref": "#/$defs/FixtureKind" }
        },
        "required": ["kind"],
        "type": "object"
    });
    let catalog = json!({
        "error_codes": [],
        "operations": [{
            "name": "fixture.search",
            "params": { "$ref": "#/$defs/FixtureSearchParams" },
            "result": { "type": "object" }
        }]
    });
    let bundle_path = dir.path().join("bundle.json");
    let catalog_path = dir.path().join("catalog.json");
    std::fs::write(&bundle_path, serde_json::to_vec(&bundle).unwrap()).unwrap();
    std::fs::write(&catalog_path, serde_json::to_vec(&catalog).unwrap()).unwrap();
    let schema = ProtocolSchema::read(&bundle_path, &catalog_path).unwrap();
    let search = schema.contract.operation("fixture.search").unwrap();

    assert!(search.takes(&json!({ "kind": "hook" })));
    assert!(search.takes(&json!({ "kind": "custom_kind" })));
    assert!(!search.takes(&json!({ "kind": "abc" })));
    assert!(!search.takes(&json!({ "kind": "Bad-Kind" })));
}
