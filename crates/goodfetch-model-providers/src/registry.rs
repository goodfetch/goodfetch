//! Model reference and provider registry (ADR 0101; issue 829): resolves
//! `<provider>/<model id>` from per-call `model` or `ai.model`, looks up
//! declared providers under `ai.providers.<name>` in one namespace, resolves
//! `api_key` and `headers` Secret references scoped strictly to `base_url`'s
//! host, and constructs the matching adapter.

use std::collections::BTreeMap;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::ledger::RunCharging;
use goodfetch_engine::model_endpoint::ModelEndpoint;
use goodfetch_engine::secrets::{Purpose, RunSecrets};
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::tasks::TaskStarter;
use goodfetch_protocol::model::{
    AI_MODEL, AI_PROVIDERS, DeclaredModelProvider, ModelProviderFormat, ModelReference,
};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::secret_reference::SecretReference;
use secrecy::SecretString;
use url::Url;

use crate::adapters::openai_compatible::{EndpointConfig, OpenAiCompatibleAdapter};
use crate::classify::ModelFailure;

/// A resolved declared provider ready to serve calls for `reference`.
#[derive(Debug)]
pub struct ResolvedProvider {
    /// The validated `<provider>/<model id>` reference.
    pub reference: ModelReference,
    /// The declared provider's validated settings entry.
    pub declaration: DeclaredModelProvider,
    /// The constructed adapter for this provider.
    pub adapter: OpenAiCompatibleAdapter,
}

/// Resolves the effective [`ModelReference`] for a call: per-call `model`
/// overrides `ai.model`; if neither is set, fails with
/// [`ModelFailure::NotConfigured`] (`model_not_configured`, ADR 0101).
///
/// # Errors
///
/// - [`ModelFailure::SettingInvalid`] when `call_model` is malformed.
/// - [`ModelFailure::NotConfigured`] when neither `call_model` nor `ai.model`
///   is set.
pub fn resolve_model_reference(
    call_model: Option<&str>,
    settings: Option<&Resolved>,
) -> Result<ModelReference, ModelFailure> {
    if let Some(raw) = call_model {
        return ModelReference::parse(raw).map_err(|error| {
            let preview = truncate_preview(raw, 80);
            ModelFailure::SettingInvalid {
                key: "model".to_owned(),
                reason: format!("`{preview}` is not a valid Model reference: {error}"),
                fix: Some(
                    "Pass `<provider>/<model id>` such as `lab/qwen3`, or set `ai.model`."
                        .to_owned(),
                ),
            }
        });
    }
    if let Some(reference) =
        settings.and_then(|resolved| resolved.get::<Option<ModelReference>>(&AI_MODEL))
    {
        return Ok(reference);
    }
    Err(ModelFailure::NotConfigured {
        fix: "Pass `model` on the call or set `ai.model` (for example `lab/qwen3`).".to_owned(),
    })
}

/// Looks up the declared provider for `reference.provider()` under
/// `ai.providers.<name>` (ADR 0101). Fails with [`ModelFailure::SettingInvalid`]
/// naming the closest declared provider when unknown.
///
/// # Errors
///
/// - [`ModelFailure::SettingInvalid`] when the provider is not declared or its
///   entry is malformed.
pub fn resolve_declared_provider(
    reference: &ModelReference,
    settings: Option<&Resolved>,
) -> Result<DeclaredModelProvider, ModelFailure> {
    let providers = declared_providers(settings)?;
    if let Some(provider) = providers.get(reference.provider()) {
        return Ok(provider.clone());
    }
    let known: Vec<&str> = providers.keys().map(String::as_str).collect();
    let suggestion = closest_name(reference.provider(), &known);
    let hint = match suggestion {
        Some(closest) => format!("did you mean `{closest}`? "),
        None => String::new(),
    };
    let available = if known.is_empty() {
        "no providers are declared under `ai.providers`".to_owned()
    } else {
        format!("declared providers: {}", known.join(", "))
    };
    Err(ModelFailure::SettingInvalid {
        key: AI_MODEL.name.to_owned(),
        reason: format!(
            "unknown Model provider `{}` in `{reference}` ({available})",
            reference.provider()
        ),
        fix: Some(format!(
            "{hint}Declare `ai.providers.{}` with `format` and `base_url`, install a Model provider Plugin, or register a provider handler.",
            reference.provider()
        )),
    })
}

