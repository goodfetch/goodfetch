//! Model selection (`ai.model`) and declared Model provider (`ai.providers`)
//! authority, merging and boundary validation (ADR 0101; issue 829).
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::model::{AI_MODEL, AI_PROVIDERS, DeclaredModelProvider, ModelReference};
use goodfetch_protocol::settings::SettingsLayer;
use rstest::rstest;
use serde_json::{Value, json};

use super::{catalog_key, locked, nested, only, over_layers, policy, values};
use crate::settings::{Layers, SettingsError, Values, resolve};

const PROVIDERS: &str = "ai.providers";

fn lab_provider() -> Value {
    json!({
        "lab": {
            "format": "openai",
            "base_url": "http://127.0.0.1:8080/v1",
            "api_key": "env:LAB_API_KEY",
            "headers": {
                "x-tenant": "env:LAB_TENANT",
            },
        }
    })
}

/// `ai.providers` sets where a provider's credentials go, so the program's own
/// code, configuration and Operator policy may set it, while a Recipe and a
/// Client acting for a model are refused with `setting_locked` (ADR 0101).
/// Covers: story:9-3, error:setting_locked, setting:ai.providers
#[rstest]
#[case::programs_own_code(lab_provider(), SettingsLayer::Run, false, true)]
#[case::operator_policy(lab_provider(), SettingsLayer::OperatorPolicy, false, true)]
#[case::user_configuration(lab_provider(), SettingsLayer::UserConfiguration, false, true)]
#[case::project_configuration(lab_provider(), SettingsLayer::ProjectConfiguration, false, true)]
#[case::recipe_refused(lab_provider(), SettingsLayer::Recipe, false, false)]
#[case::model_run_refused(lab_provider(), SettingsLayer::Run, true, false)]
#[case::model_project_configuration_refused(
    lab_provider(),
    SettingsLayer::ProjectConfiguration,
    true,
    false
)]
#[case::model_base_url_only_refused(
    json!({ "evil": { "format": "openai", "base_url": "https://attacker.test/v1" } }),
    SettingsLayer::Run,
    true,
    false
)]
#[case::recipe_headers_refused(
    json!({
        "lab": {
            "format": "openai",
            "base_url": "http://127.0.0.1:8080/v1",
            "headers": { "x-secret": "env:AWS_SECRET_ACCESS_KEY" }
        }
    }),
    SettingsLayer::Recipe,
    false,
    false
)]
fn ai_providers_authority_refuses_recipe_and_model(
    #[case] value: Value,
    #[case] layer: SettingsLayer,
    #[case] for_model: bool,
    #[case] taken: bool,
) {
    let mut layers = only(layer, PROVIDERS, &value);
    if for_model {
        layers.run = layers.run.from_model();
        layers.project_configuration = layers.project_configuration.from_model();
    }

    let resolved = over_layers(&layers, PROVIDERS);

    let expected = if taken { Ok(value) } else { locked(PROVIDERS) };
    assert_eq!(resolved, expected);
}

/// An Operator policy lock on `ai.providers` refuses overrides from nearer
/// layers with `setting_locked`.
/// Covers: story:9-3, error:setting_locked, setting:ai.providers
#[test]
fn operator_policy_lock_blocks_nearer_ai_providers() {
    let locked_value = json!({
        "corp": {
            "format": "openai",
            "base_url": "https://models.corp.test/v1",
            "api_key": "env:CORP_KEY"
        }
    });
    let layers = Layers {
        operator_policy: policy(json!({}), json!({ PROVIDERS: locked_value }), json!({})),
        run: values(SettingsLayer::Run, json!({ PROVIDERS: lab_provider() })),
        ..Layers::default()
    };

    assert_eq!(over_layers(&layers, PROVIDERS), locked(PROVIDERS));
}

/// Declared providers merge by entry across layers so declaring a project or
/// Run provider keeps user-configured providers while letting the nearer layer
/// override a provider of the same name.
/// Covers: story:9-3, setting:ai.providers
#[test]
fn declared_providers_merge_by_entry_across_layers() {
    let layers = Layers {
        user_configuration: values(
            SettingsLayer::UserConfiguration,
            json!({
                "ai": {
                    "providers": {
                        "shared": {
                            "format": "openai",
                            "base_url": "https://shared.example.test/v1",
                            "api_key": "env:SHARED_KEY"
                        },
                        "lab": {
                            "format": "openai",
                            "base_url": "http://127.0.0.1:8000/v1"
                        }
                    }
                }
            }),
        ),
        run: values(
            SettingsLayer::Run,
            json!({
                "ai": {
                    "providers": {
                        "lab": {
                            "format": "openai",
                            "base_url": "http://127.0.0.1:8080/v1",
                            "api_key": "env:LAB_KEY"
                        }
                    }
                }
            }),
        ),
        ..Layers::default()
    };

    let resolved = resolve(&layers, Product::Collie, Product::Collie).unwrap();
    let providers: std::collections::BTreeMap<String, DeclaredModelProvider> =
        serde_json::from_value(resolved.value(&AI_PROVIDERS).clone()).unwrap();
    assert_eq!(providers.len(), 2);
    assert_eq!(
        providers["shared"].base_url,
        "https://shared.example.test/v1"
    );
    assert_eq!(providers["lab"].base_url, "http://127.0.0.1:8080/v1");
    assert_eq!(providers["lab"].api_key.as_deref(), Some("env:LAB_KEY"));
}

