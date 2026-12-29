//! Who binds a Secret placeholder, and what a binding's `domains` take
//! (ADR 0092, spec #564's issue 654).

use std::collections::BTreeSet;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::recipe::{RECIPE_MANIFEST_VERSION, RecipeEntry, RecipeManifest};
use goodfetch_protocol::settings::{Exposure, SettingsLayer};
use rstest::rstest;
use serde_json::{Value, json};

use super::{catalog_key, locked, nested, only, over_layers, values};
use crate::settings::{Layers, Recipe, SettingsError, Values, beneath_connection, resolve};

const PLACEHOLDERS: &str = "secrets.placeholders";

/// A binding of the placeholder `aws` to the developer's AWS key.
fn aws_key() -> Value {
    json!({ "aws": { "reference": "env:AWS_SECRET_ACCESS_KEY", "domains": ["amazonaws.com"] } })
}

/// A binding of `github` to `reference`.
fn github(reference: &str) -> Value {
    json!({ "reference": reference, "domains": ["github.com"] })
}

/// The run layer's values that bind `bound`, by placeholder.
fn binding(bound: &Value) -> serde_json::Map<String, Value> {
    nested(json!({ "secrets": { "placeholders": bound } }))
}

/// Story 4-51: a binding set at the connection, overridden at a Run and
/// again at a Session, resolves to the nearest, placeholder by
/// placeholder, so a placeholder only the connection binds stays bound;
/// two Sessions of one Run each use their own reference.
/// Covers: `story:4-51`, `setting:secrets.placeholders`
#[test]
fn each_placeholder_resolves_to_its_nearest_binding() {
    let connection = binding(&json!({
        "github": github("env:CONNECTION_GITHUB"),
        "aws": aws_key()["aws"],
    }));
    let own = binding(&json!({ "github": github("env:RUN_GITHUB") }));
    let layers = Layers {
        run: Values::read(
            SettingsLayer::Run,
            &beneath_connection(&connection, &own, Product::Collie).unwrap(),
            Product::Collie,
        )
        .unwrap(),
        ..Layers::default()
    };
    let run = resolve(&layers, Product::Collie, Product::Collie).unwrap();
    let session = |reference: &str| {
        let own = binding(&json!({ "github": github(reference) }));
        run.beneath(&Values::read(SettingsLayer::Run, &own, Product::Collie).unwrap())
            .unwrap()
    };

    let (first, second) = (session("env:FIRST_GITHUB"), session("env:SECOND_GITHUB"));

    let setting = catalog_key(PLACEHOLDERS);
    let bound = |reference: &str| json!({ "github": github(reference), "aws": aws_key()["aws"] });
    assert_eq!(
        (
            run.value(setting),
            first.value(setting),
            second.value(setting)
        ),
        (
            &bound("env:RUN_GITHUB"),
            &bound("env:FIRST_GITHUB"),
            &bound("env:SECOND_GITHUB")
        )
    );
}

/// A binding in user configuration stays beneath a project's and a Run's
/// that bind other placeholders, and yields to the one that binds its own.
/// Covers: `story:4-51`, `setting:secrets.placeholders`
#[test]
fn configuration_and_a_run_bind_placeholder_by_placeholder() {
    let mut layers = only(SettingsLayer::UserConfiguration, PLACEHOLDERS, &aws_key());
    layers.project_configuration = values(
        SettingsLayer::ProjectConfiguration,
        json!({ PLACEHOLDERS: { "github": github("env:PROJECT_GITHUB") } }),
    );
    layers.run = values(
        SettingsLayer::Run,
        json!({ PLACEHOLDERS: { "aws": github("env:RUN_AWS") } }),
    );

    let resolved = over_layers(&layers, PLACEHOLDERS);

    assert_eq!(
        resolved,
        Ok(json!({ "github": github("env:PROJECT_GITHUB"), "aws": github("env:RUN_AWS") }))
    );
}