/// Resolves `reference`'s declared provider, resolves any `api_key` and
/// `headers` Secret references through `secrets` scoped strictly to
/// `base_url`'s host, and constructs its adapter.
///
/// # Errors
///
/// - [`ModelFailure::SettingInvalid`] when the provider is unknown or its
///   format is not yet supported (`anthropic` / `gemini` land in #934).
/// - [`ModelFailure::Secret`] when an `api_key` or header Secret reference
///   fails to resolve (`secret_unavailable`).
/// - [`ModelFailure::Internal`] when the HTTP client fails to initialize.
///
/// # Cancel safety
///
/// Dropping the future abandons secret resolution without sending any model
/// request; already-resolved secrets stay cached in `secrets`.
pub async fn build_declared_provider(
    reference: ModelReference,
    settings: Option<&Resolved>,
    secrets: &RunSecrets,
    run_id: Option<&RunId>,
    clock: Clock,
    owner: &TaskStarter,
    charging: Option<RunCharging>,
) -> Result<ResolvedProvider, ModelFailure> {
    let declaration = resolve_declared_provider(&reference, settings)?;
    if declaration.format != ModelProviderFormat::Openai {
        return Err(ModelFailure::SettingInvalid {
            key: format!("{}.{}.format", AI_PROVIDERS.name, reference.provider()),
            reason: format!(
                "provider `{}` declares format `{}`, which is not yet built (only `openai` is supported in this slice)",
                reference.provider(),
                declaration.format.as_str()
            ),
            fix: Some("Use an `openai`-compatible provider endpoint.".to_owned()),
        });
    }
    let url = Url::parse(&declaration.base_url).map_err(|error| ModelFailure::SettingInvalid {
        key: format!("{}.{}.base_url", AI_PROVIDERS.name, reference.provider()),
        reason: format!("invalid base_url: {error}"),
        fix: None,
    })?;
    let host = url
        .host_str()
        .ok_or_else(|| ModelFailure::SettingInvalid {
            key: format!("{}.{}.base_url", AI_PROVIDERS.name, reference.provider()),
            reason: "base_url has no host".to_owned(),
            fix: None,
        })?
        .to_owned();
    let layer = settings
        .and_then(|resolved| resolved.effective(&AI_PROVIDERS))
        .map(|effective| effective.layer);
    let allowed_domains = [host.clone()];

    let api_key = match &declaration.api_key {
        Some(raw) => {
            let secret_ref =
                SecretReference::parse(raw).map_err(|error| ModelFailure::SettingInvalid {
                    key: format!("{}.{}.api_key", AI_PROVIDERS.name, reference.provider()),
                    reason: format!("invalid Secret reference: {error}"),
                    fix: None,
                })?;
            let placeholder = format!("{}.{}.api_key", AI_PROVIDERS.name, reference.provider());
            let purpose = Purpose {
                placeholder: &placeholder,
                domain: Some(&host),
                domains: &allowed_domains,
                layer,
                run_id,
            };
            Some(secrets.resolve(&secret_ref, &purpose).await?)
        }
        None => None,
    };

    let mut headers: BTreeMap<String, SecretString> = BTreeMap::new();
    for (header_name, raw) in &declaration.headers {
        let secret_ref =
            SecretReference::parse(raw).map_err(|error| ModelFailure::SettingInvalid {
                key: format!(
                    "{}.{}.headers.{header_name}",
                    AI_PROVIDERS.name,
                    reference.provider()
                ),
                reason: format!("invalid Secret reference: {error}"),
                fix: None,
            })?;
        let placeholder = format!(
            "{}.{}.headers.{header_name}",
            AI_PROVIDERS.name,
            reference.provider()
        );
        let purpose = Purpose {
            placeholder: &placeholder,
            domain: Some(&host),
            domains: &allowed_domains,
            layer,
            run_id,
        };
        let resolved = secrets.resolve(&secret_ref, &purpose).await?;
        headers.insert(header_name.clone(), resolved);
    }

    let endpoint_config = EndpointConfig::new(declaration.base_url.clone(), api_key, headers)?;
    let model_endpoint = ModelEndpoint::of(settings, clock, owner).await;
    let adapter = OpenAiCompatibleAdapter::new(endpoint_config, model_endpoint, clock, charging)?;
    Ok(ResolvedProvider {
        reference,
        declaration,
        adapter,
    })
}

fn declared_providers(
    settings: Option<&Resolved>,
) -> Result<BTreeMap<String, DeclaredModelProvider>, ModelFailure> {
    let Some(resolved) = settings else {
        return Ok(BTreeMap::new());
    };
    serde_json::from_value(resolved.value(&AI_PROVIDERS).clone()).map_err(|error| {
        ModelFailure::SettingInvalid {
            key: AI_PROVIDERS.name.to_owned(),
            reason: format!("could not read declared providers: {error}"),
            fix: None,
        }
    })
}