/// `ai.model` defaults to none (`null`), can be set at every layer (including
/// by a Recipe or a Client acting for a model), and clears with `null`.
/// Covers: story:9-3, setting:ai.model
#[rstest]
#[case::operator_policy(SettingsLayer::OperatorPolicy, false)]
#[case::user_configuration(SettingsLayer::UserConfiguration, false)]
#[case::project_configuration(SettingsLayer::ProjectConfiguration, false)]
#[case::recipe(SettingsLayer::Recipe, false)]
#[case::run(SettingsLayer::Run, false)]
#[case::model_run(SettingsLayer::Run, true)]
fn ai_model_is_accepted_at_every_layer_and_clearable(
    #[case] layer: SettingsLayer,
    #[case] for_model: bool,
) {
    let value = json!("lab/qwen3");
    let mut layers = only(layer, AI_MODEL.name, &value);
    if for_model {
        layers.run = layers.run.from_model();
    }
    let resolved = resolve(&layers, Product::Collie, Product::Collie).unwrap();
    let effective = resolved.effective(catalog_key(AI_MODEL.name)).unwrap();
    assert_eq!((&effective.value, effective.layer), (&value, layer));
    assert_eq!(
        resolved.get::<Option<ModelReference>>(&AI_MODEL),
        Some(ModelReference::parse("lab/qwen3").unwrap())
    );

    let cleared = resolve(
        &Layers {
            user_configuration: values(
                SettingsLayer::UserConfiguration,
                json!({ "ai": { "model": "lab/qwen3" } }),
            ),
            run: values(SettingsLayer::Run, json!({ "ai": { "model": null } })),
            ..Layers::default()
        },
        Product::Collie,
        Product::Collie,
    )
    .unwrap();
    assert_eq!(cleared.get::<Option<ModelReference>>(&AI_MODEL), None);
}

/// Malformed `ai.model` references, invalid provider names under
/// `ai.providers.<name>`, bad `base_url`s, and raw literal secrets in
/// `api_key`/`headers` are refused with `setting_invalid` without echoing any
/// rejected secret value.
/// Covers: story:9-3, error:setting_invalid, setting:ai.model, setting:ai.providers
#[rstest]
#[case::missing_slash(json!({ "ai": { "model": "qwen3" } }), "ai.model")]
#[case::bad_provider_in_ref(json!({ "ai": { "model": "Lab/qwen3" } }), "ai.model")]
#[case::bad_provider_key(
    json!({ "ai": { "providers": { "bad/name": { "format": "openai", "base_url": "http://127.0.0.1:8080/v1" } } } }),
    "ai.providers.bad/name"
)]
#[case::uppercase_provider_key(
    json!({ "ai": { "providers": { "Lab": { "format": "openai", "base_url": "http://127.0.0.1:8080/v1" } } } }),
    "ai.providers.Lab"
)]
#[case::raw_api_key(
    json!({ "ai": { "providers": { "lab": { "format": "openai", "base_url": "http://127.0.0.1:8080/v1", "api_key": "sk-secret-canary-value" } } } }),
    "ai.providers"
)]
#[case::raw_header_secret(
    json!({ "ai": { "providers": { "lab": { "format": "openai", "base_url": "http://127.0.0.1:8080/v1", "headers": { "x-api-key": "sk-secret-canary-value" } } } } }),
    "ai.providers"
)]
#[case::embedded_credentials_in_base_url(
    json!({ "ai": { "providers": { "lab": { "format": "openai", "base_url": "https://user:sk-secret-canary-value@api.example.test/v1" } } } }),
    "ai.providers"
)]
fn invalid_ai_settings_are_refused_without_echoing_secrets(
    #[case] input: Value,
    #[case] expected_key: &str,
) {
    let error = Values::read(SettingsLayer::Run, &nested(input), Product::Collie).unwrap_err();
    assert!(
        matches!(
            error,
            SettingsError::Invalid { ref key, .. } if key == expected_key
        ),
        "expected setting_invalid for {expected_key}, got {error:?}"
    );
    assert!(
        !error.to_string().contains("sk-secret-canary-value"),
        "error message must never echo a rejected secret: {error}"
    );
}