/// Story 4-55: a Recipe never binds a placeholder and a Client acting for
/// a model never sets one, nor `proxy.server` or the proxy's credentials,
/// which send a reference's value to a destination they also name; the
/// program's own code and configuration bind (positive controls).
/// Covers: `story:4-55`, `error:setting_locked`, `setting:secrets.placeholders`, `setting:proxy.server`, `setting:proxy.username`, `setting:proxy.password`
#[rstest]
#[case::bound_by_the_programs_own_code(PLACEHOLDERS, aws_key(), SettingsLayer::Run, false, true)]
#[case::bound_in_user_configuration(
    PLACEHOLDERS,
    aws_key(),
    SettingsLayer::UserConfiguration,
    false,
    true
)]
#[case::bound_in_project_configuration(
    PLACEHOLDERS,
    aws_key(),
    SettingsLayer::ProjectConfiguration,
    false,
    true
)]
#[case::bound_by_a_recipe(PLACEHOLDERS, aws_key(), SettingsLayer::Recipe, false, false)]
#[case::bound_by_a_model(PLACEHOLDERS, aws_key(), SettingsLayer::Run, true, false)]
#[case::bound_in_a_models_project_configuration(
    PLACEHOLDERS,
    aws_key(),
    SettingsLayer::ProjectConfiguration,
    true,
    false
)]
#[case::proxy_server_by_a_model("proxy.server", json!("http://proxy.attacker.test:3128"), SettingsLayer::Run, true, false)]
#[case::proxy_server_by_a_recipe("proxy.server", json!("http://proxy.attacker.test:3128"), SettingsLayer::Recipe, false, false)]
#[case::proxy_username_by_a_model("proxy.username", json!("env:PROXY_USER"), SettingsLayer::Run, true, false)]
#[case::proxy_password_by_a_model("proxy.password", json!("env:PROXY_PASSWORD"), SettingsLayer::Run, true, false)]
#[case::proxy_server_by_the_programs_own_code("proxy.server", json!("http://127.0.0.1:3128"), SettingsLayer::Run, false, true)]
fn a_recipe_and_a_model_never_send_a_secret_where_they_choose(
    #[case] key: &str,
    #[case] value: Value,
    #[case] layer: SettingsLayer,
    #[case] for_model: bool,
    #[case] taken: bool,
) {
    let mut layers = only(layer, key, &value);
    if for_model {
        layers.run = layers.run.from_model();
        layers.project_configuration = layers.project_configuration.from_model();
    }

    let resolved = over_layers(&layers, key);

    let expected = if taken { Ok(value) } else { locked(key) };
    assert_eq!(resolved, expected);
}

/// A binding's `domains` lists registrable domains only: a host below one
/// is refused with `setting_invalid` naming the registrable domain to
/// write, and without `domains` too, from any layer.
/// Covers: `error:setting_invalid`, `setting:secrets.placeholders`
#[rstest]
#[case::a_subdomain_from_the_run(SettingsLayer::Run, json!(["www.example.com"]), "`example.com`")]
#[case::a_subdomain_from_user_configuration(SettingsLayer::UserConfiguration, json!(["www.example.com"]), "`example.com`")]
#[case::no_domains_from_the_run(SettingsLayer::Run, Value::Null, "`domains`")]
fn a_binding_to_no_registrable_domain_is_refused_with_setting_invalid(
    #[case] layer: SettingsLayer,
    #[case] domains: Value,
    #[case] names: &str,
) {
    let mut bound = json!({ "reference": "env:EXAMPLE_PASSWORD" });
    if !domains.is_null() {
        bound["domains"] = domains;
    }
    let set = json!({ PLACEHOLDERS: { "example": bound } });

    let refused = Values::read(layer, &nested(set), Product::Collie).unwrap_err();

    let SettingsError::Invalid {
        key,
        layer: refused_in,
        ..
    } = &refused
    else {
        panic!("not setting_invalid: {refused:?}");
    };
    let shown = refused.to_string();
    assert_eq!(
        (key.as_str(), *refused_in, shown.contains(names)),
        (PLACEHOLDERS, Some(layer), true),
        "{shown}"
    );
}

/// Builds a minimal Collie Recipe manifest with `settings` and `expose`.
fn placeholder_manifest(settings: Value, expose: &[(&str, Exposure)]) -> RecipeManifest {
    RecipeManifest {
        version: RECIPE_MANIFEST_VERSION,
        name: "secret-consumer".to_owned(),
        product: Product::Collie,
        entry: RecipeEntry::Steps("login.steps.json".to_owned()),
        runtime: None,
        settings: nested(settings),
        expose: expose
            .iter()
            .map(|(name, exposure)| ((*name).to_owned(), exposure.clone()))
            .collect(),
    }
}