/// Finds the closest provider name in `candidates` by Levenshtein distance
/// (returning `None` when no candidate is reasonably close or when `target` is
/// over-long).
fn closest_name<'a>(target: &str, candidates: &[&'a str]) -> Option<&'a str> {
    if target.len() > 64 {
        return None;
    }
    candidates
        .iter()
        .copied()
        .filter(|candidate| candidate.len() <= 64)
        .map(|candidate| (edit_distance(target, candidate), candidate))
        .filter(|(dist, candidate)| *dist <= target.len().max(candidate.len()).div_ceil(2).max(2))
        .min_by_key(|(dist, candidate)| (*dist, *candidate))
        .map(|(_, candidate)| candidate)
}

fn truncate_preview(input: &str, max_chars: usize) -> String {
    let mut chars = input.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::doc_markdown,
        reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
    )]

    use std::collections::BTreeMap;

    use futures_util::StreamExt as _;
    use goodfetch_engine::ledger::Reservation;
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_model_provider::{CallContext, ModelProvider as _};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::model::{
        ModelContent, ModelMessage, ModelReference, ModelRequest, ModelResponsePart,
        ModelToolChoice,
    };
    use goodfetch_protocol::settings::SettingsLayer;
    use httpmock::prelude::*;
    use serde_json::{Map, Value, json};
    use tokio_util::sync::CancellationToken;

    use super::{build_declared_provider, resolve_declared_provider, resolve_model_reference};
    use crate::classify::ModelFailure;
    use crate::test_run::with_live_run;

    fn resolved_from(value: Value) -> goodfetch_engine::settings::Resolved {
        let Value::Object(map) = value else {
            panic!("expected JSON object");
        };
        let mut flat = Map::new();
        flatten("", &map, &mut flat);
        let layers = Layers {
            run: Values::read(SettingsLayer::Run, &flat, Product::Collie).unwrap(),
            ..Layers::default()
        };
        resolve(&layers, Product::Collie, Product::Collie).unwrap()
    }

    fn flatten(prefix: &str, map: &Map<String, Value>, out: &mut Map<String, Value>) {
        for (k, v) in map {
            let full = if prefix.is_empty() {
                k.clone()
            } else {
                format!("{prefix}.{k}")
            };
            if full == "ai.providers" {
                out.insert(full, v.clone());
            } else if let Value::Object(nested) = v {
                flatten(&full, nested, out);
            } else {
                out.insert(full, v.clone());
            }
        }
    }

    /// Neither `model` nor `ai.model` configured fails with
    /// `model_not_configured` naming `ai.model` (ADR 0101).
    /// Covers: story:9-76, error:model_not_configured
    #[test]
    fn missing_model_returns_model_not_configured() {
        let settings = resolved_from(json!({}));
        let err = resolve_model_reference(None, Some(&settings)).unwrap_err();
        assert!(matches!(err, ModelFailure::NotConfigured { ref fix } if fix.contains("ai.model")));
        let call_err = err.into_call_error();
        assert_eq!(call_err.code(), "model_not_configured");
    }

    /// Per-call `model` overrides `ai.model` (ADR 0101).
    /// Covers: story:9-76
    #[test]
    fn per_call_model_overrides_ai_model_setting() {
        let settings = resolved_from(json!({ "ai": { "model": "lab/small" } }));
        assert_eq!(
            resolve_model_reference(None, Some(&settings))
                .unwrap()
                .as_str(),
            "lab/small"
        );
        assert_eq!(
            resolve_model_reference(Some("lab/large"), Some(&settings))
                .unwrap()
                .as_str(),
            "lab/large"
        );
    }

    /// Unknown provider fails with `setting_invalid` naming the closest
    /// declared provider (ADR 0101).
    /// Covers: story:9-78, error:setting_invalid
    #[test]
    fn unknown_provider_suggests_closest_declared_provider() {
        let settings = resolved_from(json!({
            "ai": {
                "providers": {
                    "local_lab": {
                        "format": "openai",
                        "base_url": "http://127.0.0.1:8080/v1"
                    }
                }
            }
        }));
        let reference = ModelReference::parse("local_lb/qwen3").unwrap();
        let err = resolve_declared_provider(&reference, Some(&settings)).unwrap_err();
        match err {
            ModelFailure::SettingInvalid {
                key,
                reason,
                fix: Some(fix),
            } => {
                assert_eq!(key, "ai.model");
                assert!(reason.contains("local_lb"));
                assert!(
                    fix.contains("local_lab"),
                    "expected suggestion in fix: {fix}"
                );
            }
            other => panic!("expected SettingInvalid with suggestion, got {other:?}"),
        }
    }

    fn ping_request() -> ModelRequest {
        ModelRequest {
            model: "lab/qwen3".to_owned(),
            messages: vec![ModelMessage::User {
                content: vec![ModelContent::Text {
                    text: "ping".to_owned(),
                }],
            }],
            tools: Vec::new(),
            tool_choice: ModelToolChoice::Auto,
            response_schema: None,
            max_output_tokens: Some(32),
        }
    }

    fn secrets_test_start_params(base_url: &str) -> Value {
        json!({
            "settings": {
                "ai": {
                    "model": "lab/qwen3",
                    "providers": {
                        "lab": {
                            "format": "openai",
                            "base_url": base_url,
                            "api_key": "env:MODEL_TEST_KEY",
                            "headers": { "x-provider-token": "env:MODEL_TEST_HDR" }
                        },
                        "missing": {
                            "format": "openai",
                            "base_url": base_url,
                            "api_key": "env:MODEL_MISSING_KEY"
                        }
                    }
                }
            }
        })
    }

    /// Declared provider `api_key` and `headers` resolve Secret references
    /// through `RunSecrets` scoped strictly to `base_url`'s host, reach the
    /// endpoint without leaking into `Debug` output, and fail with
    /// `secret_unavailable` when absent (ADRs 0015 and 0101; issue 829).
    /// Covers: story:9-78, error:secret_unavailable
    #[test]
    fn build_declared_provider_resolves_secrets_without_leaking_canary() {
        goodfetch_test_support::real_time_runtime().block_on(async {
            let server = MockServer::start_async().await;
            let api_canary = "sk-canary-never-leaks-999";
            let header_canary = "hdr-canary-never-leaks-777";
            let mock = server
                .mock_async(move |when, then| {
                    when.method(POST)
                        .path("/v1/chat/completions")
                        .header("authorization", format!("Bearer {api_canary}"))
                        .header("x-provider-token", header_canary);
                    then.status(200)
                        .header("content-type", "application/json")
                        .json_body(json!({
                            "id": "chatcmpl-sec-1",
                            "object": "chat.completion",
                            "created": 1_760_000_000_u64,
                            "model": "qwen3",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": r#"{"candidates":[]}"# },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7 }
                        }));
                })
                .await;

            let mut env = BTreeMap::new();
            env.insert("MODEL_TEST_KEY".to_owned(), api_canary.to_owned());
            env.insert("MODEL_TEST_HDR".to_owned(), header_canary.to_owned());
            let base_url = format!("{}/v1", server.base_url());
            let start_params = secrets_test_start_params(&base_url);

            let (debug_repr, answered, missing_code) =
                with_live_run(env, start_params, |run| async move {
                    let settings = run
                        .identity
                        .settings()
                        .map(goodfetch_engine::settings::RunSettings::resolved);
                    let reference = resolve_model_reference(None, settings).unwrap();
                    let resolved = build_declared_provider(
                        reference,
                        settings,
                        run.keys.secrets(),
                        Some(run.identity.id()),
                        run.identity.clock(),
                        run.identity.owner(),
                        Some(run.charging.clone()),
                    )
                    .await
                    .unwrap();

                    let debug_repr = format!("{resolved:?}");
                    let adapter = resolved.adapter.with_streaming(false);
                    let reservation = Reservation::default();
                    let cancel = CancellationToken::new();
                    let request = ping_request();
                    let parts: Vec<_> = adapter
                        .call(
                            &request,
                            CallContext {
                                run: &run.identity,
                                reservation: &reservation,
                                deadline: None,
                                cancellation: &cancel,
                            },
                        )
                        .collect()
                        .await;
                    let answered = parts
                        .iter()
                        .any(|p| matches!(p, Ok(ModelResponsePart::Done { .. })));

                    let missing_ref = ModelReference::parse("missing/qwen3").unwrap();
                    let missing_err = build_declared_provider(
                        missing_ref,
                        settings,
                        run.keys.secrets(),
                        Some(run.identity.id()),
                        run.identity.clock(),
                        run.identity.owner(),
                        None,
                    )
                    .await
                    .unwrap_err()
                    .into_call_error();

                    (debug_repr, answered, missing_err.code().to_owned())
                })
                .await;

            assert!(answered);
            assert!(!debug_repr.contains(api_canary));
            assert!(!debug_repr.contains(header_canary));
            assert_eq!(missing_code, "secret_unavailable");
            mock.assert_calls_async(1).await;
        });
    }
}
