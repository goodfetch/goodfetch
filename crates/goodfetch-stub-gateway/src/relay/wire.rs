//! Wire formatting, teardown calls, and response extraction helpers for
//! [`crate::relay`] (ADR 0096; ticket #4599).

use std::io;

use goodfetch_engine::CallError;
use goodfetch_protocol::catalog::{ErrorCodeDefinition, Product};
use goodfetch_protocol::connection::{NOT_IN_PRODUCT, NotInProductDetails};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::settings::SETTING_LOCKED;
use serde::Serialize;
use serde_json::{Value, json};

use crate::cookie_replay::PolicyRefusal;
use crate::engines::{Engine, version};

/// Extracts raw cookie domains from a `session.cookies` JSON-RPC result.
pub(super) fn extract_cookie_domains(cookies_reply: &Value) -> Vec<String> {
    cookies_reply["result"]["cookies"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|cookie| {
            cookie["domain"]
                .as_str()
                .unwrap_or("<undeclared>")
                .to_owned()
        })
        .collect()
}

/// Extracts stored domains for `saved_name` from an `identity.list` reply.
pub(super) fn extract_saved_identity_domains(list_reply: &Value, saved_name: &str) -> Vec<String> {
    list_reply["result"]["identities"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|entry| entry["name"].as_str() == Some(saved_name))
        .and_then(|entry| entry["domains"].as_array())
        .into_iter()
        .flatten()
        .map(|domain| domain.as_str().unwrap_or("<undeclared>").to_owned())
        .collect()
}

/// Calls `method` on `engine` during revocation teardown, returning a
/// structured JSON error value if the engine is missing, unreachable, or
/// returned a JSON-RPC error.
pub(super) async fn revoke_engine_call(
    engine: Option<&Engine>,
    method: &str,
    params: Value,
) -> Result<(), Value> {
    let Some(engine) = engine else {
        return Err(json!("owning engine not found"));
    };
    match engine.call(method, params).await {
        Ok(reply) if reply.get("error").is_none() => Ok(()),
        Ok(reply) => Err(reply["error"].clone()),
        Err(error) => Err(json!(error.to_string())),
    }
}

/// Calls a teardown/rollback operation on `engine`, logging any error.
pub(super) async fn teardown_call(engine: &Engine, method: &str, params: Value, label: &str) {
    match engine.call(method, params).await {
        Ok(reply) if reply.get("error").is_none() => {}
        Ok(reply) => {
            tracing::error!(method, error = %reply["error"], "{label} returned an error");
        }
        Err(error) => {
            tracing::error!(method, %error, "{label} transport failed");
        }
    }
}

/// Encodes a [`PolicyRefusal`] as a JSON-RPC `setting_locked` error object.
pub(super) fn policy_refusal_value(policy_refusal: &PolicyRefusal) -> Value {
    let error = CallError::new(
        &SETTING_LOCKED,
        policy_refusal.message(),
        &policy_refusal.details(),
    )
    .to_error_object();
    json!({"jsonrpc": "2.0", "id": Value::Null, "error": error})
}

/// `not_in_product` to a Foxhound Client's `hello` on a gateway that cannot
/// run Foxhound's engine, as its own Product, Collie, refuses it.
pub(super) fn no_foxhound(id: &Value) -> String {
    let details = NotInProductDetails {
        product: Product::Collie,
        product_version: version(),
        needs: Product::Foxhound,
        requested: None,
        fix: "Connect needing Collie, or to a gateway that runs Foxhound's engine.".to_owned(),
        install: None,
        handover: false,
        recipe: None,
    };
    refusal(
        id,
        &NOT_IN_PRODUCT,
        "This gateway runs no Foxhound engine, and this Client needs Foxhound.".to_owned(),
        &details,
    )
}

/// `not_in_product` to a start that routes to Foxhound on a gateway that
/// cannot run Foxhound's engine, as its own Product, Collie, refuses it.
pub(super) fn no_foxhound_for_start(params: &Value) -> Value {
    let requested = params
        .get("recipe")
        .and_then(|recipe| recipe.get("name"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let message = match &requested {
        Some(name) => {
            format!("This gateway runs no Foxhound engine, and the Recipe `{name}` needs Foxhound.")
        }
        None => "This gateway runs no Foxhound engine, and this start needs Foxhound.".to_owned(),
    };
    let details = NotInProductDetails {
        product: Product::Collie,
        product_version: version(),
        needs: Product::Foxhound,
        requested,
        fix: "Connect to a gateway that runs Foxhound's engine.".to_owned(),
        install: None,
        handover: false,
        recipe: None,
    };
    refusal_value(&Value::Null, &NOT_IN_PRODUCT, message, &details)
}

/// The gateway's own refusal of the request `id` with `code`, as JSON.
fn refusal_value(
    id: &Value,
    code: &'static ErrorCodeDefinition,
    message: String,
    details: &impl Serialize,
) -> Value {
    let error = CallError::new(code, message, details).to_error_object();
    json!({"jsonrpc": "2.0", "id": id, "error": error})
}

/// The gateway's own refusal of the request `id` with `code`.
pub(super) fn refusal(
    id: &Value,
    code: &'static ErrorCodeDefinition,
    message: String,
    details: &impl Serialize,
) -> String {
    refusal_value(id, code, message, details).to_string()
}

/// The Run ID a call's params name, as `run_id` or `run`.
pub(super) fn named_run(params: &Value) -> Option<&str> {
    params["run_id"].as_str().or_else(|| params["run"].as_str())
}

/// `answer`, an engine's whole reply or the gateway's own, sent as the
/// reply to the Client's request `id`.
pub(super) fn replied(answer: io::Result<Value>, id: &Value) -> String {
    match answer {
        Ok(mut answered) => {
            answered["id"] = id.clone();
            answered.to_string()
        }
        Err(error) => failure(id, ProtocolFailure::InternalError, &error.to_string()),
    }
}

/// A JSON-RPC failure the gateway itself answers.
pub(super) fn failure(id: &Value, failure: ProtocolFailure, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": failure.code(), "message": message}})
        .to_string()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{extract_cookie_domains, extract_saved_identity_domains, revoke_engine_call};

    #[test]
    fn wire_extractors_collect_cookie_and_saved_identity_domains_fail_closed() {
        let cookies = json!({
            "result": {
                "cookies": [
                    { "domain": ".verified.example" },
                    { "name": "missing-domain" },
                ]
            }
        });
        assert_eq!(
            extract_cookie_domains(&cookies),
            vec![".verified.example", "<undeclared>"]
        );

        let listed = json!({
            "result": {
                "identities": [
                    { "name": "other", "domains": ["other.example"] },
                    { "name": "target", "domains": ["scope.test", "plain.test"] },
                ]
            }
        });
        assert_eq!(
            extract_saved_identity_domains(&listed, "target"),
            vec!["scope.test", "plain.test"]
        );
        assert_eq!(
            extract_saved_identity_domains(&listed, "missing"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn revoke_engine_call_reports_missing_engine_as_teardown_error() {
        let runtime = goodfetch_runtime::current_thread().build().unwrap();
        let err = runtime
            .block_on(revoke_engine_call(
                None,
                "run.stop",
                json!({ "run_id": "r1" }),
            ))
            .unwrap_err();
        assert_eq!(err, json!("owning engine not found"));
    }
}