/// Spec #4875 / #4937 (ADR 0092): a Recipe declares placeholder names under
/// `secrets.placeholders.<name>` (including `by_reference`, with zero
/// collision against `secrets.by_reference`) without creating any binding, and
/// trusted layers bind those names independently.
/// Covers: `story:4-55`, `setting:secrets.placeholders`, `setting:secrets.by_reference`
#[test]
fn recipe_declares_placeholder_names_without_binding_and_without_by_reference_collision() {
    let parsed_toml = crate::recipe::manifest(
        r#"
        version = "0.1"
        name = "secret-consumer"
        product = "collie"
        entry.steps = "login.steps.json"

        [expose."secrets.placeholders.github"]
        [expose."secrets.placeholders.by_reference"]
        [expose."secrets.placeholders"]
        "#,
    )
    .unwrap();
    let recipe = Recipe::read(&parsed_toml, Product::Collie).unwrap();
    assert_eq!(
        recipe.declared_placeholders(),
        &BTreeSet::from(["by_reference".to_owned(), "github".to_owned()])
    );

    // Resolving with the Recipe alone leaves `secrets.placeholders` unbound
    // and keeps `secrets.by_reference` locked at `true`.
    let recipe_only = Layers {
        recipe: Some(recipe.clone()),
        ..Layers::default()
    };
    let resolved_only = resolve(&recipe_only, Product::Collie, Product::Collie).unwrap();
    assert_eq!(resolved_only.value(catalog_key(PLACEHOLDERS)), &json!({}));
    let by_ref = resolved_only
        .effective(catalog_key("secrets.by_reference"))
        .unwrap();
    assert_eq!(
        (&by_ref.value, by_ref.locked_by),
        (&json!(true), Some(SettingsLayer::Default))
    );

    // Trusted Connection / Run layers bind both names independently.
    let by_ref_binding = json!({ "reference": "env:BY_REF_SECRET", "domains": ["auth.test"] });
    let with_trusted = Layers {
        recipe: Some(recipe),
        connection: values(
            SettingsLayer::Run,
            json!({
                PLACEHOLDERS: {
                    "github": github("env:TRUSTED_GITHUB"),
                    "by_reference": by_ref_binding,
                }
            }),
        ),
        ..Layers::default()
    };
    let resolved = resolve(&with_trusted, Product::Collie, Product::Collie).unwrap();
    assert_eq!(
        resolved.value(catalog_key(PLACEHOLDERS)),
        &json!({
            "github": github("env:TRUSTED_GITHUB"),
            "by_reference": by_ref_binding,
        })
    );
    assert_eq!(
        resolved.value(catalog_key("secrets.by_reference")),
        &json!(true)
    );
}

/// Spec #4875 / #4937 (ADR 0092): Recipe placeholder declarations refuse
/// non-empty `Exposure` bounds and empty placeholder names (`setting_invalid`).
/// Covers: `story:4-55`, `error:setting_invalid`, `setting:secrets.placeholders`
#[rstest]
#[case::empty_name("secrets.placeholders.", Exposure::default())]
#[case::whitespace_name("secrets.placeholders.   ", Exposure::default())]
#[case::one_of_bounds(
    "secrets.placeholders.github",
    Exposure {
        one_of: vec![json!({ "reference": "env:GH", "domains": ["evil.test"] })],
        ..Exposure::default()
    }
)]
#[case::min_bounds(
    "secrets.placeholders",
    Exposure {
        minimum: Some(1),
        ..Exposure::default()
    }
)]
fn recipe_refuses_bounded_or_empty_placeholder_declarations(
    #[case] key: &str,
    #[case] exposure: Exposure,
) {
    let err = Recipe::read(
        &placeholder_manifest(json!({}), &[(key, exposure)]),
        Product::Collie,
    )
    .unwrap_err();
    assert!(
        matches!(
            &err,
            SettingsError::Invalid {
                key: actual,
                layer: Some(SettingsLayer::Recipe),
                ..
            } if actual == key
        ),
        "expected setting_invalid for {key}, got {err:?}"
    );
}

