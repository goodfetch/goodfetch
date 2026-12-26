//! Unavailable error object builders for dropped Plugin-kind SDK handler
//! calls (ADR 0104).

use goodfetch_protocol::catalog::{ErrorGroup, PluginKind};
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject};
use goodfetch_protocol::model::{ModelUnavailableDetails, ModelUnavailableReason};
use goodfetch_protocol::page::proxy::{ProxyProviderFailure, ProxyProviderUnavailableDetails};
use goodfetch_protocol::plugin::extractor::ExtractorUnavailableDetails;
use goodfetch_protocol::plugin::kinds::{
    BrowserBackendUnavailableDetails, ChallengeSolverUnavailableDetails,
    CodeSourceUnavailableDetails, DecisionProviderUnavailableDetails,
    PluginHandlerUnavailableDetails, SearchProviderUnavailableDetails,
};
use goodfetch_protocol::plugin::notification::NotificationChannelUnavailableDetails;
use goodfetch_protocol::secrets::{SecretFailure, SecretUnavailableDetails};
use serde::Serialize;

/// Builds one `<kind>_unavailable` error object from a serializable details struct.
fn unavailable_object(
    kind: &PluginKind,
    label: &str,
    handler: &str,
    details: impl Serialize,
) -> ErrorObject {
    let details = serde_json::to_value(details)
        .and_then(serde_json::from_value)
        .expect("invariant: unavailable details serialize as an object");
    let message = format!("SDK {label} handler `{handler}` left its call unanswered");
    if let Some(definition) = kind.unavailable {
        return ErrorObject::from_definition(definition, message, details);
    }
    // Experimental kinds such as `sample_store` have no declared unavailable code.
    ErrorObject {
        code: ErrorGroup::Unavailable.json_rpc_class(),
        message,
        data: ErrorData {
            code: format!("{}_unavailable", kind.name),
            retryable: true,
            details,
        },
    }
}

/// Builds the `<kind>_unavailable` error object for a Collie built-in
/// Plugin-kind SDK handler call dropped unanswered (ADR 0104).
pub(super) fn kind_unavailable_error(
    kind: &PluginKind,
    handler: &str,
    reference: Option<&str>,
) -> ErrorObject {
    match kind.name {
        "extract" => unavailable_object(
            kind,
            "extractor",
            handler,
            ExtractorUnavailableDetails {
                extractor: handler.to_owned(),
            },
        ),
        "notification" => unavailable_object(
            kind,
            "notification channel",
            handler,
            NotificationChannelUnavailableDetails {
                channel: handler.to_owned(),
            },
        ),
        "secret" => unavailable_object(
            kind,
            "secret provider",
            handler,
            SecretUnavailableDetails {
                placeholder: String::new(),
                reference: reference.unwrap_or_default().to_owned(),
                provider: handler.to_owned(),
                failure: SecretFailure::ProviderFailed,
                fix: format!(
                    "Answer `secret.resolve` calls from `{handler}`'s secret_provider_requests stream."
                ),
            },
        ),
        "proxy" => unavailable_object(
            kind,
            "proxy provider",
            handler,
            ProxyProviderUnavailableDetails {
                provider: handler.to_owned(),
                proxy: String::new(),
                url: None,
                failure: ProxyProviderFailure::Unrecognized,
            },
        ),
        "browser" => unavailable_object(
            kind,
            "browser backend",
            handler,
            BrowserBackendUnavailableDetails {
                backend: handler.to_owned(),
            },
        ),
        "model" => unavailable_object(
            kind,
            "model provider",
            handler,
            ModelUnavailableDetails {
                reason: ModelUnavailableReason::Unreachable,
                retry_after: None,
            },
        ),
        "decision" => unavailable_object(
            kind,
            "decision provider",
            handler,
            DecisionProviderUnavailableDetails {
                provider: handler.to_owned(),
            },
        ),
        "challenge" => unavailable_object(
            kind,
            "challenge solver",
            handler,
            ChallengeSolverUnavailableDetails {
                solver: handler.to_owned(),
            },
        ),
        "search" => unavailable_object(
            kind,
            "search provider",
            handler,
            SearchProviderUnavailableDetails {
                provider: handler.to_owned(),
            },
        ),
        "code" => unavailable_object(
            kind,
            "code source",
            handler,
            CodeSourceUnavailableDetails {
                source: handler.to_owned(),
            },
        ),
        _ => unavailable_object(
            kind,
            &format!("`{}`", kind.name),
            handler,
            PluginHandlerUnavailableDetails {
                handler: handler.to_owned(),
            },
        ),
    }
}