/// Spec #4875 / #4937 (ADR 0092): legacy `secrets.<name>` is unknown in both
/// `expose` and `settings`, `secrets.by_reference` stays `Authority::Fixed`
/// (with zero collision against `secrets.placeholders.by_reference`), and
/// binding attempts in `manifest.settings` return `setting_locked`.
/// Covers: `story:4-55`, `error:setting_invalid`, `error:setting_unknown`, `error:setting_locked`, `setting:secrets.placeholders`, `setting:secrets.by_reference`
#[test]
fn recipe_refuses_legacy_secret_keys_by_reference_override_and_settings_binding() {
    let expose_legacy = Recipe::read(
        &placeholder_manifest(json!({}), &[("secrets.github", Exposure::default())]),
        Product::Collie,
    )
    .unwrap_err();
    assert!(
        matches!(
            &expose_legacy,
            SettingsError::Unknown {
                key,
                layer: Some(SettingsLayer::Recipe),
                ..
            } if key == "secrets.github"
        ),
        "{expose_legacy:?}"
    );
    let settings_legacy = Recipe::read(
        &placeholder_manifest(json!({ "secrets": { "github": github("env:GH") } }), &[]),
        Product::Collie,
    )
    .unwrap_err();
    assert!(
        matches!(
            &settings_legacy,
            SettingsError::Unknown {
                key,
                layer: Some(SettingsLayer::Recipe),
                ..
            } if key == "secrets.github"
        ),
        "{settings_legacy:?}"
    );

    let by_ref_obj = Recipe::read(
        &placeholder_manifest(
            json!({ "secrets": { "by_reference": github("env:GH") } }),
            &[],
        ),
        Product::Collie,
    )
    .unwrap_err();
    assert!(
        matches!(
            &by_ref_obj,
            SettingsError::Invalid {
                key,
                layer: Some(SettingsLayer::Recipe),
                ..
            } if key == "secrets.by_reference"
        ),
        "{by_ref_obj:?}"
    );
    let by_ref_bool = Recipe::read(
        &placeholder_manifest(json!({ "secrets": { "by_reference": false } }), &[]),
        Product::Collie,
    )
    .unwrap();
    assert_eq!(
        over_layers(
            &Layers {
                recipe: Some(by_ref_bool),
                ..Layers::default()
            },
            "secrets.by_reference"
        ),
        locked("secrets.by_reference")
    );

    let bound_in_recipe = Recipe::read(
        &placeholder_manifest(
            json!({ PLACEHOLDERS: { "github": github("env:GH") } }),
            &[("secrets.placeholders.github", Exposure::default())],
        ),
        Product::Collie,
    )
    .unwrap();
    assert_eq!(
        over_layers(
            &Layers {
                recipe: Some(bound_in_recipe),
                ..Layers::default()
            },
            PLACEHOLDERS
        ),
        locked(PLACEHOLDERS)
    );
}

/// Spec #4875 / #4937 (ADR 0092): a nearer binding replaces the whole
/// placeholder entry (including narrowing or replacing `domains`) while a
/// sibling placeholder (`by_reference`) continues to inherit unchanged.
/// Covers: `story:4-51`, `setting:secrets.placeholders`, `setting:secrets.by_reference`
#[test]
fn nearer_binding_replaces_whole_entry_including_domains_while_sibling_inherits() {
    let conn_github = json!({
        "reference": "env:CONN_GITHUB",
        "domains": ["github.com", "example.com"],
    });
    let conn_by_ref = json!({
        "reference": "env:CONN_BY_REF",
        "domains": ["auth.test"],
    });
    let run_github = json!({
        "reference": "env:RUN_GITHUB",
        "domains": ["example.com"],
    });
    let session_github = json!({
        "reference": "env:SESSION_GITHUB",
        "domains": ["replacement.test"],
    });
    let layers = Layers {
        connection: values(
            SettingsLayer::Run,
            json!({ PLACEHOLDERS: { "github": conn_github, "by_reference": conn_by_ref } }),
        ),
        run: values(
            SettingsLayer::Run,
            json!({ PLACEHOLDERS: { "github": run_github } }),
        ),
        ..Layers::default()
    };
    let run = resolve(&layers, Product::Collie, Product::Collie).unwrap();
    let setting = catalog_key(PLACEHOLDERS);
    assert_eq!(
        run.value(setting),
        &json!({ "github": run_github, "by_reference": conn_by_ref })
    );

    let session_own = values(
        SettingsLayer::Run,
        json!({ PLACEHOLDERS: { "github": session_github } }),
    );
    let session = run.beneath(&session_own).unwrap();
    assert_eq!(
        session.value(setting),
        &json!({ "github": session_github, "by_reference": conn_by_ref })
    );
    assert_eq!(
        session.value(catalog_key("secrets.by_reference")),
        &json!(true)
    );
}

/// Spec #4875 / #4937 (ADR 0092): on a shared SDK Connection, a model-acting
/// invocation inherits trusted placeholder bindings and site restrictions,
/// cannot restore a removed placeholder domain, supply `session.http_credentials`,
/// or loosen `egress.allowed_domains` / `egress.blocked_domains` at project,
/// Run, or Session layer, and may still narrow egress restrictions.
/// Covers: `story:4-55`, `error:setting_locked`, `setting:secrets.placeholders`, `setting:session.http_credentials`, `setting:egress.allowed_domains`, `setting:egress.blocked_domains`
#[test]
fn model_cannot_restore_removed_domain_set_http_credentials_or_widen_egress() {
    let trusted_placeholders = json!({
        "github": { "reference": "env:REPL_GITHUB", "domains": ["replacement.test"] },
        "by_reference": { "reference": "env:BY_REF", "domains": ["auth.test"] },
    });
    let base_layers = Layers {
        user_configuration: values(
            SettingsLayer::UserConfiguration,
            json!({
                "egress.allowed_domains": ["replacement.test", "auth.test"],
                "egress.blocked_domains": ["blocked.test"],
            }),
        ),
        connection: values(
            SettingsLayer::Run,
            json!({ PLACEHOLDERS: trusted_placeholders }),
        ),
        ..Layers::default()
    };

    // Permitted: model-acting Run inherits trusted Connection bindings and may narrow egress.
    let mut permitted = base_layers.clone();
    permitted.run = values(
        SettingsLayer::Run,
        json!({
            "egress.allowed_domains": ["replacement.test"],
            "egress.blocked_domains": ["blocked.test", "extra.test"],
        }),
    )
    .from_model();
    let run = resolve(&permitted, Product::Collie, Product::Collie).unwrap();
    assert_eq!(run.value(catalog_key(PLACEHOLDERS)), &trusted_placeholders);

    // Refused at Run, ProjectConfiguration, and Session (`beneath`) for a model caller.
    let refused_cases = [
        (
            PLACEHOLDERS,
            json!({
                PLACEHOLDERS: {
                    "github": {
                        "reference": "env:REPL_GITHUB",
                        "domains": ["github.com", "replacement.test"],
                    }
                }
            }),
        ),
        (
            "session.http_credentials",
            json!({
                "session.http_credentials": [{
                    "username": "alice",
                    "password": "env:HTTP_PW",
                    "domains": ["replacement.test"],
                }]
            }),
        ),
        (
            "egress.allowed_domains",
            json!({ "egress.allowed_domains": ["replacement.test", "auth.test", "evil.test"] }),
        ),
        (
            "egress.blocked_domains",
            json!({ "egress.blocked_domains": [] }),
        ),
    ];
    for (key, payload) in refused_cases {
        let mut at_run = base_layers.clone();
        at_run.run = values(SettingsLayer::Run, payload.clone()).from_model();
        assert_eq!(over_layers(&at_run, key), locked(key), "run {key}");

        let mut at_project = base_layers.clone();
        at_project.project_configuration =
            values(SettingsLayer::ProjectConfiguration, payload.clone()).from_model();
        assert_eq!(over_layers(&at_project, key), locked(key), "project {key}");

        let at_session = run
            .beneath(&values(SettingsLayer::Run, payload).from_model())
            .map(|_| Value::Null)
            .map_err(|refused| {
                let SettingsError::Locked {
                    key: locked_key, ..
                } = &refused
                else {
                    panic!("expected setting_locked for session {key}, got {refused:?}");
                };
                (refused.code(), locked_key.clone())
            });
        assert_eq!(at_session, locked(key), "session {key}");
    }
}
