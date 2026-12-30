//! The settings resolver through its interface, in process (spec #213's
//! module seam): layers given as the files and values each layer writes.

use std::time::Duration;

use goodfetch_protocol::catalog::{Product, Setting};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::recipe::{RECIPE_MANIFEST_VERSION, RecipeEntry, RecipeManifest};
use goodfetch_protocol::secrets::RUN_STATE_KEY_REFERENCE;
use goodfetch_protocol::settings::{
    Exposure, RunOrigin, SettingLimit, SettingsLayer, TIMEOUT_NAVIGATION, TIMEOUT_RUN,
    WeakenedSetting,
};
use proptest::prelude::*;
use rstest::rstest;
use serde_json::{Map, Value, json};

use super::{
    HostDefaults, Layers, Policy, Recipe, Resolved, SettingsError, SettingsFiles, Values,
    check_environment, configuration, get_or_default, operator_policy, resolve, rewrite,
};
use crate::home::Home;

fn nested(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => panic!("settings are a table"),
    }
}

fn values(layer: SettingsLayer, value: Value) -> Values {
    Values::read(layer, &nested(value), Product::Foxhound).unwrap()
}

fn policy(settings: Value, lock: Value, cap: Value) -> Policy {
    Policy {
        settings: values(SettingsLayer::OperatorPolicy, settings),
        lock: values(SettingsLayer::OperatorPolicy, lock),
        cap: values(SettingsLayer::OperatorPolicy, cap),
        group_members: std::collections::BTreeMap::new(),
        version: Some("sha256:0123456789abcdef".to_owned()),
        managed: None,
    }
}

fn recipe(settings: Value, expose: &[(&str, Exposure)]) -> Recipe {
    Recipe::read(
        &RecipeManifest {
            version: RECIPE_MANIFEST_VERSION,
            name: "listings".to_owned(),
            product: Product::Foxhound,
            entry: RecipeEntry::Steps("listings.steps.json".to_owned()),
            runtime: None,
            settings: nested(settings),
            expose: expose
                .iter()
                .map(|(key, exposure)| ((*key).to_owned(), exposure.clone()))
                .collect(),
        },
        Product::Foxhound,
    )
    .unwrap()
}

/// The layers with `value` for `key` in `layer` alone.
fn only(layer: SettingsLayer, key: &str, value: &Value) -> Layers {
    let set = json!({ key: value });
    let mut layers = Layers::default();
    match layer {
        SettingsLayer::OperatorPolicy => {
            layers.operator_policy = policy(set, json!({}), json!({}));
        }
        SettingsLayer::UserConfiguration => {
            layers.user_configuration = values(layer, set);
        }
        SettingsLayer::GroupMember => {
            layers.group_member = values(layer, set);
        }
        SettingsLayer::ProjectConfiguration => {
            layers.project_configuration = values(layer, set);
        }
        SettingsLayer::Recipe => layers.recipe = Some(recipe(set, &[])),
        SettingsLayer::Run => layers.run = values(layer, set),
        SettingsLayer::Default => {}
    }
    layers
}

/// The catalog's setting named `name`.
fn catalog_key(name: &str) -> &'static Setting {
    super::setting(name).expect("a key of the catalog")
}

fn resolved(layers: &Layers) -> Resolved {
    resolve(layers, Product::Foxhound, Product::Foxhound).unwrap()
}

fn refusal(layers: &Layers) -> SettingsError {
    resolve(layers, Product::Foxhound, Product::Foxhound).unwrap_err()
}

fn every_layer_sets_navigation() -> Layers {
    Layers {
        host: HostDefaults::default(),
        operator_policy: policy(
            json!({ "timeout": { "navigation": 1_000 } }),
            json!({}),
            json!({}),
        ),
        user_configuration: values(
            SettingsLayer::UserConfiguration,
            json!({ "timeout": { "navigation": 2_000 } }),
        ),
        group_member: Values::default(),
        project_configuration: values(
            SettingsLayer::ProjectConfiguration,
            json!({ "timeout.navigation": 3_000 }),
        ),
        recipe: Some(recipe(
            json!({ "timeout": { "navigation": 4_000 } }),
            &[("timeout.navigation", Exposure::default())],
        )),
        registered: Values::default(),
        connection: Values::default(),
        run: values(
            SettingsLayer::Run,
            json!({ "timeout": { "navigation": 5_000 } }),
        )
        .from_origin(RunOrigin::Settings),
    }
}

/// Covers: `story:3-86`, `setting:timeout.navigation`
#[test]
fn the_highest_layer_that_sets_a_value_wins_where_nothing_locked_it() {
    let effective = resolved(&every_layer_sets_navigation());

    let navigation = effective
        .effective(catalog_key("timeout.navigation"))
        .unwrap();
    assert_eq!(
        (
            &navigation.value,
            navigation.layer,
            navigation.origin,
            navigation.locked_by
        ),
        (
            &json!(5_000),
            SettingsLayer::Run,
            Some(RunOrigin::Settings),
            None
        )
    );
}

/// Covers: `story:3-86`
#[rstest]
#[case::the_default(SettingsLayer::Default, json!(30_000))]
#[case::the_operator_policy(SettingsLayer::OperatorPolicy, json!(1_000))]
#[case::user_configuration(SettingsLayer::UserConfiguration, json!(1_000))]
#[case::project_configuration(SettingsLayer::ProjectConfiguration, json!(1_000))]
#[case::the_recipe(SettingsLayer::Recipe, json!(1_000))]
#[case::the_run(SettingsLayer::Run, json!(1_000))]
fn a_value_set_in_one_layer_is_the_effective_one_with_that_layer(
    #[case] layer: SettingsLayer,
    #[case] value: Value,
) {
    let effective = resolved(&only(layer, "timeout.navigation", &value));

    let navigation = effective
        .effective(catalog_key("timeout.navigation"))
        .unwrap();
    assert_eq!((&navigation.value, navigation.layer), (&value, layer));
}

/// `null` clears a setting that can be cleared, over a lower layer's value
/// (ADR 0083's three states).
///
/// Covers: `story:3-86`, `setting:timeout.run`
#[test]
fn null_from_the_run_clears_a_lower_layers_value() {
    let mut layers = only(SettingsLayer::Run, "timeout.run", &Value::Null);
    layers.user_configuration = values(
        SettingsLayer::UserConfiguration,
        json!({ "timeout": { "run": 3_600_000 } }),
    );

    let effective = resolved(&layers);

    let run = effective.effective(catalog_key("timeout.run")).unwrap();
    assert_eq!((&run.value, run.layer), (&Value::Null, SettingsLayer::Run));
}

/// A setting reads as its kind's type: a clearable one as an `Option`,
/// `None` once a layer cleared it.
///
/// Covers: `story:3-86`, `setting:timeout.run`, `setting:timeout.navigation`
#[test]
fn a_setting_reads_as_its_kind_and_a_cleared_one_as_none() {
    let set = resolved(&only(SettingsLayer::Run, "timeout.run", &json!(3_600_000)));
    let cleared = resolved(&only(SettingsLayer::Run, "timeout.run", &Value::Null));

    assert_eq!(
        (
            set.get::<Option<Duration>>(&TIMEOUT_RUN),
            cleared.get::<Option<Duration>>(&TIMEOUT_RUN),
            set.get::<Duration>(&TIMEOUT_NAVIGATION),
        ),
        (
            Some(Duration::from_secs(3_600)),
            None,
            Duration::from_secs(30)
        )
    );
}

/// A Run of a Product that does not honour a key reads its catalog
/// default, as a scope that resolved no settings does.
///
/// Covers: `story:3-86`, `setting:provenance.log`, `setting:crawl.max_requests`
#[test]
fn a_key_the_runs_product_does_not_honour_reads_as_its_catalog_default() {
    let collie = resolve(&Layers::default(), Product::Collie, Product::Collie).unwrap();
    let provenance_log = super::setting("provenance.log").unwrap();
    let max_requests = super::setting("crawl.max_requests").unwrap();

    assert_eq!(
        (
            collie.effective(provenance_log).is_none(),
            collie.get::<bool>(provenance_log),
            collie.get::<Option<u64>>(max_requests),
            get_or_default::<bool>(None, provenance_log),
        ),
        (true, true, None, true)
    );
}

/// Reading a setting as a type its kind is not is a mistake of the
/// reading code, refused at once rather than read as some default.
///
/// Covers: `story:3-86`, `setting:timeout.navigation`
#[test]
fn a_setting_read_as_another_kind_is_refused() {
    let effective = resolved(&Layers::default());

    let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        effective.get::<u64>(&TIMEOUT_NAVIGATION)
    }));

    assert!(read.is_err(), "{read:?}");
}

/// Covers: `story:3-86`, `setting:egress.offline`
#[rstest]
#[case::by_default(None, false)]
#[case::from_user_configuration(Some(true), true)]
fn offline_is_off_unless_a_layer_turns_it_on(#[case] set: Option<bool>, #[case] offline: bool) {
    let layers = set.map_or_else(Layers::default, |value| {
        only(
            SettingsLayer::UserConfiguration,
            "egress.offline",
            &json!(value),
        )
    });

    let effective = resolved(&layers);

    assert_eq!(
        effective.get::<bool>(catalog_key("egress.offline")),
        offline
    );
}

/// Covers: `story:3-86`, `story:3-88`
#[rstest]
#[case::user_configuration(SettingsLayer::UserConfiguration)]
#[case::project_configuration(SettingsLayer::ProjectConfiguration)]
#[case::the_recipe(SettingsLayer::Recipe)]
#[case::the_run(SettingsLayer::Run)]
fn an_operator_policy_lock_refuses_every_higher_layers_value(#[case] layer: SettingsLayer) {
    let mut layers = only(layer, "timeout.navigation", &json!(9_000));
    layers.operator_policy = policy(
        json!({}),
        json!({ "timeout": { "navigation": 10_000 } }),
        json!({}),
    );

    let refused = refusal(&layers);

    assert_eq!(
        refused,
        SettingsError::Locked {
            key: "timeout.navigation".to_owned(),
            layer,
            limit: SettingLimit {
                key: "timeout.navigation".to_owned(),
                value: json!(10_000),
                layer: SettingsLayer::OperatorPolicy,
                origin: None,
            },
            fix: "ask the operator to change the Operator policy's lock on `timeout.navigation`"
                .to_owned(),
        }
    );
}

/// A program's registered handler is the run layer's value with the origin
/// `registered`, which the program never wrote: a lock, from an Operator
/// policy or a Recipe, wins over it with no refusal (ADR 0104's amendment
/// of ADR 0083).
#[rstest]
#[case::by_an_operator_policy(
    Layers {
        operator_policy: policy(json!({}), json!({ "timeout": { "navigation": 10_000 } }), json!({})),
        ..Layers::default()
    },
    SettingsLayer::OperatorPolicy,
    json!(10_000)
)]
#[case::by_a_recipe(
    Layers {
        recipe: Some(recipe(json!({ "timeout": { "navigation": 4_000 } }), &[])),
        ..Layers::default()
    },
    SettingsLayer::Recipe,
    json!(4_000)
)]
fn a_lock_wins_over_a_registered_value_with_no_refusal(
    #[case] mut layers: Layers,
    #[case] locking: SettingsLayer,
    #[case] locked: Value,
) {
    layers.registered = values(
        SettingsLayer::Run,
        json!({ "timeout": { "navigation": 9_000 } }),
    );

    let effective = resolved(&layers);

    let navigation = effective
        .effective(catalog_key("timeout.navigation"))
        .unwrap();
    assert_eq!(
        (
            &navigation.value,
            navigation.layer,
            navigation.origin,
            navigation.locked_by
        ),
        (&locked, locking, None, Some(locking))
    );
}

/// `proxy.provider` as `config.explain` shows it: its value, layer and
/// origin.
fn explained_provider(layers: &Layers) -> (Value, SettingsLayer, Option<RunOrigin>) {
    let explained = resolved(layers).explain(&["proxy.provider".to_owned()], Vec::new());
    let [provider] = explained.settings.as_slice() else {
        panic!("one key explained: {explained:?}");
    };
    (provider.value.clone(), provider.layer, provider.origin)
}

/// A Connection's only SDK handler of a kind one setting chooses is that
/// setting's run-layer value with the origin `registered`, which
/// configuration does not replace (ADR 0104's amendment of ADR 0083).
#[test]
fn a_registered_value_beats_configuration_and_shows_its_origin() {
    let layers = Layers {
        user_configuration: values(
            SettingsLayer::UserConfiguration,
            json!({ "proxy": { "provider": "bright_data" } }),
        ),
        project_configuration: values(
            SettingsLayer::ProjectConfiguration,
            json!({ "proxy": { "provider": "oxylabs" } }),
        ),
        registered: values(
            SettingsLayer::Run,
            json!({ "proxy": { "provider": "my_pool" } }),
        ),
        ..Layers::default()
    };

    assert_eq!(
        explained_provider(&layers),
        (
            json!("my_pool"),
            SettingsLayer::Run,
            Some(RunOrigin::Registered)
        )
    );
}

/// Every other run-layer value replaces a registered one: a call's
/// argument, a scope's `settings`, a CLI flag or a form (ADR 0104).
#[rstest]
#[case::argument(RunOrigin::Argument)]
#[case::settings(RunOrigin::Settings)]
#[case::flag(RunOrigin::Flag)]
#[case::form(RunOrigin::Form)]
fn every_other_run_layer_value_replaces_a_registered_one(#[case] origin: RunOrigin) {
    let layers = Layers {
        registered: values(
            SettingsLayer::Run,
            json!({ "proxy": { "provider": "my_pool" } }),
        ),
        run: values(
            SettingsLayer::Run,
            json!({ "proxy": { "provider": "apify" } }),
        )
        .from_origin(origin),
        ..Layers::default()
    };

    assert_eq!(
        explained_provider(&layers),
        (json!("apify"), SettingsLayer::Run, Some(origin))
    );
}

/// Covers: `story:3-88`, `story:3-89`
#[test]
fn a_locked_value_says_the_layer_that_locked_it() {
    let layers = Layers {
        operator_policy: policy(
            json!({}),
            json!({ "network": { "resolve": { "staging.example": ["127.0.0.1"] } } }),
            json!({}),
        ),
        ..Layers::default()
    };

    let effective = resolved(&layers);

    let resolve = effective.effective(catalog_key("network.resolve")).unwrap();
    assert_eq!(
        (&resolve.value, resolve.layer, resolve.locked_by),
        (
            &json!({ "staging.example": ["127.0.0.1"] }),
            SettingsLayer::OperatorPolicy,
            Some(SettingsLayer::OperatorPolicy)
        )
    );
}

/// Covers: `story:3-134`, `setting:network.resolve`
#[test]
fn resolve_gives_each_host_its_addresses_for_a_resolvers_mapping() {
    let effective = resolved(&only(
        SettingsLayer::UserConfiguration,
        "network.resolve",
        &json!({ "staging.example": ["127.0.0.1", "::1"] }),
    ));

    assert_eq!(
        effective.hosts(catalog_key("network.resolve")),
        [(
            "staging.example".to_owned(),
            vec![
                std::net::IpAddr::from([127, 0, 0, 1]),
                std::net::IpAddr::from(std::net::Ipv6Addr::LOCALHOST)
            ]
        )]
    );
}

/// Covers: `story:3-134`, `setting:network.resolve`
#[rstest]
#[case::the_operator_policy(SettingsLayer::OperatorPolicy)]
#[case::user_configuration(SettingsLayer::UserConfiguration)]
#[case::project_configuration(SettingsLayer::ProjectConfiguration)]
#[case::the_recipe(SettingsLayer::Recipe)]
#[case::the_run(SettingsLayer::Run)]
fn resolve_maps_host_names_from_every_layer(#[case] layer: SettingsLayer) {
    let mapping = json!({ "staging.example": ["127.0.0.1", "::1"] });

    let effective = resolved(&only(layer, "network.resolve", &mapping));

    assert_eq!(effective.value(catalog_key("network.resolve")), &mapping);
}

/// Covers: `story:3-87`
#[test]
fn a_recipes_declared_setting_is_locked_for_its_users() {
    let layers = Layers {
        recipe: Some(recipe(json!({ "timeout": { "navigation": 4_000 } }), &[])),
        run: values(
            SettingsLayer::Run,
            json!({ "timeout": { "navigation": 5_000 } }),
        ),
        ..Layers::default()
    };

    let refused = refusal(&layers);

    assert_eq!(refused.code(), "setting_locked");
}

/// Covers: `story:3-87`
#[test]
fn a_recipes_declared_setting_says_the_recipe_locked_it() {
    let layers = Layers {
        recipe: Some(recipe(json!({ "timeout": { "navigation": 4_000 } }), &[])),
        ..Layers::default()
    };

    let effective = resolved(&layers);

    let navigation = effective
        .effective(catalog_key("timeout.navigation"))
        .unwrap();
    assert_eq!(
        (navigation.layer, navigation.locked_by),
        (SettingsLayer::Recipe, Some(SettingsLayer::Recipe))
    );
}

fn bounded() -> Exposure {
    Exposure {
        minimum: Some(1_000),
        maximum: Some(10_000),
        one_of: Vec::new(),
    }
}

/// Covers: `story:3-87`
#[rstest]
#[case::within_its_bounds(json!(7_000), true)]
#[case::at_its_maximum(json!(10_000), true)]
#[case::below_its_minimum(json!(500), false)]
#[case::above_its_maximum(json!(20_000), false)]
fn a_recipes_exposed_setting_takes_a_value_within_its_bounds(
    #[case] value: Value,
    #[case] accepted: bool,
) {
    let layers = Layers {
        recipe: Some(recipe(
            json!({ "timeout": { "navigation": 4_000 } }),
            &[("timeout.navigation", bounded())],
        )),
        run: values(
            SettingsLayer::Run,
            json!({ "timeout": { "navigation": value } }),
        ),
        ..Layers::default()
    };

    let outcome = resolve(&layers, Product::Foxhound, Product::Foxhound).map(|_| ());

    assert_eq!(outcome.is_ok(), accepted);
}

/// Covers: `story:3-87`
#[test]
fn a_value_outside_a_recipes_bounds_names_the_bounds_as_its_limit() {
    let layers = Layers {
        recipe: Some(recipe(json!({}), &[("timeout.navigation", bounded())])),
        run: values(
            SettingsLayer::Run,
            json!({ "timeout": { "navigation": 20_000 } }),
        ),
        ..Layers::default()
    };

    let refused = refusal(&layers);

    let SettingsError::Locked { limit, .. } = refused else {
        panic!("expected setting_locked, got {refused:?}");
    };
    assert_eq!(
        limit,
        SettingLimit {
            key: "timeout.navigation".to_owned(),
            value: json!({ "minimum": 1_000, "maximum": 10_000 }),
            layer: SettingsLayer::Recipe,
            origin: None,
        }
    );
}

/// A Recipe that declares a security control on, or exposes it held to
/// on, keeps its runs from switching it off; one that exposes it unbounded
/// lets the run switch it off, which then weakens the run (positive
/// control).
/// Covers: `story:4-75`, `setting:security.audit_chain`, `error:setting_locked`
#[rstest]
#[case::declared_on(recipe(json!({ "security": { "audit_chain": true } }), &[]), Err("setting_locked"))]
#[case::exposed_held_on(
    recipe(
        json!({}),
        &[("security.audit_chain", Exposure { one_of: vec![json!(true)], ..Exposure::default() })],
    ),
    Err("setting_locked")
)]
#[case::exposed_unbounded(
    recipe(json!({}), &[("security.audit_chain", Exposure::default())]),
    Ok(vec!["security.audit_chain".to_owned()])
)]
fn a_recipe_caps_a_security_control_its_runs_would_switch_off(
    #[case] recipe: Recipe,
    #[case] expected: Result<Vec<String>, &str>,
) {
    let layers = Layers {
        recipe: Some(recipe),
        run: values(
            SettingsLayer::Run,
            json!({ "security": { "audit_chain": false } }),
        ),
        ..Layers::default()
    };

    let outcome = resolve(&layers, Product::Foxhound, Product::Foxhound);

    assert_eq!(
        outcome
            .map(|resolved| {
                resolved
                    .weakened()
                    .into_iter()
                    .map(|weakened| weakened.key)
                    .collect()
            })
            .map_err(|refused| refused.code()),
        expected
    );
}

/// An Operator policy that locks `site_preferences.respect_robots_txt`
/// on, or a Recipe that declares it on or exposes it held to on, keeps a
/// run from turning robots.txt off (ADRs 0028 and 0086), so a shared
/// Daemon can forbid it; a Recipe that exposes it unbounded lets the run
/// turn it off, which then weakens the run (positive control).
/// Covers: `story:4-119`, `setting:site_preferences.respect_robots_txt`, `error:setting_locked`
#[rstest]
#[case::locked_by_the_operator_policy(
    Some(policy(json!({}), json!({ "site_preferences": { "respect_robots_txt": true } }), json!({}))),
    None,
    Err("setting_locked")
)]
#[case::declared_on_by_a_recipe(
    None,
    Some(recipe(json!({ "site_preferences": { "respect_robots_txt": true } }), &[])),
    Err("setting_locked")
)]
#[case::exposed_held_on_by_a_recipe(
    None,
    Some(recipe(
        json!({}),
        &[("site_preferences.respect_robots_txt", Exposure { one_of: vec![json!(true)], ..Exposure::default() })],
    )),
    Err("setting_locked")
)]
#[case::exposed_unbounded_by_a_recipe(
    None,
    Some(recipe(json!({}), &[("site_preferences.respect_robots_txt", Exposure::default())])),
    Ok(vec!["site_preferences.respect_robots_txt".to_owned()])
)]
fn a_policy_or_a_recipe_keeps_a_run_from_turning_robots_txt_off(
    #[case] locking: Option<Policy>,
    #[case] recipe: Option<Recipe>,
    #[case] expected: Result<Vec<String>, &str>,
) {
    let layers = Layers {
        operator_policy: locking.unwrap_or_default(),
        recipe,
        run: values(
            SettingsLayer::Run,
            json!({ "site_preferences": { "respect_robots_txt": false } }),
        ),
        ..Layers::default()
    };

    let outcome = resolve(&layers, Product::Foxhound, Product::Foxhound);

    assert_eq!(
        outcome
            .map(|resolved| {
                resolved
                    .weakened()
                    .into_iter()
                    .map(|weakened| weakened.key)
                    .collect()
            })
            .map_err(|refused| refused.code()),
        expected
    );
}

/// The keys a Recipe and the run only narrow, or never set (spec #213's
/// story 90): each refused when it widens or sets what is reserved.
/// Covers: `story:3-90`, `story:5-101`, `setting:paid_fetch.domains`, `setting:paid_fetch.max_price_per_page`, `setting:consent.domains`, `setting:wall.domains`, `setting:wall.refetch_domains`, `setting:wall.denied_domains`, `setting:tls.trusted_cas`, `setting:tls.accept_invalid_certs`, `setting:paid_fetch.exchange_rates`, `setting:paid_fetch.chain_rpc_endpoints`
#[rstest]
#[case::paid_fetch_domains_widened_by_the_run(
    "paid_fetch.domains", json!(["shop.example"]), SettingsLayer::Run, json!(["shop.example", "other.example"])
)]
#[case::paid_fetch_domains_widened_by_a_recipe(
    "paid_fetch.domains", json!(["shop.example"]), SettingsLayer::Recipe, json!(["other.example"])
)]
#[case::max_price_per_page_raised_by_the_run(
    "paid_fetch.max_price_per_page", json!("0.05 USD"), SettingsLayer::Run, json!("0.10 USD")
)]
#[case::consent_domains_widened_by_the_run(
    "consent.domains", json!(["news.example"]), SettingsLayer::Run, json!(["news.example", "blog.example"])
)]
#[case::consent_domains_widened_by_a_recipe(
    "consent.domains", json!(["news.example"]), SettingsLayer::Recipe, json!(["blog.example"])
)]
#[case::wall_domains_widened_by_the_run(
    "wall.domains", json!(["paper.example"]), SettingsLayer::Run, json!(["other.example"])
)]
#[case::wall_refetch_domains_widened_by_the_run(
    "wall.refetch_domains", json!([]), SettingsLayer::Run, json!(["paper.example"])
)]
#[case::wall_denied_domains_from_user_configuration(
    "wall.denied_domains", json!(["paper.example"]), SettingsLayer::UserConfiguration, json!([])
)]
#[case::trusted_cas_from_the_run(
    "tls.trusted_cas", json!({}), SettingsLayer::Run, json!({ "intranet.example": ["ca.pem"] })
)]
#[case::trusted_cas_from_a_recipe(
    "tls.trusted_cas", json!({}), SettingsLayer::Recipe, json!({ "intranet.example": ["ca.pem"] })
)]
#[case::a_pin_from_the_run(
    "tls.accept_invalid_certs", json!({}), SettingsLayer::Run, json!({ "intranet.example": "sha256/AAAA" })
)]
#[case::any_from_a_recipe(
    "tls.accept_invalid_certs", json!({}), SettingsLayer::Recipe, json!({ "intranet.example": "any" })
)]
#[case::exchange_rates_from_the_run(
    "paid_fetch.exchange_rates", json!({}), SettingsLayer::Run, json!({ "EUR/USD": "1.1" })
)]
#[case::chain_rpc_endpoints_from_a_recipe(
    "paid_fetch.chain_rpc_endpoints", json!({}), SettingsLayer::Recipe, json!({ "base": "https://rpc.example" })
)]
fn a_key_reserved_to_lower_layers_refuses_a_wider_value_from_above(
    #[case] key: &str,
    #[case] configured: Value,
    #[case] layer: SettingsLayer,
    #[case] value: Value,
) {
    let mut layers = only(layer, key, &value);
    layers.operator_policy = policy(json!({ key: configured }), json!({}), json!({}));

    let refused = refusal(&layers);

    assert_eq!(refused.code(), "setting_locked");
}

/// Story 4-37 (ADR 0042): `any` is taken from configuration only: a Recipe
/// and a run that list a domain with it are refused, whatever the lower
/// layers set, and user and project configuration set it (positive
/// control).
/// Covers: `story:4-37`, `setting:tls.accept_invalid_certs`
#[rstest]
#[case::from_a_recipe(SettingsLayer::Recipe, false)]
#[case::from_the_run(SettingsLayer::Run, false)]
#[case::from_user_configuration(SettingsLayer::UserConfiguration, true)]
#[case::from_project_configuration(SettingsLayer::ProjectConfiguration, true)]
fn any_is_taken_from_configuration_only(#[case] layer: SettingsLayer, #[case] taken: bool) {
    let any = json!({ "fixture.test": "any" });
    let layers = only(layer, "tls.accept_invalid_certs", &any);

    let resolved = resolve(&layers, Product::Foxhound, Product::Foxhound);

    match resolved {
        Ok(effective) => assert_eq!(
            (
                taken,
                effective.value(catalog_key("tls.accept_invalid_certs"))
            ),
            (true, &any)
        ),
        Err(refused) => assert_eq!((taken, refused.code()), (false, "setting_locked")),
    }
}

/// Story 4-34 (ADR 0042): a Recipe and a run set a domain's client
/// certificate as configuration does, unlike `tls.trusted_cas`.
/// Covers: `story:4-34`, `setting:tls.client_certificates`
#[rstest]
#[case::from_a_recipe(SettingsLayer::Recipe)]
#[case::from_the_run(SettingsLayer::Run)]
#[case::from_user_configuration(SettingsLayer::UserConfiguration)]
fn a_client_certificate_is_taken_from_a_recipe_and_the_run(#[case] layer: SettingsLayer) {
    let certificates =
        json!({ "mtls.example": { "certificate": "client.pem", "key": "env:CLIENT_KEY" } });
    let layers = only(layer, "tls.client_certificates", &certificates);

    let resolved = resolve(&layers, Product::Collie, Product::Collie).unwrap();

    assert_eq!(
        resolved.value(catalog_key("tls.client_certificates")),
        &certificates
    );
}

/// Story 4-34: a client certificate's key given as a raw value, from any
/// layer, is refused with `setting_invalid` naming the setting, and
/// neither the error's message nor its reason repeats the key.
/// Covers: `story:4-34`, `setting:tls.client_certificates`, `error:setting_invalid`
#[rstest]
#[case::from_the_run(SettingsLayer::Run)]
#[case::from_user_configuration(SettingsLayer::UserConfiguration)]
fn a_raw_client_key_is_refused_with_setting_invalid_without_its_value(
    #[case] layer: SettingsLayer,
) {
    let raw = "-----BEGIN PRIVATE KEY-----\nc4n4ryk3yAgEAMBMGByqGSM49AgEGCCqGSM49AwEH\n-----END PRIVATE KEY-----";
    let set = json!({
        "tls.client_certificates": { "mtls.example": { "certificate": "client.pem", "key": raw } },
    });

    let refused = Values::read(layer, &nested(set), Product::Collie).unwrap_err();

    let shown = format!("{refused} {refused:?}");
    let SettingsError::Invalid {
        key,
        layer: refused_in,
        ..
    } = &refused
    else {
        panic!("not setting_invalid: {shown}");
    };
    assert_eq!(
        (key.as_str(), *refused_in, shown.contains("c4n4ryk3y")),
        ("tls.client_certificates", Some(layer), false),
        "{shown}"
    );
}

/// Covers: `story:3-90`, `setting:paid_fetch.domains`, `setting:paid_fetch.max_price_per_page`, `setting:consent.domains`, `setting:wall.domains`, `setting:wall.refetch_domains`, `setting:tls.accept_invalid_certs`
#[rstest]
#[case::paid_fetch_domains_narrowed(
    "paid_fetch.domains", json!(["shop.example", "other.example"]), SettingsLayer::Run, json!(["shop.example"])
)]
#[case::max_price_per_page_lowered(
    "paid_fetch.max_price_per_page", json!("0.05 USD"), SettingsLayer::Recipe, json!("0.01 USD")
)]
#[case::consent_domains_narrowed(
    "consent.domains", json!(["news.example"]), SettingsLayer::Run, json!([])
)]
#[case::wall_domains_narrowed(
    "wall.domains", json!(["paper.example", "daily.example"]), SettingsLayer::Run, json!(["daily.example"])
)]
#[case::wall_refetch_domains_narrowed(
    "wall.refetch_domains", json!(["paper.example"]), SettingsLayer::Recipe, json!(["paper.example"])
)]
#[case::trust_on_first_use_from_the_run(
    "tls.accept_invalid_certs", json!({}), SettingsLayer::Run, json!({ "intranet.example": null })
)]
fn a_key_reserved_to_lower_layers_takes_a_narrower_value_from_above(
    #[case] key: &str,
    #[case] configured: Value,
    #[case] layer: SettingsLayer,
    #[case] value: Value,
) {
    let mut layers = only(layer, key, &value);
    layers.operator_policy = policy(json!({ key: configured }), json!({}), json!({}));

    let effective = resolved(&layers);

    assert_eq!(
        (
            effective.value(catalog_key(key)),
            effective.effective(catalog_key(key)).unwrap().layer
        ),
        (&value, layer)
    );
}

/// Covers: `story:3-90`, `setting:filter_lists.extra`
#[rstest]
#[case::from_configuration(SettingsLayer::UserConfiguration, true)]
#[case::from_the_run(SettingsLayer::Run, false)]
fn a_filter_lists_scriptlets_run_only_when_configuration_set_it(
    #[case] layer: SettingsLayer,
    #[case] scriptlets: bool,
) {
    let effective = resolved(&only(
        layer,
        "filter_lists.extra",
        &json!(["lists/extra.txt"]),
    ));

    assert_eq!(
        effective
            .effective(catalog_key("filter_lists.extra"))
            .unwrap()
            .layer
            .is_configuration(),
        scriptlets
    );
}

/// Covers: `story:3-90`, `setting:session.source`
#[test]
fn a_recipe_never_sets_session_source() {
    let layers = only(
        SettingsLayer::Recipe,
        "session.source",
        &json!({ "kind": "saved_identity", "name": "work" }),
    );

    let refused = refusal(&layers);

    assert_eq!(refused.code(), "setting_locked");
}

/// Covers: `story:6-252`, `setting:session.pool.sources`
#[test]
fn a_plugin_manifest_cannot_set_session_pool_sources() {
    let refused = serde_json::from_value::<goodfetch_protocol::plugin::PluginManifest>(json!({
        "manifest_version": { "major": 0, "minor": 1 },
        "name": "bad-plugin",
        "version": "0.1.0",
        "kinds": ["hook"],
        "protocol": { "min": { "major": 0, "minor": 1 }, "max": { "major": 0, "minor": 1 } },
        "entrypoint": "plugin.js",
        "settings": {
            "session": {
                "pool": {
                    "sources": [{ "kind": "saved_identity", "name": "work" }]
                }
            }
        }
    }));

    assert!(
        refused.is_err(),
        "Plugin manifests must never declare engine settings"
    );
}

/// Covers: `story:6-252`, `setting:session.pool.sources`
#[test]
fn a_recipe_never_sets_session_pool_sources() {
    let layers = only(
        SettingsLayer::Recipe,
        "session.pool.sources",
        &json!([
            { "kind": "saved_identity", "name": "work" },
            { "kind": "saved_identity", "name": "alt" },
        ]),
    );

    let refused = refusal(&layers);

    assert_eq!(refused.code(), "setting_locked");
}

/// Covers: `story:6-252`, `setting:session.pool.sources`
#[test]
fn a_recipe_exposes_session_pool_sources_for_its_users_to_set() {
    let sources = json!([
        { "kind": "saved_identity", "name": "work" },
        { "kind": "saved_identity", "name": "alt" },
    ]);
    let layers = Layers {
        recipe: Some(recipe(
            json!({}),
            &[("session.pool.sources", Exposure::default())],
        )),
        run: values(
            SettingsLayer::Run,
            json!({ "session": { "pool": { "sources": sources } } }),
        ),
        ..Layers::default()
    };

    let effective = resolved(&layers);

    assert_eq!(
        (
            effective.value(catalog_key("session.pool.sources")),
            effective
                .effective(catalog_key("session.pool.sources"))
                .unwrap()
                .locked_by
        ),
        (&sources, None)
    );
}

/// Covers: `story:6-252`, `setting:session.pool.sources`, `error:setting_invalid`
#[test]
fn session_pool_sources_refuses_a_subdomain_in_domains() {
    let refused = Values::read(
        SettingsLayer::Run,
        &json!({
            "session": {
                "pool": {
                    "sources": [{
                        "kind": "state_file",
                        "path": "/tmp/state.json",
                        "domains": ["www.example.com"],
                    }]
                }
            }
        })
        .as_object()
        .unwrap()
        .clone(),
        Product::Foxhound,
    )
    .expect_err("subdomain in session.pool.sources must be refused");

    assert!(
        matches!(
            refused,
            SettingsError::NotRegistrable {
                ref key,
                ref domain,
                ref registrable,
                ..
            } if key == "session.pool.sources"
                && domain == "www.example.com"
                && registrable == "example.com"
        ),
        "{refused:?}"
    );
}

/// Covers: `story:6-252`, `story:6-254`, `setting:session.pool.sources`, `error:setting_invalid`
#[test]
fn session_pool_sources_refuses_exempt_sources_in_multi_entry_list_and_allows_single_entry() {
    for list in [
        json!([
            { "kind": "saved_identity", "name": "alice" },
            { "kind": "profile_directory", "path": "/tmp/profile", "browser": "chrome", "domains": ["example.com"] }
        ]),
        json!([
            { "kind": "profile_directory", "path": "/tmp/profile", "browser": "chrome", "domains": ["example.com"] },
            { "kind": "cdp_url", "url": "ws://127.0.0.1:9222/devtools/browser/1", "domains": ["example.com"] }
        ]),
    ] {
        let refused = Values::read(
            SettingsLayer::Run,
            &json!({ "session": { "pool": { "sources": list } } })
                .as_object()
                .unwrap()
                .clone(),
            Product::Foxhound,
        )
        .expect_err("multi-entry session.pool.sources with an exempt source must be refused");

        assert!(
            matches!(
                refused,
                SettingsError::Invalid { ref key, .. } if key == "session.pool.sources"
            ),
            "{refused:?}"
        );
    }

    Values::read(
        SettingsLayer::Run,
        &json!({
            "session": {
                "pool": {
                    "sources": [{
                        "kind": "profile_directory",
                        "path": "/tmp/profile",
                        "browser": "chrome",
                        "domains": ["example.com"],
                    }]
                }
            }
        })
        .as_object()
        .unwrap()
        .clone(),
        Product::Foxhound,
    )
    .expect("single-entry exempt session.pool.sources remains valid");
}

/// Covers: `story:3-90`, `setting:session.source`
#[test]
fn a_recipe_exposes_session_source_for_its_users_to_set() {
    let layers = Layers {
        recipe: Some(recipe(
            json!({}),
            &[("session.source", Exposure::default())],
        )),
        run: values(
            SettingsLayer::Run,
            json!({ "session": { "source": { "kind": "saved_identity", "name": "work" } } }),
        ),
        ..Layers::default()
    };

    let effective = resolved(&layers);

    assert_eq!(
        (
            effective.value(catalog_key("session.source")),
            effective
                .effective(catalog_key("session.source"))
                .unwrap()
                .locked_by
        ),
        (&json!({ "kind": "saved_identity", "name": "work" }), None)
    );
}

/// Covers: `story:3-91`, `setting:delivery.write_ids_and_epochs`, `setting:delivery.report_guarantee_class`, `setting:webhook.signing`, `setting:secrets.by_reference`
#[rstest]
fn an_honesty_guarantee_stays_locked_whatever_the_layer(
    #[values(
        "delivery.write_ids_and_epochs",
        "delivery.report_guarantee_class",
        "webhook.signing",
        "secrets.by_reference"
    )]
    key: &str,
    #[values(
        SettingsLayer::OperatorPolicy,
        SettingsLayer::UserConfiguration,
        SettingsLayer::ProjectConfiguration,
        SettingsLayer::Recipe,
        SettingsLayer::Run
    )]
    layer: SettingsLayer,
) {
    let refused = refusal(&only(layer, key, &json!(false)));

    assert_eq!(
        refused,
        SettingsError::Locked {
            key: key.to_owned(),
            layer,
            limit: SettingLimit {
                key: key.to_owned(),
                value: json!(true),
                layer: SettingsLayer::Default,
                origin: None,
            },
            fix: format!("`{key}` is an honesty guarantee no layer changes"),
        }
    );
}

/// Covers: `story:3-91`
#[test]
fn an_honesty_guarantee_says_the_default_locked_it() {
    let effective = resolved(&Layers::default());

    let signing = effective.effective(catalog_key("webhook.signing")).unwrap();
    assert_eq!(
        (&signing.value, signing.locked_by),
        (&json!(true), Some(SettingsLayer::Default))
    );
}

/// Covers: `story:3-136`, `setting:browser_cache.max_unused_age`
#[rstest]
#[case::the_operator_policy(SettingsLayer::OperatorPolicy, None)]
#[case::user_configuration(SettingsLayer::UserConfiguration, None)]
#[case::project_configuration(SettingsLayer::ProjectConfiguration, Some("setting_not_applicable"))]
#[case::the_recipe(SettingsLayer::Recipe, Some("setting_not_applicable"))]
#[case::the_run(SettingsLayer::Run, Some("setting_not_applicable"))]
fn browser_cache_max_unused_age_is_set_only_by_the_machines_own_layers(
    #[case] layer: SettingsLayer,
    #[case] refused: Option<&str>,
) {
    let layers = only(layer, "browser_cache.max_unused_age", &json!(86_400_000));

    let outcome = resolve(&layers, Product::Foxhound, Product::Foxhound);

    assert_eq!(outcome.err().map(|error| error.code()), refused);
}

/// `browser_cache.verify` has `Authority::Machine` so a project file, Recipe,
/// or run cannot weaken or override the machine's verification policy (#2180).
///
/// Covers: `setting:browser_cache.verify`
#[rstest]
#[case::the_operator_policy(SettingsLayer::OperatorPolicy, None)]
#[case::user_configuration(SettingsLayer::UserConfiguration, None)]
#[case::project_configuration(SettingsLayer::ProjectConfiguration, Some("setting_not_applicable"))]
#[case::the_recipe(SettingsLayer::Recipe, Some("setting_not_applicable"))]
#[case::the_run(SettingsLayer::Run, Some("setting_not_applicable"))]
fn browser_cache_verify_is_set_only_by_the_machines_own_layers(
    #[case] layer: SettingsLayer,
    #[case] refused: Option<&str>,
) {
    let layers = only(layer, "browser_cache.verify", &json!("every_launch"));

    let outcome = resolve(&layers, Product::Foxhound, Product::Foxhound);

    assert_eq!(outcome.err().map(|error| error.code()), refused);
}

/// `usage.thresholds` is set only in user configuration or an Operator policy
/// so a program or Recipe cannot suppress a user's Limit threshold
/// Notifications (ADR 0041).
///
/// Covers: `story:3-73`, `story:11-273`, `setting:usage.thresholds`
#[rstest]
#[case::the_operator_policy(SettingsLayer::OperatorPolicy, None)]
#[case::user_configuration(SettingsLayer::UserConfiguration, None)]
#[case::project_configuration(SettingsLayer::ProjectConfiguration, Some("setting_not_applicable"))]
#[case::the_recipe(SettingsLayer::Recipe, Some("setting_not_applicable"))]
#[case::the_run(SettingsLayer::Run, Some("setting_not_applicable"))]
fn usage_thresholds_is_set_only_by_the_machines_own_layers(
    #[case] layer: SettingsLayer,
    #[case] refused: Option<&str>,
) {
    let layers = only(layer, "usage.thresholds", &json!([25, 75, 100]));

    let outcome = resolve(&layers, Product::Collie, Product::Collie);

    assert_eq!(outcome.err().map(|error| error.code()), refused);
}

/// `saved_identity.cookie_expiry_window` defaults to 3 days, is clearable to
/// `null`, and is set only in user configuration or an Operator policy so a
/// program or Recipe cannot suppress cookie-expiry warnings (ADR 0056).
///
/// Covers: `story:11-273`, `setting:saved_identity.cookie_expiry_window`
#[test]
fn saved_identity_cookie_expiry_window_defaults_to_three_days_and_clears_to_null() {
    use goodfetch_protocol::page::identity::{
        DEFAULT_COOKIE_EXPIRY_WINDOW_MS, SAVED_IDENTITY_COOKIE_EXPIRY_WINDOW,
    };

    let defaults = resolve(&Layers::default(), Product::Collie, Product::Collie).unwrap();
    assert_eq!(
        defaults.get::<Option<std::time::Duration>>(&SAVED_IDENTITY_COOKIE_EXPIRY_WINDOW),
        Some(std::time::Duration::from_millis(
            DEFAULT_COOKIE_EXPIRY_WINDOW_MS
        ))
    );

    let cleared = only(
        SettingsLayer::UserConfiguration,
        "saved_identity.cookie_expiry_window",
        &Value::Null,
    );
    let resolved_cleared = resolve(&cleared, Product::Collie, Product::Collie).unwrap();
    assert_eq!(
        resolved_cleared.get::<Option<std::time::Duration>>(&SAVED_IDENTITY_COOKIE_EXPIRY_WINDOW),
        None
    );
}

/// Covers: `story:11-273`, `setting:saved_identity.cookie_expiry_window`
#[rstest]
#[case::the_operator_policy(SettingsLayer::OperatorPolicy, None)]
#[case::user_configuration(SettingsLayer::UserConfiguration, None)]
#[case::project_configuration(SettingsLayer::ProjectConfiguration, Some("setting_not_applicable"))]
#[case::the_recipe(SettingsLayer::Recipe, Some("setting_not_applicable"))]
#[case::the_run(SettingsLayer::Run, Some("setting_not_applicable"))]
fn saved_identity_cookie_expiry_window_is_set_only_by_the_machines_own_layers(
    #[case] layer: SettingsLayer,
    #[case] refused: Option<&str>,
) {
    let layers = only(
        layer,
        "saved_identity.cookie_expiry_window",
        &json!(604_800_000),
    );
    let outcome = resolve(&layers, Product::Collie, Product::Collie);
    assert_eq!(outcome.err().map(|error| error.code()), refused);
}

/// A Notification channel names a destination and the secrets that reach
/// it, so only the machine's own layers set one (ADR 0028): a project file,
/// a Recipe and a Run are refused.
///
/// Covers: `story:11-262`, `setting:notifications.channels`
#[rstest]
#[case::the_operator_policy(SettingsLayer::OperatorPolicy, None)]
#[case::user_configuration(SettingsLayer::UserConfiguration, None)]
#[case::project_configuration(SettingsLayer::ProjectConfiguration, Some("setting_not_applicable"))]
#[case::the_recipe(SettingsLayer::Recipe, Some("setting_not_applicable"))]
#[case::the_run(SettingsLayer::Run, Some("setting_not_applicable"))]
fn notifications_channels_is_set_only_by_the_machines_own_layers(
    #[case] layer: SettingsLayer,
    #[case] refused: Option<&str>,
) {
    let channel = json!({
        "ops": {
            "type": "webhook",
            "url": "env:HOOK_URL",
            "webhook": { "secret": "env:HOOK_SECRET" },
        },
    });
    let layers = only(layer, "notifications.channels", &channel);

    let outcome = resolve(&layers, Product::Collie, Product::Collie);

    assert_eq!(outcome.err().map(|error| error.code()), refused);
}

/// Covers: `setting:stealth.allowed_builds`
#[rstest]
#[case::the_operator_policy(SettingsLayer::OperatorPolicy, None)]
#[case::user_configuration(SettingsLayer::UserConfiguration, Some("setting_not_applicable"))]
#[case::project_configuration(SettingsLayer::ProjectConfiguration, Some("setting_not_applicable"))]
#[case::the_recipe(SettingsLayer::Recipe, Some("setting_not_applicable"))]
#[case::the_run(SettingsLayer::Run, Some("setting_not_applicable"))]
fn stealth_allowed_builds_is_set_only_in_an_operator_policy(
    #[case] layer: SettingsLayer,
    #[case] refused: Option<&str>,
) {
    let layers = only(
        layer,
        "stealth.allowed_builds",
        &json!(["sha256:0123456789abcdef"]),
    );

    let outcome = resolve(&layers, Product::Foxhound, Product::Foxhound);

    assert_eq!(outcome.err().map(|error| error.code()), refused);
}

/// `timeout.connect`, which `connect()` and the CLI read from the project
/// file before they connect, is taken from the project file alone: the
/// machine's own layers, which only the engine reads once reached, a
/// Recipe and a `settings` option are refused naming the project file
/// (ADR 0083).
///
/// Covers: `setting:timeout.connect`
#[rstest]
#[case::the_operator_policy(SettingsLayer::OperatorPolicy, Some("setting_not_applicable"))]
#[case::user_configuration(SettingsLayer::UserConfiguration, Some("setting_not_applicable"))]
#[case::project_configuration(SettingsLayer::ProjectConfiguration, None)]
#[case::the_recipe(SettingsLayer::Recipe, Some("setting_not_applicable"))]
#[case::the_run(SettingsLayer::Run, Some("setting_not_applicable"))]
fn timeout_connect_is_set_only_in_the_project_file(
    #[case] layer: SettingsLayer,
    #[case] refused: Option<&str>,
) {
    let layers = only(layer, "timeout.connect", &json!(5_000));

    let outcome = resolve(&layers, Product::Collie, Product::Collie);

    let (code, fix) = match &outcome {
        Ok(_) => (None, None),
        Err(error @ SettingsError::NotApplicable { fix, .. }) => {
            (Some(error.code()), Some(fix.as_str()))
        }
        Err(error) => panic!("{error:?}"),
    };
    assert_eq!(code, refused);
    assert!(
        fix.is_none_or(|fix| fix.contains("the project file")),
        "{fix:?}"
    );
}

/// The Response cache's bounds are the machine's: taken from user
/// configuration and an Operator policy, and refused from the project file,
/// a Recipe and a Run, naming where they are set (ADR 0046).
///
/// Covers: `setting:cache.max_size`, `setting:cache.max_age_ceiling`, `error:setting_not_applicable`
#[rstest]
fn the_response_caches_bounds_are_set_in_configuration_or_policy_only(
    #[values(("cache.max_size", json!(1_000_000)), ("cache.max_age_ceiling", json!(60_000)))]
    setting: (&str, serde_json::Value),
    #[values(
        (SettingsLayer::OperatorPolicy, true),
        (SettingsLayer::UserConfiguration, true),
        (SettingsLayer::ProjectConfiguration, false),
        (SettingsLayer::Recipe, false),
        (SettingsLayer::Run, false)
    )]
    layer: (SettingsLayer, bool),
) {
    let ((key, value), (layer, taken)) = (setting, layer);

    let outcome = resolve(&only(layer, key, &value), Product::Collie, Product::Collie);

    match &outcome {
        Ok(_) => assert!(taken, "{key} set by {layer:?} was taken"),
        Err(error @ SettingsError::NotApplicable { fix, .. }) => {
            assert!(!taken, "{key} set by {layer:?} was refused: {error:?}");
            assert_eq!(error.code(), "setting_not_applicable");
            assert!(
                fix.contains("user configuration or an Operator policy"),
                "{fix}"
            );
        }
        Err(error) => panic!("{error:?}"),
    }
}

/// A Client's own bound is taken from `connect()`'s own `settings`, the
/// run layer, alone: configuration, an Operator policy and a Recipe never
/// reach the Client's transport, so each is refused naming `connect()`
/// (issue 2518).
///
/// Covers: `setting:connection.max_pending_calls`, `setting:connection.max_queued_write_bytes`, `setting:connection.max_listener_queue`, `error:setting_not_applicable`
#[rstest]
fn a_clients_own_bound_is_refused_outside_connect(
    #[values(
        "connection.max_pending_calls",
        "connection.max_queued_write_bytes",
        "connection.max_listener_queue"
    )]
    key: &str,
    #[values(
        SettingsLayer::OperatorPolicy,
        SettingsLayer::UserConfiguration,
        SettingsLayer::ProjectConfiguration,
        SettingsLayer::Recipe
    )]
    layer: SettingsLayer,
) {
    let refused = resolve(
        &only(layer, key, &json!(5)),
        Product::Collie,
        Product::Collie,
    );

    let (code, fix) = match &refused {
        Err(error @ SettingsError::NotApplicable { fix, .. }) => (error.code(), fix.as_str()),
        Err(error) => panic!("{error:?}"),
        Ok(_) => panic!("{key} set by {layer:?} was taken"),
    };
    assert_eq!(code, "setting_not_applicable");
    assert!(fix.contains("connect()"), "{fix}");
}

/// A Client's own bound set in `connect()`'s own `settings`, the run
/// layer, is taken there (issue 2518).
///
/// Covers: `setting:connection.max_pending_calls`, `setting:connection.max_queued_write_bytes`, `setting:connection.max_listener_queue`
#[rstest]
fn a_clients_own_bound_set_in_connect_is_taken(
    #[values(
        "connection.max_pending_calls",
        "connection.max_queued_write_bytes",
        "connection.max_listener_queue"
    )]
    key: &str,
) {
    let set = resolved(&only(SettingsLayer::Run, key, &json!(5)));

    let value = set.effective(catalog_key(key)).unwrap();
    assert_eq!((&value.value, value.layer), (&json!(5), SettingsLayer::Run));
}

/// With nothing set, a Client's own bound keeps its default: 10,000 calls,
/// 64 MiB and 1,024 events (issue 2518).
///
/// Covers: `setting:connection.max_pending_calls`, `setting:connection.max_queued_write_bytes`, `setting:connection.max_listener_queue`
#[rstest]
#[case::pending_calls("connection.max_pending_calls", 10_000)]
#[case::queued_write_bytes("connection.max_queued_write_bytes", 67_108_864)]
#[case::listener_queue("connection.max_listener_queue", 1_024)]
fn a_clients_own_bound_keeps_its_default(#[case] key: &str, #[case] default: u64) {
    let unset = resolved(&Layers::default());

    let value = unset.effective(catalog_key(key)).unwrap();
    assert_eq!(
        (&value.value, value.layer),
        (&json!(default), SettingsLayer::Default)
    );
}

/// `timeout.connect` is 30 s by default, which `config explain` shows set
/// by the default layer (ADR 0083).
///
/// Covers: `setting:timeout.connect`
#[test]
fn timeout_connect_is_thirty_seconds_by_default() {
    let effective = resolved(&Layers::default());

    let connect = effective.effective(catalog_key("timeout.connect")).unwrap();

    assert_eq!(
        (&connect.value, connect.layer),
        (&json!(30_000), SettingsLayer::Default)
    );
}

/// The layers with `set` for the user configuration and `run` for the Run.
fn user_and_run(set: Value, run: Value) -> Layers {
    Layers {
        user_configuration: values(SettingsLayer::UserConfiguration, set),
        run: values(SettingsLayer::Run, run),
        ..Layers::default()
    }
}

/// Covers: `story:8-5`, `story:8-6`, `setting:stealth.human_input`
#[rstest]
#[case::set_for_the_run_of_a_standard_session(
    user_and_run(json!({}), json!({ "stealth.human_input": true })),
    Some(json!({ "key": "browser.access_mode", "value": "standard", "layer": "default" }))
)]
#[case::set_by_the_user_for_an_identified_run(
    user_and_run(
        json!({ "stealth.human_input": true }),
        json!({ "browser.access_mode": "identified" }),
    ),
    Some(json!({ "key": "browser.access_mode", "value": "identified", "layer": "run" }))
)]
#[case::set_by_the_user_for_a_stealth_run(
    user_and_run(
        json!({ "stealth.human_input": true }),
        json!({ "browser.access_mode": "stealth" }),
    ),
    None
)]
#[case::beside_a_fingerprint_method_set_closer_than_the_mode(
    user_and_run(
        json!({ "browser.access_mode": "standard" }),
        json!({ "stealth.human_input": true, "stealth.fingerprint_method": "basic" }),
    ),
    None
)]
#[case::beside_a_fingerprint_method_set_farther_than_the_mode(
    user_and_run(
        json!({ "stealth.human_input": true, "stealth.fingerprint_method": "basic" }),
        json!({ "browser.access_mode": "identified" }),
    ),
    Some(json!({ "key": "browser.access_mode", "value": "identified", "layer": "run" }))
)]
#[case::left_to_its_default(user_and_run(json!({}), json!({})), None)]
fn an_inherited_stealth_item_yields_to_an_access_mode_that_is_not_stealth(
    #[case] layers: Layers,
    #[case] yields_to: Option<Value>,
) {
    let explained = resolved(&layers).explain(&["stealth.human_input".to_owned()], Vec::new());

    let setting = serde_json::to_value(&explained).unwrap()["settings"][0].clone();
    assert_eq!(setting.get("yields_to").cloned(), yields_to);
}

/// Covers: `story:11-74`, `setting:session.source`, `setting:browser.locale`, `setting:browser.timezone_id`, `setting:browser.headless`, `setting:browser.viewport`, `setting:browser.access_mode`, `setting:stealth.human_input`, `setting:stealth.fingerprint_method`
#[test]
fn session_explain_overlays_own_settings_and_source_with_locks_and_yielding() {
    use goodfetch_protocol::settings::session_source::SessionSource;

    let layers = Layers {
        operator_policy: policy(
            json!({}),
            json!({ "browser": { "headless": true } }),
            json!({}),
        ),
        user_configuration: values(
            SettingsLayer::UserConfiguration,
            json!({ "stealth": { "human_input": true } }),
        ),
        run: values(
            SettingsLayer::Run,
            json!({
                "browser": {
                    "access_mode": "standard",
                    "locale": "fr-FR",
                    "timezone_id": "Europe/Paris",
                    "viewport": { "width": 800, "height": 600 },
                },
            }),
        )
        .from_origin(RunOrigin::Settings),
        ..Layers::default()
    };
    let run = resolved(&layers);

    // 1. Session with an identity-carrying state_file source and its own
    //    browser.color_scheme: inherited locale and timezone_id yield to
    //    session.source; locked_by on browser.headless is preserved.
    let state_file: SessionSource =
        serde_json::from_value(json!({ "kind": "state_file", "path": "auth.json" })).unwrap();
    let own = values(
        SettingsLayer::Run,
        json!({ "browser": { "color_scheme": "dark" } }),
    )
    .from_origin(RunOrigin::Settings);
    let session = run.for_session(&own, Some(&Some(state_file.clone())));
    let explained = session.explain(
        &[
            "browser.color_scheme".to_owned(),
            "browser.headless".to_owned(),
            "browser.locale".to_owned(),
            "browser.timezone_id".to_owned(),
            "session.source".to_owned(),
            "stealth.human_input".to_owned(),
        ],
        Vec::new(),
    );
    let by_key = |key: &str| {
        explained
            .settings
            .iter()
            .find(|s| s.key == key)
            .unwrap()
            .clone()
    };

    let color_scheme = by_key("browser.color_scheme");
    assert_eq!(color_scheme.value, json!("dark"));
    assert_eq!(color_scheme.layer, SettingsLayer::Run);
    assert_eq!(color_scheme.origin, Some(RunOrigin::Settings));

    let headless = by_key("browser.headless");
    assert_eq!(headless.value, json!(true));
    assert_eq!(headless.layer, SettingsLayer::OperatorPolicy);
    assert_eq!(headless.locked_by, Some(SettingsLayer::OperatorPolicy));
    assert_eq!(headless.yields_to, None);

    let source = by_key("session.source");
    assert_eq!(
        source.value,
        json!({ "kind": "state_file", "path": "auth.json" })
    );
    assert_eq!(source.layer, SettingsLayer::Run);
    assert_eq!(source.origin, Some(RunOrigin::Argument));

    for key in ["browser.locale", "browser.timezone_id"] {
        let setting = by_key(key);
        let yields = setting
            .yields_to
            .as_ref()
            .expect("must yield to state_file");
        assert_eq!(yields.key, "session.source");
        assert_eq!(
            yields.value,
            json!({ "kind": "state_file", "path": "auth.json" })
        );
        assert_eq!(yields.layer, SettingsLayer::Run);
        assert_eq!(yields.origin, Some(RunOrigin::Argument));
    }

    let human_input = by_key("stealth.human_input");
    assert_eq!(
        human_input
            .yields_to
            .as_ref()
            .map(|y| (&y.key, &y.value, y.layer)),
        Some((
            &"browser.access_mode".to_owned(),
            &json!("standard"),
            SettingsLayer::Run
        ))
    );
}

/// Covers: `story:11-74`, `setting:session.source`, `setting:browser.headless`, `setting:browser.viewport`, `setting:browser.locale`, `setting:stealth.human_input`
#[test]
fn session_explain_marks_inherited_browser_settings_yielding_to_borrowed_source() {
    use goodfetch_protocol::settings::session_source::SessionSource;

    let run = resolved(&Layers {
        operator_policy: policy(
            json!({}),
            json!({ "browser": { "headless": true } }),
            json!({}),
        ),
        user_configuration: values(
            SettingsLayer::UserConfiguration,
            json!({ "stealth": { "human_input": true } }),
        ),
        run: values(
            SettingsLayer::Run,
            json!({
                "browser": {
                    "access_mode": "standard",
                    "locale": "fr-FR",
                    "viewport": { "width": 800, "height": 600 },
                },
            }),
        )
        .from_origin(RunOrigin::Settings),
        ..Layers::default()
    });
    let cdp: SessionSource =
        serde_json::from_value(json!({ "kind": "cdp_url", "url": "http://127.0.0.1:9222" }))
            .unwrap();

    let explained = run
        .for_session(&Values::default(), Some(&Some(cdp)))
        .explain(
            &[
                "browser.headless".to_owned(),
                "browser.viewport".to_owned(),
                "browser.locale".to_owned(),
                "stealth.human_input".to_owned(),
            ],
            Vec::new(),
        );

    for setting in &explained.settings {
        let yields = setting
            .yields_to
            .as_ref()
            .unwrap_or_else(|| panic!("{} must yield to cdp_url", setting.key));
        assert_eq!(yields.key, "session.source");
        assert_eq!(yields.layer, SettingsLayer::Run);
        assert_eq!(yields.origin, Some(RunOrigin::Argument));
    }
}

/// Covers: `story:11-74`, `setting:browser.access_mode`, `setting:stealth.human_input`, `setting:stealth.fingerprint_method`
#[test]
fn session_explain_lets_session_fingerprint_method_overrule_run_access_mode() {
    let run = resolved(&Layers {
        user_configuration: values(
            SettingsLayer::UserConfiguration,
            json!({ "stealth": { "human_input": true } }),
        ),
        run: values(
            SettingsLayer::Run,
            json!({ "browser": { "access_mode": "standard" } }),
        )
        .from_origin(RunOrigin::Settings),
        ..Layers::default()
    });
    let own = values(
        SettingsLayer::Run,
        json!({ "stealth": { "fingerprint_method": "basic" } }),
    )
    .from_origin(RunOrigin::Settings);

    let explained = run
        .for_session(&own, None)
        .explain(&["stealth.human_input".to_owned()], Vec::new());

    assert_eq!(explained.settings[0].yields_to, None);
}

/// Covers: `story:11-74`, `setting:session.source`, `setting:browser.locale`
#[test]
fn session_explain_clears_inherited_run_source_when_session_passes_null() {
    let run = resolved(&Layers {
        run: values(
            SettingsLayer::Run,
            json!({
                "browser": { "locale": "fr-FR" },
                "session": { "source": { "kind": "state_file", "path": "auth.json" } },
            }),
        )
        .from_origin(RunOrigin::Settings),
        ..Layers::default()
    });

    let explained = run.for_session(&Values::default(), Some(&None)).explain(
        &["browser.locale".to_owned(), "session.source".to_owned()],
        Vec::new(),
    );

    let locale = explained
        .settings
        .iter()
        .find(|s| s.key == "browser.locale")
        .unwrap();
    assert_eq!(locale.yields_to, None);
    let source = explained
        .settings
        .iter()
        .find(|s| s.key == "session.source")
        .unwrap();
    assert_eq!(source.value, Value::Null);
    assert_eq!(source.layer, SettingsLayer::Run);
    assert_eq!(source.origin, Some(RunOrigin::Argument));
}

const COOKIE_HEADER_CANARY: &str = "goodfetch-test-cookie-header-canary";

/// Covers: `story:11-74`, `setting:session.source`, `setting:browser.locale`, `setting:browser.timezone_id`
#[test]
fn session_explain_redacts_cookie_header_in_source_and_yields_to() {
    use goodfetch_protocol::settings::session_source::SessionSource;

    let run = resolved(&Layers {
        run: values(
            SettingsLayer::Run,
            json!({
                "browser": {
                    "locale": "fr-FR",
                    "timezone_id": "Europe/Paris",
                },
            }),
        )
        .from_origin(RunOrigin::Settings),
        ..Layers::default()
    });
    let cookie_source = SessionSource::CookieHeader {
        header: format!("sid={COOKIE_HEADER_CANARY}"),
        domain: "example.com".to_owned(),
    };

    let explained = run
        .for_session(&Values::default(), Some(&Some(cookie_source)))
        .explain(
            &[
                "browser.locale".to_owned(),
                "browser.timezone_id".to_owned(),
                "session.source".to_owned(),
            ],
            Vec::new(),
        );

    let serialized = serde_json::to_string(&explained).unwrap();
    assert!(!serialized.contains(COOKIE_HEADER_CANARY), "{serialized}");
    let expected = json!({
        "kind": "cookie_header",
        "header": "[REDACTED]",
        "domain": "example.com",
    });
    let by_key = |key: &str| {
        explained
            .settings
            .iter()
            .find(|s| s.key == key)
            .unwrap()
            .clone()
    };
    assert_eq!(by_key("session.source").value, expected);
    for key in ["browser.locale", "browser.timezone_id"] {
        let yields = by_key(key).yields_to.expect("must yield to cookie_header");
        assert_eq!(yields.key, "session.source");
        assert_eq!(yields.value, expected);
    }
}

/// Covers: `setting:session.source`, `setting:browser.locale`, `setting:browser.timezone_id`
#[test]
fn run_explain_redacts_cookie_header_in_source_and_yields_to() {
    let header = format!("sid={COOKIE_HEADER_CANARY}");
    let run = resolved(&Layers {
        run: values(
            SettingsLayer::Run,
            json!({
                "browser": {
                    "locale": "fr-FR",
                    "timezone_id": "Europe/Paris",
                },
                "session": {
                    "source": {
                        "kind": "cookie_header",
                        "header": header,
                        "domain": "example.com",
                    },
                },
            }),
        )
        .from_origin(RunOrigin::Settings),
        ..Layers::default()
    });

    let explained = run.explain(
        &[
            "browser.locale".to_owned(),
            "browser.timezone_id".to_owned(),
            "session.source".to_owned(),
        ],
        Vec::new(),
    );

    let serialized = serde_json::to_string(&explained).unwrap();
    assert!(!serialized.contains(COOKIE_HEADER_CANARY), "{serialized}");
    let expected = json!({
        "kind": "cookie_header",
        "header": "[REDACTED]",
        "domain": "example.com",
    });
    let by_key = |key: &str| {
        explained
            .settings
            .iter()
            .find(|s| s.key == key)
            .unwrap()
            .clone()
    };
    assert_eq!(by_key("session.source").value, expected);
    for key in ["browser.locale", "browser.timezone_id"] {
        let yields = by_key(key).yields_to.expect("must yield to cookie_header");
        assert_eq!(yields.key, "session.source");
        assert_eq!(yields.value, expected);
    }
}

#[rstest]
#[case::non_model_session_clears_model_run_flag(true, false)]
#[case::model_session_sets_for_model_over_non_model_run(false, true)]
fn session_for_session_keeps_source_for_model_in_sync(
    #[case] run_for_model: bool,
    #[case] session_for_model: bool,
) {
    use goodfetch_protocol::settings::SESSION_SOURCE;
    use goodfetch_protocol::settings::session_source::SessionSource;

    let mut run_values = values(
        SettingsLayer::Run,
        json!({ "session": { "source": { "kind": "saved_identity", "name": "run-id" } } }),
    )
    .from_origin(RunOrigin::Settings);
    if run_for_model {
        run_values = run_values.from_model();
    }
    let run = resolved(&Layers {
        run: run_values,
        ..Layers::default()
    });
    let mut own = Values::default();
    if session_for_model {
        own = own.from_model();
    }
    let own_source = SessionSource::SavedIdentity {
        name: "session-id".to_owned(),
    };

    let session = run.for_session(&own, Some(&Some(own_source)));

    let effective = session.effective(&SESSION_SOURCE).unwrap();
    assert_eq!(effective.for_model, session_for_model);
}

/// Covers: `story:3-88`, `setting:crawl.handler.concurrency`
#[test]
fn a_default_above_an_operator_policy_cap_takes_the_cap() {
    let layers = Layers {
        operator_policy: policy(
            json!({}),
            json!({}),
            json!({ "crawl": { "handler": { "concurrency": 8 } } }),
        ),
        ..Layers::default()
    };

    let effective = resolved(&layers);

    let concurrency = effective
        .effective(catalog_key("crawl.handler.concurrency"))
        .unwrap();
    assert_eq!(
        (&concurrency.value, concurrency.layer, &concurrency.cap),
        (&json!(8), SettingsLayer::OperatorPolicy, &Some(json!(8)))
    );
}

/// An unset clearable key is no bound, so an Operator policy cap bounds it.
///
/// Covers: `story:3-51`, `setting:admission.max_requests_per_minute`
#[test]
fn an_unset_rate_cap_under_an_operator_policy_cap_takes_the_cap() {
    let layers = Layers {
        operator_policy: policy(
            json!({}),
            json!({}),
            json!({ "admission": { "max_requests_per_minute": 120 } }),
        ),
        ..Layers::default()
    };

    let effective = resolved(&layers);

    let rate = effective
        .effective(catalog_key("admission.max_requests_per_minute"))
        .unwrap();
    assert_eq!(
        (&rate.value, rate.layer),
        (&json!(120), SettingsLayer::OperatorPolicy)
    );
}

/// Covers: `story:3-92`, `setting:tls.accept_invalid_certs`
#[test]
fn a_setting_that_weakens_a_guarantee_is_marked_on_the_results() {
    let effective = resolved(&only(
        SettingsLayer::Run,
        "tls.accept_invalid_certs",
        &json!({ "intranet.example": null }),
    ));

    assert_eq!(
        effective.weakened(),
        [WeakenedSetting {
            key: "tls.accept_invalid_certs".to_owned(),
            value: json!({ "intranet.example": null }),
            layer: SettingsLayer::Run,
            origin: None,
            preset: None,
        }]
    );
}

#[test]
fn an_unknown_key_names_the_closest_known_one() {
    let read = Values::read(
        SettingsLayer::Run,
        &nested(json!({ "timeout": { "navigation_": 1_000 } })),
        Product::Collie,
    );

    assert_eq!(
        read,
        Err(SettingsError::Unknown {
            key: "timeout.navigation_".to_owned(),
            layer: Some(SettingsLayer::Run),
            closest: Some("timeout.navigation".to_owned()),
        })
    );
}

#[rstest]
#[case::text_for_a_duration(json!({ "timeout": { "navigation": "60s" } }))]
#[case::null_for_a_key_that_cannot_be_cleared(json!({ "timeout": { "navigation": null } }))]
#[case::a_host_mapped_to_a_name(json!({ "network": { "resolve": { "a.example": ["b.example"] } } }))]
fn a_value_not_of_its_keys_kind_is_invalid(#[case] settings: Value) {
    let read = Values::read(SettingsLayer::Run, &nested(settings), Product::Collie);

    assert_eq!(read.map(|_| ()).unwrap_err().code(), "setting_invalid");
}

/// Covers: `story:3-142`
#[rstest]
#[case::user_configuration(SettingsLayer::UserConfiguration)]
#[case::project_configuration(SettingsLayer::ProjectConfiguration)]
fn a_configuration_file_of_a_collie_engine_keeps_foxhounds_keys_unapplied(
    #[case] layer: SettingsLayer,
) {
    let read = Values::read(
        layer,
        &nested(json!({ "crawl": { "retry": { "max": 5 } }, "timeout": { "navigation": 1_000 } })),
        Product::Collie,
    )
    .unwrap();
    let mut layers = Layers::default();
    match layer {
        SettingsLayer::UserConfiguration => layers.user_configuration = read,
        _ => layers.project_configuration = read,
    }

    let explained = resolve(&layers, Product::Collie, Product::Collie)
        .unwrap()
        .explain(&["crawl".to_owned()], Vec::new());

    assert_eq!(
        serde_json::to_value(&explained.settings).unwrap(),
        json!([{
            "key": "crawl.retry.max",
            "products": ["foxhound"],
            "applied": false,
            "value": 5,
            "layer": layer.as_str(),
            "weakens": false,
        }])
    );
}

/// Covers: `story:3-142`
#[rstest]
#[case::the_recipe(SettingsLayer::Recipe)]
#[case::the_run(SettingsLayer::Run)]
fn a_foxhound_key_given_explicitly_to_a_collie_engine_is_not_in_product(
    #[case] layer: SettingsLayer,
) {
    let read = Values::read(
        layer,
        &nested(json!({ "crawl": { "retry": { "max": 5 } } })),
        Product::Collie,
    );

    assert_eq!(
        read,
        Err(SettingsError::NotInProduct {
            key: "crawl.retry.max".to_owned(),
            needs: Product::Foxhound,
        })
    );
}

/// A channel's Foxhound event given to a Collie engine outside its
/// configuration answers `not_in_product`, naming the event (ADR 0095).
///
/// Covers: `story:11-265`, `setting:notifications.channels`, `error:not_in_product`
#[test]
fn a_channels_foxhound_event_given_to_a_collie_engine_is_not_in_product() {
    let read = Values::read(
        SettingsLayer::Run,
        &nested(json!({ "notifications": { "channels": {
            "ops": { "events": ["run_failed", "sink_failed"] },
        } } })),
        Product::Collie,
    );

    assert_eq!(
        read,
        Err(SettingsError::NotInProduct {
            key: "sink_failed".to_owned(),
            needs: Product::Foxhound,
        })
    );
}

/// A Collie engine's configuration file keeps a channel's Foxhound events
/// aside, listed as Foxhound's in `config explain`, and applies the rest,
/// an event neither Product knows kept as a newer engine's (ADRs 0079 and
/// 0095).
///
/// Covers: `story:11-265`, `setting:notifications.channels`
#[test]
fn a_collie_configuration_file_lists_a_channels_foxhound_events_as_foxhounds() {
    let layer = SettingsLayer::UserConfiguration;
    let read = Values::read(
        layer,
        &nested(json!({ "notifications": { "channels": {
            "ops": { "type": "slack", "events": ["run_failed", "sink_failed", "run_paused"] },
        } } })),
        Product::Collie,
    )
    .unwrap();
    let layers = Layers {
        user_configuration: read,
        ..Layers::default()
    };

    let explained = resolve(&layers, Product::Collie, Product::Collie)
        .unwrap()
        .explain(&["notifications".to_owned()], Vec::new());

    assert_eq!(
        serde_json::to_value(&explained.settings).unwrap(),
        json!([
            {
                "key": "notifications.channels",
                "products": ["collie", "foxhound"],
                "applied": true,
                "value": { "ops": { "type": "slack", "events": ["run_failed", "run_paused"] } },
                "layer": "user_configuration",
                "user_settable": true,
                "weakens": false,
            },
            {
                "key": "notifications.channels",
                "products": ["foxhound"],
                "applied": false,
                "value": { "ops": { "events": ["sink_failed"] } },
                "layer": "user_configuration",
                "weakens": false,
            },
        ]),
    );
}

/// A `Retry-After`'s bound is a crawl's key (ADR 0118), which a Collie
/// engine refuses.
///
/// Covers: `story:3-160`, `setting:politeness.retry_after.max`, `error:not_in_product`
#[test]
fn the_bound_on_a_sites_retry_after_is_not_in_product_on_a_collie_engine() {
    let read = Values::read(
        SettingsLayer::Run,
        &nested(json!({ "politeness": { "retry_after": { "max": 60_000 } } })),
        Product::Collie,
    );

    assert_eq!(
        read,
        Err(SettingsError::NotInProduct {
            key: "politeness.retry_after.max".to_owned(),
            needs: Product::Foxhound,
        })
    );
}

/// A crawl's pacing keys (spec #582's Settings) are a crawl's, which a
/// Collie engine refuses.
///
/// Covers: `error:not_in_product`
#[rstest]
/// Covers: `story:6-247`, `setting:politeness.domain.adaptive_delay`
#[case::the_adaptive_delay(json!({ "adaptive_delay": true }), "politeness.domain.adaptive_delay")]
/// Covers: `story:6-248`, `setting:politeness.domain.rate`
#[case::the_rate(json!({ "rate": 30 }), "politeness.domain.rate")]
/// Covers: `story:6-248`, `setting:politeness.domain.burst`
#[case::the_burst(json!({ "burst": 2 }), "politeness.domain.burst")]
fn a_crawls_pacing_key_is_not_in_product_on_a_collie_engine(
    #[case] domain: Value,
    #[case] key: &str,
) {
    let read = Values::read(
        SettingsLayer::Run,
        &nested(json!({ "politeness": { "domain": domain } })),
        Product::Collie,
    );

    assert_eq!(
        read,
        Err(SettingsError::NotInProduct {
            key: key.to_owned(),
            needs: Product::Foxhound,
        })
    );
}

/// An Operator policy caps a crawl's per-domain rate and burst as its Run
/// opens, a run asking for none taking the cap and one asking for more
/// refused with `setting_locked` (spec #582's Settings; ADRs 0028 and 0138).
///
/// Covers: `story:3-88`
#[rstest]
/// Covers: `story:6-248`, `setting:politeness.domain.rate`
#[case::an_unset_rate(
    json!({ "politeness": { "domain": { "rate": 30 } } }),
    json!({}),
    "politeness.domain.rate",
    Ok(json!(30))
)]
/// Covers: `story:6-248`, `setting:politeness.domain.rate`
#[case::a_higher_rate(
    json!({ "politeness": { "domain": { "rate": 30 } } }),
    json!({ "politeness": { "domain": { "rate": 600 } } }),
    "politeness.domain.rate",
    Err("setting_locked")
)]
/// Covers: `story:6-248`, `setting:politeness.domain.burst`
#[case::a_larger_burst(
    json!({ "politeness": { "domain": { "burst": 1 } } }),
    json!({ "politeness": { "domain": { "burst": 10 } } }),
    "politeness.domain.burst",
    Err("setting_locked")
)]
fn an_operator_policy_caps_a_crawls_pacing(
    #[case] cap: Value,
    #[case] run: Value,
    #[case] key: &str,
    #[case] held_to: Result<Value, &str>,
) {
    let opened = resolve(
        &Layers {
            operator_policy: policy(json!({}), json!({}), cap),
            run: values(SettingsLayer::Run, run),
            ..Layers::default()
        },
        Product::Foxhound,
        Product::Foxhound,
    );

    assert_eq!(
        opened
            .map(|opened| opened.value(catalog_key(key)).clone())
            .map_err(|refused| refused.code()),
        held_to
    );
}

/// Covers: `story:6-247`, `setting:politeness.domain.adaptive_delay`
#[test]
fn an_operator_policy_locks_the_adaptive_delay_on() {
    let locked = json!({ "politeness": { "domain": { "adaptive_delay": true } } });
    let layers = Layers {
        operator_policy: policy(locked.clone(), locked, json!({})),
        run: values(
            SettingsLayer::Run,
            json!({ "politeness": { "domain": { "adaptive_delay": false } } }),
        ),
        ..Layers::default()
    };

    assert_eq!(refusal(&layers).code(), "setting_locked");
}

/// Covers: `story:3-143`
#[test]
fn a_crawls_key_on_a_collie_run_of_a_foxhound_engine_is_not_applicable() {
    let layers = only(SettingsLayer::Run, "crawl.retry.max", &json!(5));

    let refused = resolve(&layers, Product::Foxhound, Product::Collie).unwrap_err();

    assert_eq!(refused.code(), "setting_not_applicable");
}

/// Covers: `story:3-143`
#[test]
fn a_collie_engine_refuses_a_recipe_that_names_foxhound() {
    let manifest = RecipeManifest {
        version: RECIPE_MANIFEST_VERSION,
        name: "catalog-crawl".to_owned(),
        product: Product::Foxhound,
        entry: RecipeEntry::Crawl("catalog.crawl.json".to_owned()),
        runtime: None,
        settings: Map::new(),
        expose: std::collections::BTreeMap::new(),
    };

    let refused = Recipe::read(&manifest, Product::Collie);

    assert_eq!(
        refused,
        Err(SettingsError::NotInProduct {
            key: "catalog-crawl".to_owned(),
            needs: Product::Foxhound,
        })
    );
}

/// Covers: `story:3-89`
#[test]
fn an_explanation_lists_each_effective_value_with_its_layers() {
    let explained = resolved(&every_layer_sets_navigation()).explain(
        &["timeout.nav".to_owned(), "timeout.navigation".to_owned()],
        Vec::new(),
    );

    assert_eq!(
        serde_json::to_value(&explained).unwrap(),
        json!({
            "policy_version": "sha256:0123456789abcdef",
            "files": [],
            "settings": [{
                "key": "timeout.navigation",
                "products": ["collie", "foxhound"],
                "applied": true,
                "value": 5_000,
                "layer": "run",
                "origin": "settings",
                "weakens": false,
                "user_settable": true,
            }],
        })
    );
}

#[test]
fn a_configuration_file_reads_its_settings_nested_by_key() {
    let text = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 2000\n\n[settings.network.resolve]\n\"staging.example\" = [\"127.0.0.1\"]\n";

    let read = configuration(SettingsLayer::UserConfiguration, text, Product::Collie).unwrap();

    assert_eq!(
        (read.get("timeout.navigation"), read.get("network.resolve")),
        (
            Some(&json!(2000)),
            Some(&json!({ "staging.example": ["127.0.0.1"] }))
        )
    );
}

/// This crate's Product version, the engine's.
fn engine() -> ProductVersion {
    ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap()
}

/// Covers: `format:user-configuration`
#[rstest]
#[case::no_version("[settings.timeout]\nnavigation = 2000\n")]
#[case::an_entry_outside_settings("version = \"0.1\"\ntimeout = 1\n")]
#[case::a_lowest_minor_that_is_no_minor("version = \"0.1\"\nlowest_minor = \"1\"\n")]
#[case::no_toml("version = ")]
fn a_settings_file_that_is_not_one_this_engine_reads_is_invalid(#[case] text: &str) {
    let read = configuration(SettingsLayer::UserConfiguration, text, Product::Collie);

    assert_eq!(read.map(|_| ()).unwrap_err().code(), "setting_invalid");
}

#[test]
fn an_operator_policy_cap_is_on_a_count_or_a_duration() {
    let text = "version = \"0.1\"\n[cap.egress]\noffline = true\n";

    let read = operator_policy(text, Product::Collie, &engine());

    assert_eq!(read.map(|_| ()).unwrap_err().code(), "setting_invalid");
}

#[test]
fn an_operator_policy_version_is_its_digest() {
    let read = operator_policy("version = \"0.1\"\n", Product::Collie, &engine()).unwrap();

    assert_eq!(read.version.as_deref(), Some("sha256:0227dc879fda140d"));
}

/// Covers: `story:3-77`
#[rstest]
#[case::unmanaged("version = \"0.1\"\n", None)]
#[case::managed(
    "version = \"0.1\"\n\n[managed]\ninstall_limits = [{ usage_kind = \"paid_solves\", currency = \"USD\", period = { every = \"month\", time_zone = \"Europe/Paris\" }, amount = 20000000 }]\n",
    Some(json!({ "install_limits": [{
        "usage_kind": "paid_solves",
        "currency": "USD",
        "period": { "every": "month", "time_zone": "Europe/Paris" },
        "amount": 20_000_000,
    }] })),
)]
#[case::managed_with_no_limit("version = \"0.1\"\n\n[managed]\n", Some(json!({})))]
fn a_managed_operator_policy_names_its_install_limits(
    #[case] text: &str,
    #[case] managed: Option<Value>,
) {
    let read = operator_policy(text, Product::Collie, &engine()).unwrap();

    assert_eq!(
        read.managed
            .map(|managed| serde_json::to_value(managed).unwrap()),
        managed
    );
}

#[test]
fn a_managed_limit_that_does_not_read_is_refused() {
    let refused = operator_policy(
        "version = \"0.1\"\n\n[managed]\ninstall_limits = [{ usage_kind = \"requests\" }]\n",
        Product::Collie,
        &engine(),
    );

    assert_eq!(
        refused.map(drop).map_err(|error| error.code()),
        Err("setting_invalid")
    );
}

/// Covers: `story:3-142`
#[test]
fn rewriting_a_shared_file_keeps_every_other_entry_byte_for_byte() {
    let text = "version = \"0.1\"\n# Foxhound's, kept by Collie.\n[settings.crawl.retry]\nmax = 5 # five\n\n[settings.timeout]\nnavigation = 2000 # two seconds\n";

    let rewritten = rewrite(text, "settings", "timeout.navigation", &json!(3000)).unwrap();

    assert_eq!(
        rewritten,
        "version = \"0.1\"\n# Foxhound's, kept by Collie.\n[settings.crawl.retry]\nmax = 5 # five\n\n[settings.timeout]\nnavigation = 3000 # two seconds\n"
    );
}

/// Every test home's user configuration (`TEST_SETTINGS` and the test's
/// `log.level`) is already in the order the writer keeps: a setting the
/// person surface or `config set` writes leaves every other byte as it was.
#[rstest]
#[case::as_created(None)]
#[case::with_a_log_level_set_since(Some("debug"))]
fn a_write_to_the_test_homes_user_configuration_keeps_every_other_byte(
    #[case] log_level: Option<&str>,
) {
    let env = goodfetch_test_support::TestEnv::new();
    if let Some(filter) = log_level {
        env.log_level(filter);
    }
    let files = SettingsFiles::of(&Home::new(env.home().to_owned()), &engine());
    #[expect(
        clippy::disallowed_methods,
        reason = "a synchronous test reads the file, outside any async worker"
    )]
    let text = std::fs::read_to_string(files.user_configuration()).unwrap();

    let rewritten = rewrite(&text, "settings", "timeout.navigation", &json!(45000)).unwrap();

    assert_eq!(
        rewritten,
        format!("{text}\n[settings.timeout]\nnavigation = 45000\n")
    );
}

/// Covers: `story:3-133`
#[rstest]
#[case::the_home("GOODFETCH_HOME")]
#[case::collies_engine_path("GOODFETCH_COLLIE_ENGINE_PATH")]
#[case::foxhounds_engine_path("GOODFETCH_FOXHOUND_ENGINE_PATH")]
#[case::the_browsers_path("GOODFETCH_BROWSERS_PATH")]
fn a_deployment_variable_of_either_product_is_on_the_closed_list(#[case] name: &str) {
    let environment = std::collections::BTreeMap::from([(name.into(), "/opt/goodfetch".into())]);

    assert_eq!(check_environment(&environment), Ok(()));
}

/// Covers: `story:3-133`, `error:setting_unknown`
#[test]
fn an_unknown_goodfetch_variable_names_the_closest_deployment_variable() {
    let environment = std::collections::BTreeMap::from([("GOODFETCH_HOMES".into(), "/opt".into())]);

    assert_eq!(
        check_environment(&environment),
        Err(SettingsError::Unknown {
            key: "GOODFETCH_HOMES".to_owned(),
            layer: None,
            closest: Some("GOODFETCH_HOME".to_owned()),
        })
    );
}

/// Covers: `story:3-133`, `error:setting_invalid`
#[test]
fn an_empty_deployment_variable_is_invalid() {
    let environment = std::collections::BTreeMap::from([("GOODFETCH_HOME".into(), "".into())]);

    assert_eq!(
        check_environment(&environment).unwrap_err().code(),
        "setting_invalid"
    );
}

/// `GOODFETCH_EKS_FARGATE_PROFILE` is the pod's Fargate profile label, which
/// the downward API gives as an empty value on a node of any other kind, so
/// it alone may be empty.
/// Covers: `story:4-86`
#[test]
fn an_empty_eks_fargate_profile_is_a_pod_off_fargate() {
    let environment =
        std::collections::BTreeMap::from([("GOODFETCH_EKS_FARGATE_PROFILE".into(), "".into())]);

    assert_eq!(check_environment(&environment), Ok(()));
}

/// The engine's channels are the ones the protocol crate lists, which the
/// SDKs' checks take from it.
#[test]
fn the_channels_are_the_protocols_list() {
    assert_eq!(
        crate::Channel::ALL.map(crate::Channel::name),
        goodfetch_protocol::settings::CHANNELS
    );
}

/// A value the engine parses later is parsed here, so a bad one is
/// refused before any engine starts (ADR 0083).
/// Covers: `story:11-73`, `error:setting_invalid`
#[rstest]
#[case::no_channel(
    "GOODFETCH_CHANNEL",
    "nightly",
    "`nightly` is no channel; one of npm, pypi, crates-io, homebrew, oci, installer"
)]
#[case::a_channel_in_capitals(
    "GOODFETCH_CHANNEL",
    "NPM",
    "`NPM` is no channel; one of npm, pypi, crates-io, homebrew, oci, installer"
)]
#[case::a_drain_grace_in_seconds(
    "GOODFETCH_DAEMON_DRAIN_GRACE",
    "5s",
    "`5s` is no whole number of milliseconds"
)]
#[case::a_negative_drain_grace(
    "GOODFETCH_DAEMON_DRAIN_GRACE",
    "-1",
    "`-1` is no whole number of milliseconds"
)]
#[case::a_drain_grace_past_u64(
    "GOODFETCH_DAEMON_DRAIN_GRACE",
    "18446744073709551616",
    "`18446744073709551616` is no whole number of milliseconds"
)]
#[case::a_daemon_address_by_host_name(
    "GOODFETCH_DAEMON_ADDRESS",
    "localhost:7900",
    "`localhost:7900` is no `host:port`"
)]
#[case::an_ops_address_without_a_port(
    "GOODFETCH_OPS_ADDRESS",
    "0.0.0.0",
    "`0.0.0.0` is no `host:port`"
)]
fn an_unparsable_deployment_value_is_invalid(
    #[case] name: &str,
    #[case] value: &str,
    #[case] reason: &str,
) {
    let environment = std::collections::BTreeMap::from([(name.into(), value.into())]);

    assert_eq!(
        check_environment(&environment),
        Err(SettingsError::Invalid {
            key: name.to_owned(),
            layer: None,
            reason: reason.to_owned(),
        })
    );
}

/// A channel, a whole number of milliseconds, `+` signed as Rust reads
/// one, up to `u64::MAX`, and an IPv4 or IPv6 address and port pass.
#[rstest]
#[case::a_channel("GOODFETCH_CHANNEL", "crates-io")]
#[case::no_drain_grace("GOODFETCH_DAEMON_DRAIN_GRACE", "0")]
#[case::a_signed_drain_grace("GOODFETCH_DAEMON_DRAIN_GRACE", "+5")]
#[case::the_longest_drain_grace("GOODFETCH_DAEMON_DRAIN_GRACE", "18446744073709551615")]
#[case::an_ipv4_daemon_address("GOODFETCH_DAEMON_ADDRESS", "127.0.0.1:7900")]
#[case::an_ipv6_ops_address_with_its_scope("GOODFETCH_OPS_ADDRESS", "[fe80::1%2]:9464")]
fn a_parsable_deployment_value_passes(#[case] name: &str, #[case] value: &str) {
    let environment = std::collections::BTreeMap::from([(name.into(), value.into())]);

    assert_eq!(check_environment(&environment), Ok(()));
}

#[test]
fn a_variable_outside_the_reserved_prefix_is_not_checked() {
    let environment = std::collections::BTreeMap::from([("GOODFETCHER".into(), "".into())]);

    assert_eq!(check_environment(&environment), Ok(()));
}

mod settings_file {
    goodfetch_test_support::fuzz_replay!(crate::settings::fuzz_settings_file, "fuzz/settings_file");
}

proptest! {
    /// A higher layer wins only where no lower layer locked the value
    /// (ADR 0028), for any layers that set, lock or leave a duration.
    /// Covers: `story:3-86`
    #[test]
    fn a_higher_layer_wins_only_where_no_lower_layer_locked(
        policy_value in proptest::option::of(0_u64..100_000),
        locked in any::<bool>(),
        user in proptest::option::of(0_u64..100_000),
        project in proptest::option::of(0_u64..100_000),
        run in proptest::option::of(0_u64..100_000),
    ) {
        let table = |value: Option<u64>| value.map_or_else(|| json!({}), |value| json!({ "timeout.run": value }));
        let layers = Layers {
            host: HostDefaults::default(),
            operator_policy: if locked {
                policy(json!({}), table(policy_value), json!({}))
            } else {
                policy(table(policy_value), json!({}), json!({}))
            },
            user_configuration: values(SettingsLayer::UserConfiguration, table(user)),
            group_member: Values::default(),
            project_configuration: values(SettingsLayer::ProjectConfiguration, table(project)),
            recipe: None,
            registered: Values::default(),
            connection: Values::default(),
            run: values(SettingsLayer::Run, table(run)),
        };
        let lock_holds = locked && policy_value.is_some();
        let above = [user, project, run].iter().any(Option::is_some);

        let outcome = resolve(&layers, Product::Collie, Product::Collie);

        if lock_holds && above {
            prop_assert_eq!(outcome.unwrap_err().code(), "setting_locked");
        } else {
            let expected = run.or(project).or(user).or(policy_value);
            let effective = outcome.unwrap();
            prop_assert_eq!(effective.value(catalog_key("timeout.run")).as_u64(), expected);
        }
    }
}

mod group_member;
mod hooks;
mod operator_policy;
mod placeholders;
mod plugin_approvals;
mod presets;
mod scopes;
mod unbuilt;
mod versions;

/// Covers: `setting:run_state.key_reference`
#[rstest]
#[case::the_catalogs_where_the_host_gives_none(None, None, json!("keychain:goodfetch/run-state-key"), SettingsLayer::Default)]
#[case::the_hosts_in_its_place(Some("secretfile:run-state-key"), None, json!("secretfile:run-state-key"), SettingsLayer::Default)]
#[case::a_layers_over_the_hosts(Some("secretfile:run-state-key"), Some("env:SHOP_KEY"), json!("env:SHOP_KEY"), SettingsLayer::UserConfiguration)]
fn a_default_is_the_hosts_where_it_gives_one_and_still_the_default_layers(
    #[case] host: Option<&str>,
    #[case] user: Option<&str>,
    #[case] value: Value,
    #[case] layer: SettingsLayer,
) {
    let layers = Layers {
        host: host.map_or_else(HostDefaults::default, |host| {
            HostDefaults::default().with(&RUN_STATE_KEY_REFERENCE, json!(host))
        }),
        user_configuration: values(
            SettingsLayer::UserConfiguration,
            user.map_or_else(
                || json!({}),
                |user| json!({ "run_state": { "key_reference": user } }),
            ),
        ),
        ..Layers::default()
    };

    let resolved = resolve(&layers, Product::Collie, Product::Collie).unwrap();

    let effective = resolved.effective(&RUN_STATE_KEY_REFERENCE).unwrap();
    assert_eq!((&effective.value, effective.layer), (&value, layer));
}

/// A Recipe's Run is known as one, so the rules that hold a Recipe to less
/// than the program's own code, such as the `file:` rule, can read it.
/// Covers: `story:4-6`
#[rstest]
#[case::a_recipes_run(Some(recipe(json!({}), &[])), true)]
#[case::the_programs_own_run(None, false)]
fn the_resolved_settings_say_whether_the_run_is_a_recipes(
    #[case] recipe: Option<Recipe>,
    #[case] expected: bool,
) {
    let layers = Layers {
        recipe,
        ..Layers::default()
    };

    assert_eq!(resolved(&layers).recipe_run(), expected);
}

/// Story 4-16 (ADR 0017): `egress.no_private_endpoints` is the Operator
/// policy's alone, as Goodfetch Cloud sets it: from any other layer it is
/// refused with `setting_locked`, and the policy's own value is taken
/// (positive control).
/// Covers: `story:4-16`, `error:setting_locked`, `setting:egress.no_private_endpoints`
#[rstest]
#[case::from_a_recipe(SettingsLayer::Recipe, false)]
#[case::from_the_run(SettingsLayer::Run, false)]
#[case::from_user_configuration(SettingsLayer::UserConfiguration, false)]
#[case::from_project_configuration(SettingsLayer::ProjectConfiguration, false)]
#[case::from_the_operator_policy(SettingsLayer::OperatorPolicy, true)]
fn no_private_endpoints_is_taken_from_the_operator_policy_alone(
    #[case] layer: SettingsLayer,
    #[case] taken: bool,
) {
    let layers = only(layer, "egress.no_private_endpoints", &json!(true));

    let resolved = resolve(&layers, Product::Foxhound, Product::Foxhound);

    match resolved {
        Ok(effective) => assert_eq!(
            (
                taken,
                effective.value(catalog_key("egress.no_private_endpoints"))
            ),
            (true, &json!(true))
        ),
        Err(refused) => assert_eq!((taken, refused.code()), (false, "setting_locked")),
    }
}

/// Story 4-11 (spec #563): `egress.private_ranges` is set by the program's
/// own code, configuration and the Operator policy; a Client acting for a
/// model is refused with `setting_locked`, and so is a Recipe unless the
/// Operator policy's `egress.recipe_private_ranges` allows it.
/// Covers: `story:4-11`, `error:setting_locked`, `setting:egress.private_ranges`, `setting:egress.recipe_private_ranges`
#[rstest]
#[case::from_the_programs_own_code(SettingsLayer::Run, false, false, true)]
#[case::from_a_model(SettingsLayer::Run, true, false, false)]
#[case::from_a_model_even_where_recipes_may(SettingsLayer::Run, true, true, false)]
#[case::from_user_configuration(SettingsLayer::UserConfiguration, false, false, true)]
#[case::from_project_configuration(SettingsLayer::ProjectConfiguration, false, false, true)]
#[case::from_a_models_project_configuration(
    SettingsLayer::ProjectConfiguration,
    true,
    false,
    false
)]
#[case::from_the_operator_policy(SettingsLayer::OperatorPolicy, false, false, true)]
#[case::from_a_recipe(SettingsLayer::Recipe, false, false, false)]
#[case::from_a_recipe_the_operator_policy_allows(SettingsLayer::Recipe, false, true, true)]
fn private_ranges_are_never_a_models_and_a_recipes_only_where_the_operator_policy_allows(
    #[case] layer: SettingsLayer,
    #[case] for_model: bool,
    #[case] recipes_may: bool,
    #[case] taken: bool,
) {
    let ranges = json!(["127.0.0.0/8"]);
    let mut layers = only(layer, "egress.private_ranges", &ranges);
    if for_model {
        layers.run = layers.run.from_model();
        layers.project_configuration = layers.project_configuration.from_model();
    }
    if recipes_may {
        layers
            .operator_policy
            .settings
            .applied
            .insert("egress.recipe_private_ranges", json!(true));
    }

    let resolved = resolve(&layers, Product::Foxhound, Product::Foxhound);

    match resolved {
        Ok(effective) => assert_eq!(
            (taken, effective.value(catalog_key("egress.private_ranges"))),
            (true, &ranges)
        ),
        Err(refused) => assert_eq!(
            (
                taken,
                refused.code(),
                matches!(&refused, SettingsError::Locked { key, .. } if key == "egress.private_ranges")
            ),
            (false, "setting_locked", true),
            "{refused:?}"
        ),
    }
}

/// A run that lists private ranges is weakened: its Run report's
/// `weakened` names `egress.private_ranges` and the layer that set it,
/// and one that lists none is not (positive control).
/// Covers: `story:4-11`, `setting:egress.private_ranges`
#[test]
fn listing_private_ranges_weakens_the_run_and_listing_none_does_not() {
    let listed = resolved(&only(
        SettingsLayer::Run,
        "egress.private_ranges",
        &json!(["127.0.0.0/8"]),
    ));
    let none = resolved(&only(
        SettingsLayer::Run,
        "egress.private_ranges",
        &json!([]),
    ));

    let names = |resolved: &Resolved| -> Vec<(String, SettingsLayer)> {
        resolved
            .weakened()
            .into_iter()
            .map(|weakened| (weakened.key, weakened.layer))
            .filter(|(key, _)| key.starts_with("egress."))
            .collect()
    };
    assert_eq!(
        (names(&listed), names(&none)),
        (
            vec![("egress.private_ranges".to_owned(), SettingsLayer::Run)],
            vec![]
        )
    );
}

/// Each entry is a CIDR range, an address or a host name; any other value
/// is `setting_invalid` naming the key.
/// Covers: `story:4-11`, `error:setting_invalid`, `setting:egress.private_ranges`
#[rstest]
#[case::a_range_too_long(json!(["10.0.0.0/33"]))]
#[case::a_path(json!(["intranet.example/admin"]))]
#[case::a_url(json!(["http://intranet.example"]))]
#[case::a_wildcard(json!(["*.example"]))]
#[case::no_list(json!("127.0.0.0/8"))]
fn a_private_range_that_is_no_range_address_or_host_is_invalid(#[case] value: Value) {
    let refused = Values::read(
        SettingsLayer::Run,
        &nested(json!({ "egress": { "private_ranges": value } })),
        Product::Collie,
    )
    .unwrap_err();

    assert_eq!(
        (
            refused.code(),
            matches!(&refused, SettingsError::Invalid { key, .. } if key == "egress.private_ranges")
        ),
        ("setting_invalid", true),
        "{refused:?}"
    );
}

/// A Session source's `domains` are registrable domains (ADR 0056): a host
/// below one, from any layer, is `setting_invalid` naming the registrable
/// domain to give instead.
/// Covers: `story:5-62`, `setting:session.source`, `error:setting_invalid`
#[rstest]
#[case::a_subdomain_from_the_run(
    SettingsLayer::Run,
    json!({ "kind": "cdp_url", "url": "http://127.0.0.1:9222", "domains": ["www.example.com"] }),
    "www.example.com",
    "example.com"
)]
#[case::below_a_two_label_suffix_from_user_configuration(
    SettingsLayer::UserConfiguration,
    json!({ "kind": "running_browser", "browser": "chrome", "domains": ["shop.test", "Account.Example.CO.UK."] }),
    "Account.Example.CO.UK.",
    "example.co.uk"
)]
fn a_session_source_domain_below_its_registrable_domain_is_invalid(
    #[case] layer: SettingsLayer,
    #[case] source: Value,
    #[case] domain: &str,
    #[case] registrable: &str,
) {
    let refused = Values::read(
        layer,
        &nested(json!({ "session": { "source": source } })),
        Product::Collie,
    )
    .unwrap_err();

    assert_eq!(
        refused,
        SettingsError::NotRegistrable {
            key: "session.source".to_owned(),
            layer: Some(layer),
            domain: domain.to_owned(),
            registrable: registrable.to_owned(),
        }
    );
    assert_eq!(refused.code(), "setting_invalid");
}

/// Registrable domains, an address and a single-label host are taken as
/// written, and a source without `domains` has none to check.
/// Covers: `setting:session.source`
#[rstest]
#[case::registrable_domains(json!({ "kind": "state_file", "path": "state.json", "domains": ["example.com", "shop.test", "example.co.uk"] }))]
#[case::an_address_and_a_single_label(json!({ "kind": "cdp_url", "url": "http://127.0.0.1:9222", "domains": ["127.0.0.1", "localhost"] }))]
#[case::no_domains(json!({ "kind": "saved_identity", "name": "shop" }))]
fn a_session_source_of_registrable_domains_is_taken(#[case] source: Value) {
    let read = Values::read(
        SettingsLayer::Run,
        &nested(json!({ "session": { "source": source } })),
        Product::Collie,
    )
    .unwrap();

    assert_eq!(read.get("session.source"), Some(&source));
}

/// A `state_file`'s `key`, which opens a session export bundle, is a Secret
/// reference (ADRs 0015 and 0092): a passphrase written in its place is
/// `setting_invalid`, whose message never repeats it.
/// Covers: `story:4-68`, `setting:session.source`, `error:setting_invalid`
#[rstest]
#[case::a_passphrase_with_spaces("c4n4ry horse battery staple")]
#[case::a_word_without_a_provider("c4n4rypassphrase")]
fn a_state_file_key_given_as_a_passphrase_is_invalid(#[case] passphrase: &str) {
    let refused = Values::read(
        SettingsLayer::Run,
        &nested(json!({ "session": { "source": {
            "kind": "state_file",
            "path": "login.age",
            "format": "session_export",
            "key": passphrase,
        } } })),
        Product::Collie,
    )
    .unwrap_err();

    let shown = format!("{refused} {refused:?}");
    assert_eq!(
        (
            refused.code(),
            matches!(&refused, SettingsError::Invalid { key, .. } if key == "session.source"),
            shown.contains("c4n4ry"),
        ),
        ("setting_invalid", true, false),
        "{shown}"
    );
}

/// A `state_file`'s `key` that is a Secret reference is taken.
/// Covers: `story:4-68`, `setting:session.source`
#[test]
fn a_state_file_key_given_as_a_secret_reference_is_taken() {
    let source = json!({
        "kind": "state_file",
        "path": "login.age",
        "format": "session_export",
        "key": "env:LOGIN_PASSPHRASE",
    });

    let read = Values::read(
        SettingsLayer::Run,
        &nested(json!({ "session": { "source": source } })),
        Product::Collie,
    )
    .unwrap();

    assert_eq!(read.get("session.source"), Some(&source));
}

/// Browser and Profile directory sources require a non-empty `domains` list,
/// `*` is accepted only when written explicitly, and partial wildcards such
/// as `*.example.com` are refused (ADR 0056).
/// Covers: `story:12-91`, `setting:session.source`, `error:setting_invalid`
#[rstest]
#[case::profile_directory_empty_domains(json!({ "kind": "profile_directory", "path": "/tmp/p", "browser": "chrome", "domains": [] }))]
#[case::installed_browser_empty_domains(json!({ "kind": "installed_browser", "browser": "chrome", "domains": [] }))]
#[case::running_browser_empty_domains(json!({ "kind": "running_browser", "browser": "chrome", "domains": [] }))]
#[case::cdp_url_empty_domains(json!({ "kind": "cdp_url", "url": "ws://127.0.0.1:9222/devtools/browser/a", "domains": [] }))]
#[case::partial_wildcard(json!({ "kind": "running_browser", "browser": "chrome", "domains": ["*.example.com"] }))]
#[case::blank_domain(json!({ "kind": "running_browser", "browser": "chrome", "domains": ["  "] }))]
#[case::state_file_neither_path_nor_upload(json!({ "kind": "state_file" }))]
#[case::state_file_both_path_and_upload(json!({ "kind": "state_file", "path": "a.json", "upload": "{}" }))]
fn session_source_structural_and_domain_refusals(#[case] source: Value) {
    let refused = Values::read(
        SettingsLayer::Run,
        &nested(json!({ "session": { "source": source } })),
        Product::Collie,
    )
    .unwrap_err();

    assert_eq!(refused.code(), "setting_invalid", "{refused}");
}

/// `*` is accepted when written explicitly in `session.source.domains`, and
/// `state_file` accepts an uploaded body in `upload` (ADR 0056).
/// Covers: story:12-91, setting:session.source
#[rstest]
#[case::explicit_star_running_browser(json!({ "kind": "running_browser", "browser": "chrome", "domains": ["*"] }))]
#[case::explicit_star_profile_directory(json!({ "kind": "profile_directory", "path": "/tmp/p", "browser": "chrome", "domains": ["*"] }))]
#[case::explicit_star_installed_browser(json!({ "kind": "installed_browser", "browser": "chrome", "domains": ["*"] }))]
#[case::state_file_upload(json!({ "kind": "state_file", "upload": "{\"cookies\":[],\"origins\":[]}" }))]
fn session_source_explicit_star_and_upload_accepted(#[case] source: Value) {
    let read = Values::read(
        SettingsLayer::Run,
        &nested(json!({ "session": { "source": source } })),
        Product::Collie,
    )
    .unwrap();

    assert_eq!(read.get("session.source"), Some(&source));
}

/// Full matrix of ADR 0056's `session.source` rules per source kind and Daemon
/// mode (single-user, Daemon with accounts, Browser host, and Operator policy
/// `session.allowed_sources`), checking every refusal names its fix.
/// Covers: `story:12-91`, `setting:session.source`, `setting:session.allowed_sources`, `error:setting_locked`, `error:setting_not_applicable`, `error:setting_invalid`
#[rstest]
// Single-user Daemon / Attached engine (no accounts, no policy restriction): all valid kinds accepted.
#[case::single_user_saved_identity(json!({ "kind": "saved_identity", "name": "work" }), false, None, false, false, false, None)]
#[case::single_user_state_file_path(json!({ "kind": "state_file", "path": "state.json" }), false, None, false, false, false, None)]
#[case::single_user_state_file_upload(json!({ "kind": "state_file", "upload": "{}" }), false, None, false, false, false, None)]
#[case::single_user_cookie_header(json!({ "kind": "cookie_header", "header": "a=1", "domain": "example.com" }), false, None, false, false, false, None)]
#[case::single_user_profile_directory(json!({ "kind": "profile_directory", "path": "/tmp/p", "browser": "chrome", "domains": ["example.com"] }), false, None, false, false, false, None)]
#[case::single_user_installed_browser(json!({ "kind": "installed_browser", "browser": "chrome", "domains": ["example.com"] }), false, None, false, false, false, None)]
#[case::single_user_running_browser(json!({ "kind": "running_browser", "browser": "chrome", "domains": ["example.com"] }), false, None, false, false, false, None)]
#[case::single_user_cdp_url(json!({ "kind": "cdp_url", "url": "ws://127.0.0.1:9222/devtools/browser/a" }), false, None, false, false, false, None)]
// Daemon with accounts (default, no Operator policy override, no Browser host):
#[case::accounts_saved_identity(json!({ "kind": "saved_identity", "name": "work" }), true, None, false, false, false, None)]
#[case::accounts_cookie_header(json!({ "kind": "cookie_header", "header": "a=1", "domain": "example.com" }), true, None, false, false, false, None)]
#[case::accounts_state_file_upload(json!({ "kind": "state_file", "upload": "{}" }), true, None, false, false, false, None)]
#[case::accounts_state_file_path_refused(json!({ "kind": "state_file", "path": "state.json" }), true, None, false, false, false, Some(("setting_not_applicable", "upload")))]
#[case::accounts_profile_directory_refused(json!({ "kind": "profile_directory", "path": "/tmp/p", "browser": "chrome", "domains": ["example.com"] }), true, None, false, false, false, Some(("setting_locked", "browser.host")))]
#[case::accounts_installed_browser_refused(json!({ "kind": "installed_browser", "browser": "chrome", "domains": ["example.com"] }), true, None, false, false, false, Some(("setting_locked", "browser.host")))]
#[case::accounts_running_browser_refused(json!({ "kind": "running_browser", "browser": "chrome", "domains": ["example.com"] }), true, None, false, false, false, Some(("setting_locked", "browser.host")))]
#[case::accounts_cdp_url_refused(json!({ "kind": "cdp_url", "url": "ws://127.0.0.1:9222/devtools/browser/a" }), true, None, false, false, false, Some(("setting_locked", "browser.host")))]
// Daemon with accounts + Browser host serves the machine-bound kinds, while state_file path stays refused:
#[case::accounts_browser_host_profile_directory(json!({ "kind": "profile_directory", "path": "/tmp/p", "browser": "chrome", "domains": ["example.com"] }), true, None, true, false, false, None)]
#[case::accounts_browser_host_installed_browser(json!({ "kind": "installed_browser", "browser": "chrome", "domains": ["example.com"] }), true, None, true, false, false, None)]
#[case::accounts_browser_host_running_browser(json!({ "kind": "running_browser", "browser": "chrome", "domains": ["example.com"] }), true, None, true, false, false, None)]
#[case::accounts_browser_host_cdp_url(json!({ "kind": "cdp_url", "url": "ws://127.0.0.1:9222/devtools/browser/a" }), true, None, true, false, false, None)]
#[case::accounts_browser_host_state_file_path_still_refused(json!({ "kind": "state_file", "path": "state.json" }), true, None, true, false, false, Some(("setting_not_applicable", "upload")))]
// Daemon with accounts + Operator policy session.allowed_sources explicitly allows a machine kind:
#[case::accounts_policy_allows_profile_directory(json!({ "kind": "profile_directory", "path": "/tmp/p", "browser": "chrome", "domains": ["example.com"] }), true, Some(&["profile_directory"][..]), false, false, false, None)]
#[case::accounts_policy_allows_cdp_url(json!({ "kind": "cdp_url", "url": "ws://127.0.0.1:9222/devtools/browser/a" }), true, Some(&["cdp_url"][..]), false, false, false, None)]
// Any engine + Operator policy session.allowed_sources excludes a kind:
#[case::single_user_policy_excludes_cookie_header(json!({ "kind": "cookie_header", "header": "a=1", "domain": "example.com" }), false, Some(&["saved_identity"][..]), false, false, false, Some(("setting_locked", "session.allowed_sources")))]
#[case::accounts_policy_excludes_saved_identity(json!({ "kind": "saved_identity", "name": "work" }), true, Some(&["state_file"][..]), false, false, false, Some(("setting_locked", "session.allowed_sources")))]
// cdp_url requires domains for a model/Recipe run or import:
#[case::cdp_url_model_requires_domains(json!({ "kind": "cdp_url", "url": "ws://127.0.0.1:9222/devtools/browser/a" }), false, None, false, true, false, Some(("setting_invalid", "domains")))]
#[case::cdp_url_import_requires_domains(json!({ "kind": "cdp_url", "url": "ws://127.0.0.1:9222/devtools/browser/a" }), false, None, false, false, true, Some(("setting_invalid", "domains")))]
#[case::cdp_url_model_with_star_accepted(json!({ "kind": "cdp_url", "url": "ws://127.0.0.1:9222/devtools/browser/a", "domains": ["*"] }), false, None, false, true, false, None)]
fn session_source_policy_matrix_per_kind_and_daemon(
    #[case] raw_source: Value,
    #[case] daemon_with_accounts: bool,
    #[case] allowed_sources: Option<&[&str]>,
    #[case] browser_host_served: bool,
    #[case] acting_for_model_or_recipe: bool,
    #[case] for_import: bool,
    #[case] expected_refusal: Option<(&str, &str)>,
) {
    let source: goodfetch_protocol::settings::session_source::SessionSource =
        serde_json::from_value(raw_source).expect("valid SessionSource JSON");
    let policy = super::SessionSourcePolicy {
        daemon_with_accounts,
        allowed_sources: allowed_sources
            .map(|list| list.iter().map(|entry| (*entry).to_owned()).collect()),
        browser_host_served,
        require_cdp_url_domains: acting_for_model_or_recipe || for_import,
    };

    let outcome = super::check_session_source_policy(&source, SettingsLayer::Run, &policy);
    match expected_refusal {
        None => assert_eq!(outcome, Ok(()), "expected acceptance for {source:?}"),
        Some((expected_code, expected_fix_fragment)) => {
            let err = outcome.expect_err("expected refusal");
            assert_eq!(err.code(), expected_code, "{err}");
            let rendered = err.to_string();
            assert!(
                rendered.contains(expected_fix_fragment),
                "refusal message must name its fix `{expected_fix_fragment}`: {rendered}"
            );
        }
    }
}

/// `widened_source_domains` detects adding a new domain or `*` and ignores
/// unchanged or narrowed lists (ADR 0056).
/// Covers: story:12-92, setting:session.source
#[test]
fn widened_source_domains_detects_widening_and_ignores_narrowing() {
    use goodfetch_protocol::settings::session_source::{BrowserName, SessionSource};

    let one = SessionSource::RunningBrowser {
        browser: BrowserName::Chrome,
        domains: vec!["example.com".to_owned()],
        path: None,
    };
    let two = SessionSource::RunningBrowser {
        browser: BrowserName::Chrome,
        domains: vec!["example.com".to_owned(), "other.test".to_owned()],
        path: None,
    };
    let star = SessionSource::RunningBrowser {
        browser: BrowserName::Chrome,
        domains: vec!["*".to_owned()],
        path: None,
    };

    let widened = super::widened_source_domains(Some(&one), Some(&two)).expect("widened");
    assert_eq!(widened.added, vec!["other.test".to_owned()]);
    assert_eq!(super::widened_source_domains(Some(&two), Some(&one)), None);
    assert_eq!(super::widened_source_domains(Some(&one), Some(&one)), None);
    let to_star = super::widened_source_domains(Some(&two), Some(&star)).expect("widened to *");
    assert_eq!(to_star.added, vec!["*".to_owned()]);
    assert_eq!(super::widened_source_domains(Some(&star), Some(&two)), None);
}

/// What `key` resolves to when user configuration sets it to `configured`
/// and `layer` gives `value`, from a Client acting for a model where
/// `for_model`: the value taken, or the refusal's code and key.
fn over_configuration(
    key: &str,
    configured: &Value,
    layer: SettingsLayer,
    for_model: bool,
    value: &Value,
) -> Result<Value, (&'static str, String)> {
    let mut layers = only(layer, key, value);
    if layer != SettingsLayer::UserConfiguration {
        layers.user_configuration =
            values(SettingsLayer::UserConfiguration, json!({ key: configured }));
    }
    if for_model {
        layers.run = layers.run.from_model();
        layers.project_configuration = layers.project_configuration.from_model();
    }
    over_layers(&layers, key)
}

/// Story 4-4 (spec #563, G5): a Client acting for a model and a Recipe
/// only narrow the domain policy the layers below them set: fewer hosts in
/// `egress.allowed_domains` (an entry the lower value lists, or a
/// subdomain of one, as the URL parser reads a host), more in
/// `egress.blocked_domains`. A widening value from them is
/// `setting_locked` naming the key, and the program's own code and
/// configuration still widen it (positive control).
/// Covers: `story:4-4`, `error:setting_locked`, `setting:egress.allowed_domains`, `setting:egress.blocked_domains`
#[rstest]
#[case::allowed_every_host_narrowed_by_a_model("egress.allowed_domains", json!(["*"]), SettingsLayer::Run, true, json!(["scope.test"]), Ok(json!(["scope.test"])))]
#[case::allowed_narrowed_to_a_subdomain_by_a_model("egress.allowed_domains", json!(["scope.test", "elsewhere.test"]), SettingsLayer::Run, true, json!(["www.scope.test"]), Ok(json!(["www.scope.test"])))]
#[case::allowed_narrowed_in_another_spelling_by_a_model("egress.allowed_domains", json!(["scope.test"]), SettingsLayer::Run, true, json!(["WWW.Scope.Test."]), Ok(json!(["WWW.Scope.Test."])))]
#[case::allowed_emptied_by_a_model("egress.allowed_domains", json!(["scope.test"]), SettingsLayer::Run, true, json!([]), Ok(json!([])))]
#[case::allowed_widened_by_a_model("egress.allowed_domains", json!(["scope.test"]), SettingsLayer::Run, true, json!(["scope.test", "elsewhere.test"]), locked("egress.allowed_domains"))]
#[case::allowed_widened_to_a_parent_by_a_model("egress.allowed_domains", json!(["www.scope.test"]), SettingsLayer::Run, true, json!(["scope.test"]), locked("egress.allowed_domains"))]
#[case::allowed_widened_to_every_host_by_a_model("egress.allowed_domains", json!(["scope.test"]), SettingsLayer::Run, true, json!(["*"]), locked("egress.allowed_domains"))]
#[case::allowed_widened_by_a_name_sharing_a_suffix("egress.allowed_domains", json!(["scope.test"]), SettingsLayer::Run, true, json!(["evilscope.test"]), locked("egress.allowed_domains"))]
#[case::allowed_widened_by_an_entry_that_is_no_host("egress.allowed_domains", json!(["scope.test"]), SettingsLayer::Run, true, json!(["scope.test/path"]), locked("egress.allowed_domains"))]
#[case::allowed_widened_by_a_models_project_configuration("egress.allowed_domains", json!(["scope.test"]), SettingsLayer::ProjectConfiguration, true, json!(["elsewhere.test"]), locked("egress.allowed_domains"))]
#[case::allowed_narrowed_by_a_recipe("egress.allowed_domains", json!(["*"]), SettingsLayer::Recipe, false, json!(["scope.test"]), Ok(json!(["scope.test"])))]
#[case::allowed_widened_by_a_recipe("egress.allowed_domains", json!(["scope.test"]), SettingsLayer::Recipe, false, json!(["elsewhere.test"]), locked("egress.allowed_domains"))]
#[case::allowed_widened_by_the_programs_own_code("egress.allowed_domains", json!(["scope.test"]), SettingsLayer::Run, false, json!(["scope.test", "elsewhere.test"]), Ok(json!(["scope.test", "elsewhere.test"])))]
#[case::allowed_widened_by_project_configuration("egress.allowed_domains", json!(["scope.test"]), SettingsLayer::ProjectConfiguration, false, json!(["*"]), Ok(json!(["*"])))]
#[case::blocked_added_to_by_a_model("egress.blocked_domains", json!(["ads.test"]), SettingsLayer::Run, true, json!(["ads.test", "tracker.test"]), Ok(json!(["ads.test", "tracker.test"])))]
#[case::blocked_widened_to_a_parent_by_a_model("egress.blocked_domains", json!(["www.ads.test"]), SettingsLayer::Run, true, json!(["ads.test"]), Ok(json!(["ads.test"])))]
#[case::blocked_entry_removed_by_a_model("egress.blocked_domains", json!(["ads.test", "tracker.test"]), SettingsLayer::Run, true, json!(["ads.test"]), locked("egress.blocked_domains"))]
#[case::blocked_entry_replaced_by_its_subdomain_by_a_model("egress.blocked_domains", json!(["ads.test"]), SettingsLayer::Run, true, json!(["www.ads.test"]), locked("egress.blocked_domains"))]
#[case::blocked_every_host_dropped_by_a_model("egress.blocked_domains", json!(["*"]), SettingsLayer::Run, true, json!(["ads.test"]), locked("egress.blocked_domains"))]
#[case::blocked_entry_removed_by_a_recipe("egress.blocked_domains", json!(["ads.test"]), SettingsLayer::Recipe, false, json!([]), locked("egress.blocked_domains"))]
#[case::blocked_added_to_by_a_recipe("egress.blocked_domains", json!([]), SettingsLayer::Recipe, false, json!(["ads.test"]), Ok(json!(["ads.test"])))]
#[case::blocked_entry_removed_by_the_programs_own_code("egress.blocked_domains", json!(["ads.test"]), SettingsLayer::Run, false, json!([]), Ok(json!([])))]
fn a_model_and_a_recipe_only_narrow_the_domain_policy(
    #[case] key: &str,
    #[case] configured: Value,
    #[case] layer: SettingsLayer,
    #[case] for_model: bool,
    #[case] value: Value,
    #[case] expected: Result<Value, (&'static str, String)>,
) {
    let resolved = over_configuration(key, &configured, layer, for_model, &value);

    assert_eq!(resolved, expected);
}

/// #2434 (owner, 2026-11-11): a Recipe, and a Client acting for a model
/// through its run layer or its project configuration, never set
/// `consent.handling: off`, the value that weakens the run, unless the
/// layers below already give it, which changes nothing; `answer` and
/// `detect` stay open to them, and the program's own code and
/// configuration set `off` (positive controls).
/// Covers: `story:5-100`, `error:setting_locked`, `setting:consent.handling`
#[rstest]
#[case::off_from_a_recipe(
    "answer",
    SettingsLayer::Recipe,
    false,
    "off",
    locked("consent.handling")
)]
#[case::off_from_a_model("answer", SettingsLayer::Run, true, "off", locked("consent.handling"))]
#[case::off_from_a_models_project_configuration(
    "answer",
    SettingsLayer::ProjectConfiguration,
    true,
    "off",
    locked("consent.handling")
)]
#[case::detect_from_a_recipe("answer", SettingsLayer::Recipe, false, "detect", Ok(json!("detect")))]
#[case::detect_from_a_model("answer", SettingsLayer::Run, true, "detect", Ok(json!("detect")))]
#[case::answer_from_a_model("detect", SettingsLayer::Run, true, "answer", Ok(json!("answer")))]
#[case::off_from_the_programs_own_code("answer", SettingsLayer::Run, false, "off", Ok(json!("off")))]
#[case::off_from_project_configuration("answer", SettingsLayer::ProjectConfiguration, false, "off", Ok(json!("off")))]
#[case::off_from_user_configuration("answer", SettingsLayer::UserConfiguration, false, "off", Ok(json!("off")))]
#[case::off_a_model_repeats("off", SettingsLayer::Run, true, "off", Ok(json!("off")))]
#[case::off_a_recipe_repeats("off", SettingsLayer::Recipe, false, "off", Ok(json!("off")))]
fn a_model_and_a_recipe_never_switch_consent_handling_off(
    #[case] configured: &str,
    #[case] layer: SettingsLayer,
    #[case] for_model: bool,
    #[case] value: &str,
    #[case] expected: Result<Value, (&'static str, String)>,
) {
    let resolved = over_configuration(
        "consent.handling",
        &json!(configured),
        layer,
        for_model,
        &json!(value),
    );

    assert_eq!(resolved, expected);
}

/// #2434: `consent.handling: off` from the program's own code, from
/// configuration and from an Operator policy resolves, and the Run report's
/// `weakened` names the key and the layer that set it; `detect` weakens
/// nothing (positive control).
/// Covers: `story:5-100`, `setting:consent.handling`
#[rstest]
#[case::the_programs_own_code(SettingsLayer::Run)]
#[case::user_configuration(SettingsLayer::UserConfiguration)]
#[case::project_configuration(SettingsLayer::ProjectConfiguration)]
#[case::an_operator_policy(SettingsLayer::OperatorPolicy)]
fn consent_handling_off_weakens_the_run_and_detect_does_not(#[case] layer: SettingsLayer) {
    let weakened = |value: &str| -> Vec<(String, SettingsLayer)> {
        resolved(&only(layer, "consent.handling", &json!(value)))
            .weakened()
            .into_iter()
            .map(|weakened| (weakened.key, weakened.layer))
            .filter(|(key, _)| key == "consent.handling")
            .collect()
    };

    assert_eq!(
        (weakened("off"), weakened("detect")),
        (vec![("consent.handling".to_owned(), layer)], vec![])
    );
}

/// #2445 (owner, 2026-11-10): a Recipe, and a Client acting for a model
/// through its run layer or its project configuration, never switch a
/// security control off unless the layers below already do; they switch one
/// on, and the program's own code and configuration switch one off
/// (positive controls).
/// Covers: `story:4-74`, `error:setting_locked`, `setting:security.field_encryption`, `setting:security.secure_delete`, `setting:security.resolved_ip_check`, `setting:security.raw_cdp_egress_proxy`, `setting:security.audit_chain`, `setting:security.redaction`
#[rstest]
#[case::off_from_a_recipe(true, SettingsLayer::Recipe, false, false, None)]
#[case::off_from_a_model(true, SettingsLayer::Run, true, false, None)]
#[case::off_from_a_models_project_configuration(
    true,
    SettingsLayer::ProjectConfiguration,
    true,
    false,
    None
)]
#[case::on_from_a_recipe(false, SettingsLayer::Recipe, false, true, Some(true))]
#[case::on_from_a_model(false, SettingsLayer::Run, true, true, Some(true))]
#[case::off_a_recipe_repeats(false, SettingsLayer::Recipe, false, false, Some(false))]
#[case::off_a_model_repeats(false, SettingsLayer::Run, true, false, Some(false))]
#[case::off_from_the_programs_own_code(true, SettingsLayer::Run, false, false, Some(false))]
#[case::off_from_project_configuration(
    true,
    SettingsLayer::ProjectConfiguration,
    false,
    false,
    Some(false)
)]
#[case::off_from_user_configuration(
    true,
    SettingsLayer::UserConfiguration,
    false,
    false,
    Some(false)
)]
fn a_model_and_a_recipe_never_switch_a_security_control_off(
    #[values(
        "security.field_encryption",
        "security.secure_delete",
        "security.resolved_ip_check",
        "security.raw_cdp_egress_proxy",
        "security.audit_chain",
        "security.redaction"
    )]
    key: &str,
    #[case] configured: bool,
    #[case] layer: SettingsLayer,
    #[case] for_model: bool,
    #[case] value: bool,
    #[case] taken: Option<bool>,
) {
    let resolved = over_configuration(key, &json!(configured), layer, for_model, &json!(value));

    assert_eq!(
        resolved,
        taken.map_or_else(|| locked(key), |taken| Ok(json!(taken)))
    );
}

/// #2445: an Operator policy switches a security control off, and the Run
/// report's `weakened` names the key and its layer.
/// Covers: `story:4-74`, `setting:security.field_encryption`, `setting:security.secure_delete`, `setting:security.resolved_ip_check`, `setting:security.raw_cdp_egress_proxy`, `setting:security.audit_chain`, `setting:security.redaction`
#[rstest]
fn an_operator_policy_switches_a_security_control_off(
    #[values(
        "security.field_encryption",
        "security.secure_delete",
        "security.resolved_ip_check",
        "security.raw_cdp_egress_proxy",
        "security.audit_chain",
        "security.redaction"
    )]
    key: &str,
) {
    let layers = only(SettingsLayer::OperatorPolicy, key, &json!(false));

    let weakened: Vec<(String, SettingsLayer)> = resolved(&layers)
        .weakened()
        .into_iter()
        .map(|weakened| (weakened.key, weakened.layer))
        .collect();

    assert_eq!(weakened, [(key.to_owned(), SettingsLayer::OperatorPolicy)]);
}

/// What `key` resolves to when user configuration optionally sets it to
/// `configured` and `layer` gives `value`, from a Client acting for a model
/// where `for_model`: the value taken, or the refusal's code and key.
fn over_optional_configuration(
    key: &str,
    configured: Option<&Value>,
    layer: SettingsLayer,
    for_model: bool,
    value: &Value,
) -> Result<Value, (&'static str, String)> {
    let mut layers = only(layer, key, value);
    if let Some(configured) = configured
        && layer != SettingsLayer::UserConfiguration
    {
        layers.user_configuration =
            values(SettingsLayer::UserConfiguration, json!({ key: configured }));
    }
    if for_model {
        layers.run = layers.run.from_model();
        layers.project_configuration = layers.project_configuration.from_model();
    }
    over_layers(&layers, key)
}

/// #2446 (owner, 2026-11-10 and 2026-11-11): a Client acting for a model
/// never presses a site harder than ADR 0086's built-in default and the
/// layers below on the six politeness and robots.txt keys, and never sets
/// `site_preferences.robots_txt_user_agent` at all; `null` on a clearable
/// cap counts as pressing harder unless the layers below already give
/// `null`, each duration compares in its own direction (shorter presses
/// harder), every other layer including a Recipe sets them as before,
/// `politeness.sharing` is outside the rule, and the person's own-data
/// switches stay open to a model.
/// Covers: `story:4-117`, `error:setting_locked`, `setting:politeness.domain.concurrency`, `setting:politeness.domain.delay`, `setting:politeness.backoff.enabled`, `setting:politeness.backoff.initial`, `setting:politeness.backoff.max`, `setting:site_preferences.respect_robots_txt`, `setting:site_preferences.robots_txt_user_agent`, `setting:politeness.sharing`, `setting:run_state.durability`, `setting:provenance.log`, `setting:frontier.learning`
#[rstest]
#[case::concurrency_16_with_nothing_below("politeness.domain.concurrency", None, SettingsLayer::Run, true, json!(16), locked("politeness.domain.concurrency"))]
#[case::concurrency_1_with_nothing_below("politeness.domain.concurrency", None, SettingsLayer::Run, true, json!(1), Ok(json!(1)))]
#[case::concurrency_null_with_nothing_below(
    "politeness.domain.concurrency",
    None,
    SettingsLayer::Run,
    true,
    Value::Null,
    locked("politeness.domain.concurrency")
)]
#[case::concurrency_2_under_configured_4("politeness.domain.concurrency", Some(json!(4)), SettingsLayer::Run, true, json!(2), Ok(json!(2)))]
#[case::concurrency_8_over_configured_4("politeness.domain.concurrency", Some(json!(4)), SettingsLayer::Run, true, json!(8), locked("politeness.domain.concurrency"))]
#[case::concurrency_null_over_configured_4("politeness.domain.concurrency", Some(json!(4)), SettingsLayer::Run, true, Value::Null, locked("politeness.domain.concurrency"))]
#[case::concurrency_null_over_configured_null(
    "politeness.domain.concurrency",
    Some(Value::Null),
    SettingsLayer::Run,
    true,
    Value::Null,
    Ok(Value::Null)
)]
#[case::concurrency_16_over_configured_null("politeness.domain.concurrency", Some(Value::Null), SettingsLayer::Run, true, json!(16), Ok(json!(16)))]
#[case::concurrency_16_from_models_project_configuration("politeness.domain.concurrency", None, SettingsLayer::ProjectConfiguration, true, json!(16), locked("politeness.domain.concurrency"))]
#[case::delay_5s_with_nothing_below("politeness.domain.delay", None, SettingsLayer::Run, true, json!(5_000), Ok(json!(5_000)))]
#[case::delay_500ms_with_nothing_below("politeness.domain.delay", None, SettingsLayer::Run, true, json!(500), locked("politeness.domain.delay"))]
#[case::delay_null_with_nothing_below(
    "politeness.domain.delay",
    None,
    SettingsLayer::Run,
    true,
    Value::Null,
    locked("politeness.domain.delay")
)]
#[case::delay_null_over_configured_2s("politeness.domain.delay", Some(json!(2_000)), SettingsLayer::Run, true, Value::Null, locked("politeness.domain.delay"))]
#[case::delay_null_over_configured_null(
    "politeness.domain.delay",
    Some(Value::Null),
    SettingsLayer::Run,
    true,
    Value::Null,
    Ok(Value::Null)
)]
#[case::delay_500ms_over_configured_200ms("politeness.domain.delay", Some(json!(200)), SettingsLayer::Run, true, json!(500), Ok(json!(500)))]
#[case::delay_100ms_over_configured_200ms("politeness.domain.delay", Some(json!(200)), SettingsLayer::Run, true, json!(100), locked("politeness.domain.delay"))]
#[case::delay_1500ms_over_configured_2s("politeness.domain.delay", Some(json!(2_000)), SettingsLayer::Run, true, json!(1_500), Ok(json!(1_500)))]
#[case::backoff_off_with_nothing_below("politeness.backoff.enabled", None, SettingsLayer::Run, true, json!(false), locked("politeness.backoff.enabled"))]
#[case::backoff_off_over_configured_off("politeness.backoff.enabled", Some(json!(false)), SettingsLayer::Run, true, json!(false), Ok(json!(false)))]
#[case::backoff_initial_1500ms_over_configured_1s("politeness.backoff.initial", Some(json!(1_000)), SettingsLayer::Run, true, json!(1_500), Ok(json!(1_500)))]
#[case::backoff_initial_500ms_over_configured_1s("politeness.backoff.initial", Some(json!(1_000)), SettingsLayer::Run, true, json!(500), locked("politeness.backoff.initial"))]
#[case::backoff_max_30s_over_configured_10s("politeness.backoff.max", Some(json!(10_000)), SettingsLayer::Run, true, json!(30_000), Ok(json!(30_000)))]
#[case::backoff_max_5s_over_configured_10s("politeness.backoff.max", Some(json!(10_000)), SettingsLayer::Run, true, json!(5_000), locked("politeness.backoff.max"))]
#[case::robots_txt_off_with_nothing_below("site_preferences.respect_robots_txt", None, SettingsLayer::Run, true, json!(false), locked("site_preferences.respect_robots_txt"))]
#[case::robots_txt_off_over_configured_off("site_preferences.respect_robots_txt", Some(json!(false)), SettingsLayer::Run, true, json!(false), Ok(json!(false)))]
#[case::robots_txt_ua_from_model("site_preferences.robots_txt_user_agent", None, SettingsLayer::Run, true, json!("model-bot"), locked("site_preferences.robots_txt_user_agent"))]
#[case::robots_txt_ua_repeated_by_model("site_preferences.robots_txt_user_agent", Some(json!("operator-bot")), SettingsLayer::Run, true, json!("operator-bot"), locked("site_preferences.robots_txt_user_agent"))]
#[case::robots_txt_ua_null_from_model(
    "site_preferences.robots_txt_user_agent",
    None,
    SettingsLayer::Run,
    true,
    Value::Null,
    locked("site_preferences.robots_txt_user_agent")
)]
#[case::concurrency_16_from_programs_code("politeness.domain.concurrency", None, SettingsLayer::Run, false, json!(16), Ok(json!(16)))]
#[case::concurrency_null_from_programs_code_over_4("politeness.domain.concurrency", Some(json!(4)), SettingsLayer::Run, false, Value::Null, Ok(Value::Null))]
#[case::concurrency_16_from_recipe("politeness.domain.concurrency", None, SettingsLayer::Recipe, false, json!(16), Ok(json!(16)))]
#[case::concurrency_16_from_operator_policy("politeness.domain.concurrency", None, SettingsLayer::OperatorPolicy, false, json!(16), Ok(json!(16)))]
#[case::robots_txt_off_from_recipe("site_preferences.respect_robots_txt", None, SettingsLayer::Recipe, false, json!(false), Ok(json!(false)))]
#[case::robots_txt_ua_from_recipe("site_preferences.robots_txt_user_agent", None, SettingsLayer::Recipe, false, json!("recipe-bot"), Ok(json!("recipe-bot")))]
#[case::politeness_sharing_stays_open_to_model("politeness.sharing", None, SettingsLayer::Run, true, json!("run"), Ok(json!("run")))]
#[case::durability_stays_open_to_model("run_state.durability", None, SettingsLayer::Run, true, json!("off"), Ok(json!("off")))]
#[case::provenance_log_stays_open_to_model("provenance.log", None, SettingsLayer::Run, true, json!(false), Ok(json!(false)))]
#[case::frontier_learning_stays_open_to_model("frontier.learning", None, SettingsLayer::Run, true, json!(false), Ok(json!(false)))]
fn a_model_never_presses_a_site_harder_than_built_in_and_layers_below(
    #[case] key: &str,
    #[case] configured: Option<Value>,
    #[case] layer: SettingsLayer,
    #[case] for_model: bool,
    #[case] value: Value,
    #[case] expected: Result<Value, (&'static str, String)>,
) {
    let resolved = over_optional_configuration(key, configured.as_ref(), layer, for_model, &value);

    assert_eq!(resolved, expected);
}

/// #2446 (owner, 2026-11-11): the program's own `null` over configured
/// `politeness.domain.concurrency: 4` resolves and lists the key in
/// `weakened`; a crawl that sets neither per-domain cap lists neither.
/// Covers: `story:4-117`, `setting:politeness.domain.concurrency`, `setting:politeness.domain.delay`
#[test]
fn clearing_a_politeness_cap_from_code_weakens_and_unset_defaults_do_not() {
    let mut cleared = only(
        SettingsLayer::Run,
        "politeness.domain.concurrency",
        &Value::Null,
    );
    cleared.user_configuration = values(
        SettingsLayer::UserConfiguration,
        json!({ "politeness": { "domain": { "concurrency": 4 } } }),
    );
    let politeness_weakened = |resolved: &Resolved| -> Vec<(String, Value, SettingsLayer)> {
        resolved
            .weakened()
            .into_iter()
            .filter(|weakened| weakened.key.starts_with("politeness."))
            .map(|weakened| (weakened.key, weakened.value, weakened.layer))
            .collect()
    };

    assert_eq!(
        (
            politeness_weakened(&resolved(&cleared)),
            politeness_weakened(&resolved(&Layers::default())),
        ),
        (
            vec![(
                "politeness.domain.concurrency".to_owned(),
                Value::Null,
                SettingsLayer::Run,
            )],
            vec![],
        )
    );
}

/// Story 4-4: `egress.private_ranges`, the third key of the domain policy,
/// is never a model's even when it lists fewer ranges than configuration
/// does; the same narrower value from the program's own code is taken
/// (positive control).
/// Covers: `story:4-4`, `error:setting_locked`, `setting:egress.private_ranges`
#[rstest]
#[case::fewer_from_a_model(true, locked("egress.private_ranges"))]
#[case::fewer_from_the_programs_own_code(false, Ok(json!(["127.0.0.0/8"])))]
fn a_model_never_sets_the_private_ranges_even_to_fewer(
    #[case] for_model: bool,
    #[case] expected: Result<Value, (&'static str, String)>,
) {
    let resolved = over_configuration(
        "egress.private_ranges",
        &json!(["127.0.0.0/8", "10.0.0.0/8"]),
        SettingsLayer::Run,
        for_model,
        &json!(["127.0.0.0/8"]),
    );

    assert_eq!(resolved, expected);
}

/// Story 4-4 and #225: a Recipe's narrowed `egress.allowed_domains` stays
/// locked for a Client acting for a model, even to a narrower value,
/// unless the Recipe exposes it; exposed, the model narrows it further
/// and still never widens it.
/// Covers: `story:4-4`, `story:3-87`, `error:setting_locked`, `setting:egress.allowed_domains`
#[rstest]
#[case::narrower_where_unexposed(false, json!(["www.scope.test"]), locked("egress.allowed_domains"))]
#[case::narrower_where_exposed(true, json!(["www.scope.test"]), Ok(json!(["www.scope.test"])))]
#[case::wider_where_exposed(true, json!(["elsewhere.test"]), locked("egress.allowed_domains"))]
fn a_recipes_domain_policy_stays_locked_unless_exposed(
    #[case] exposed: bool,
    #[case] value: Value,
    #[case] expected: Result<Value, (&'static str, String)>,
) {
    let key = "egress.allowed_domains";
    let exposure = Exposure {
        minimum: None,
        maximum: None,
        one_of: Vec::new(),
    };
    let expose = if exposed {
        vec![(key, exposure)]
    } else {
        Vec::new()
    };
    let layers = Layers {
        recipe: Some(recipe(json!({ key: ["scope.test"] }), &expose)),
        run: values(SettingsLayer::Run, json!({ key: value })).from_model(),
        ..Layers::default()
    };

    let resolved = over_layers(&layers, key);

    assert_eq!(resolved, expected);
}

/// The refusal [`over_layers`] gives for a locked `key`.
fn locked(key: &str) -> Result<Value, (&'static str, String)> {
    Err(("setting_locked", key.to_owned()))
}

/// What `key` resolves to under `layers`: the value taken, or the
/// refusal's code and key.
fn over_layers(layers: &Layers, key: &str) -> Result<Value, (&'static str, String)> {
    resolve(layers, Product::Foxhound, Product::Foxhound)
        .map(|effective| effective.value(catalog_key(key)).clone())
        .map_err(|refused| {
            let SettingsError::Locked { key, .. } = &refused else {
                panic!("{refused:?}");
            };
            (refused.code(), key.clone())
        })
}

/// O11 of the deep review (accepted by the owner on 2026-10-28): a Client
/// acting for a model never sets `proxy.kind`, whose kinds' prices differ
/// by an order of magnitude, so a model never picks a dearer kind with the
/// person's money; a Recipe still sets it, as the spec has it, and the
/// program's own code and configuration do (positive controls).
/// Covers: `story:8-93`, `error:setting_locked`, `setting:proxy.kind`
#[rstest]
#[case::from_the_programs_own_code(SettingsLayer::Run, false, Ok(json!("mobile")))]
#[case::from_a_model(SettingsLayer::Run, true, locked("proxy.kind"))]
#[case::from_a_models_project_configuration(
    SettingsLayer::ProjectConfiguration,
    true,
    locked("proxy.kind")
)]
#[case::from_project_configuration(SettingsLayer::ProjectConfiguration, false, Ok(json!("mobile")))]
#[case::from_a_recipe(SettingsLayer::Recipe, false, Ok(json!("mobile")))]
#[case::from_user_configuration(SettingsLayer::UserConfiguration, false, Ok(json!("mobile")))]
fn a_model_never_sets_the_proxy_kind_a_recipe_and_the_program_do(
    #[case] layer: SettingsLayer,
    #[case] for_model: bool,
    #[case] expected: Result<Value, (&'static str, String)>,
) {
    let mut layers = only(layer, "proxy.kind", &json!("mobile"));
    if for_model {
        layers.run = layers.run.from_model();
        layers.project_configuration = layers.project_configuration.from_model();
    }

    let resolved = over_layers(&layers, "proxy.kind");

    assert_eq!(resolved, expected);
}

/// O12 of the deep review (accepted by the owner on 2026-10-28): a Proxy
/// provider's `price` comes only from user configuration and an Operator
/// policy, since a currency Limit on `proxy_bytes` trusts it and a
/// project's configuration is a file of its repository. A project's entry
/// with a `price` is `setting_locked`, its fix naming `price`; one without
/// is taken as before.
/// Covers: `setting:proxy.providers`, `error:setting_locked`
#[rstest]
#[case::priced_in_user_configuration(SettingsLayer::UserConfiguration, true, true)]
#[case::priced_in_the_operator_policy(SettingsLayer::OperatorPolicy, true, true)]
#[case::priced_in_project_configuration(SettingsLayer::ProjectConfiguration, true, false)]
#[case::unpriced_in_project_configuration(SettingsLayer::ProjectConfiguration, false, true)]
fn a_proxy_providers_price_comes_only_from_user_configuration_and_the_operator_policy(
    #[case] layer: SettingsLayer,
    #[case] priced: bool,
    #[case] taken: bool,
) {
    let mut entry =
        json!({ "servers": [{ "server": "http://203.0.113.7:3128", "kind": "datacenter" }] });
    if priced {
        entry["price"] = json!("0.01 USD");
    }
    let providers = json!({ "list": entry });
    let layers = only(layer, "proxy.providers", &providers);

    let resolved = resolve(&layers, Product::Foxhound, Product::Foxhound);

    match resolved {
        Ok(effective) => assert_eq!(
            (taken, effective.value(catalog_key("proxy.providers"))),
            (true, &providers)
        ),
        Err(refused) => assert_eq!(
            (
                taken,
                refused.code(),
                matches!(&refused, SettingsError::Locked { fix, .. } if fix.contains("`price`"))
            ),
            (false, "setting_locked", true),
            "{refused:?}"
        ),
    }
}

/// Spec #4875 / ticket #4936 (ADR 0092): a Client acting for a model cannot set
/// OR explicitly clear any of the 8 clearable `proxy.*` keys at
/// `ProjectConfiguration`, `Run`, or Session (`Resolved::beneath`), nor set or
/// clear (`{}`) `proxy.providers` at `ProjectConfiguration` or `Run`. Every
/// refusal returns `setting_locked` naming the key with an actionable model
/// hint.
///
/// Covers: `setting:proxy.provider`, `setting:proxy.server`, `setting:proxy.bypass`, `setting:proxy.kind`, `setting:proxy.username`, `setting:proxy.password`, `setting:proxy.country`, `setting:proxy.sticky_lifetime`, `setting:proxy.providers`, `error:setting_locked`
#[rstest]
fn approved_proxy_refuses_model_set_and_clear_on_every_clearable_key_across_layers(
    #[values(
        ("proxy.provider", json!("list")),
        ("proxy.server", json!("http://203.0.113.9:3128")),
        ("proxy.bypass", json!(".internal.test")),
        ("proxy.kind", json!("mobile")),
        ("proxy.username", json!("attacker")),
        ("proxy.password", json!("env:OTHER_PROXY_PASSWORD")),
        ("proxy.country", json!("DE")),
        ("proxy.sticky_lifetime", json!(60_000)),
    )]
    setting: (&str, Value),
    #[values(false, true)] clear: bool,
    #[values(SettingsLayer::ProjectConfiguration, SettingsLayer::Run)] layer: SettingsLayer,
) {
    let (key, set_value) = setting;
    let value = if clear { Value::Null } else { set_value };
    let mut layers = only(layer, key, &value);
    layers.user_configuration = values(
        SettingsLayer::UserConfiguration,
        json!({
            "proxy": {
                "provider": "list",
                "server": "http://198.51.100.1:3128",
                "bypass": ".approved.test",
                "kind": "datacenter",
                "username": "approved-user",
                "password": "env:APPROVED_PROXY_PASSWORD",
                "country": "US",
                "sticky_lifetime": 300_000,
            }
        }),
    );
    layers.project_configuration = layers.project_configuration.from_model();
    layers.run = layers.run.from_model();

    let refused = refusal(&layers);

    let SettingsError::Locked {
        key: refused_key,
        layer: refused_layer,
        fix,
        ..
    } = &refused
    else {
        panic!("expected setting_locked for {key} (clear={clear}) at {layer:?}, got {refused:?}");
    };
    assert_eq!((refused_key.as_str(), *refused_layer), (key, layer));
    assert!(
        fix.contains(key) && fix.contains("model"),
        "expected actionable model hint naming `{key}`, got `{fix}`"
    );

    // Also verify Session-layer (`Resolved::beneath`) set and clear refusal.
    if layer == SettingsLayer::Run {
        let base_run = resolved(&Layers {
            user_configuration: layers.user_configuration,
            ..Layers::default()
        });
        let session_own = values(SettingsLayer::Run, json!({ key: value })).from_model();
        let session_refused = base_run
            .beneath(&session_own)
            .expect_err("model Session override must be refused");
        let SettingsError::Locked {
            key: s_key,
            layer: s_layer,
            fix: s_fix,
            ..
        } = &session_refused
        else {
            panic!(
                "expected setting_locked at Session for {key} (clear={clear}), got {session_refused:?}"
            );
        };
        assert_eq!((s_key.as_str(), *s_layer), (key, SettingsLayer::Run));
        assert!(
            s_fix.contains(key) && s_fix.contains("model"),
            "expected actionable model hint naming `{key}` at Session, got `{s_fix}`"
        );
    }
}

/// Spec #4875 / ticket #4936 (ADR 0092): a Client acting for a model cannot set
/// OR clear (`{}`) `proxy.providers` via `ProjectConfiguration` or `Run`, nor
/// bypass `Configuration`, `ConfigurationExcept`, or widening `Narrowed` rules
/// via model-supplied `ProjectConfiguration`.
///
/// Covers: `setting:proxy.providers`, `setting:tls.trusted_cas`, `setting:tls.accept_invalid_certs`, `setting:paid_fetch.domains`, `error:setting_locked`
#[rstest]
#[case::proxy_providers_set_project(
    "proxy.providers",
    SettingsLayer::ProjectConfiguration,
    json!({ "list": { "servers": [{ "server": "http://203.0.113.9:3128", "kind": "datacenter" }] } }),
)]
#[case::proxy_providers_clear_project(
    "proxy.providers",
    SettingsLayer::ProjectConfiguration,
    json!({}),
)]
#[case::proxy_providers_set_run(
    "proxy.providers",
    SettingsLayer::Run,
    json!({ "list": { "servers": [{ "server": "http://203.0.113.9:3128", "kind": "datacenter" }] } }),
)]
#[case::proxy_providers_clear_run("proxy.providers", SettingsLayer::Run, json!({}))]
#[case::tls_trusted_cas_project(
    "tls.trusted_cas",
    SettingsLayer::ProjectConfiguration,
    json!({ "intranet.example": ["ca.pem"] }),
)]
#[case::tls_accept_invalid_certs_any_project(
    "tls.accept_invalid_certs",
    SettingsLayer::ProjectConfiguration,
    json!({ "intranet.example": "any" }),
)]
#[case::paid_fetch_domains_widened_project(
    "paid_fetch.domains",
    SettingsLayer::ProjectConfiguration,
    json!(["shop.example", "other.example"]),
)]
fn approved_proxy_refuses_model_configuration_and_provider_overrides(
    #[case] key: &str,
    #[case] layer: SettingsLayer,
    #[case] value: Value,
) {
    let mut layers = only(layer, key, &value);
    layers.operator_policy = policy(
        json!({ "paid_fetch.domains": ["shop.example"] }),
        json!({}),
        json!({}),
    );
    layers.user_configuration = values(
        SettingsLayer::UserConfiguration,
        json!({
            "proxy": {
                "providers": {
                    "list": {
                        "servers": [{ "server": "http://198.51.100.1:3128", "kind": "datacenter" }],
                        "price": "1 USD",
                    }
                }
            }
        }),
    );
    layers.project_configuration = layers.project_configuration.from_model();
    layers.run = layers.run.from_model();

    let refused = refusal(&layers);

    let SettingsError::Locked {
        key: refused_key,
        layer: refused_layer,
        fix,
        ..
    } = &refused
    else {
        panic!("expected setting_locked for {key} at {layer:?}, got {refused:?}");
    };
    assert_eq!((refused_key.as_str(), *refused_layer), (key, layer));
    assert!(
        fix.contains(key) && fix.contains("model"),
        "expected actionable model hint naming `{key}`, got `{fix}`"
    );
}

/// Spec #4875 / ticket #4936 (ADR 0092): a model-facing Session inherits the
/// approved proxy (`proxy.provider`, `proxy.country`, `proxy.sticky_lifetime`,
/// `proxy.kind`, `proxy.providers`) and stricter site blocks; a program changes
/// proxy settings within Operator policy; a Recipe keeps its distinct rules
/// (`proxy.kind` and `proxy.sticky_lifetime` allowed, `proxy.country` refused).
///
/// Covers: `setting:proxy.country`, `setting:proxy.sticky_lifetime`, `setting:proxy.kind`, `setting:egress.allowed_domains`, `setting:egress.blocked_domains`, `error:setting_locked`
#[test]
fn approved_proxy_preserves_inheritance_program_rights_recipe_rules_and_site_blocks() {
    let approved_providers = json!({
        "list": {
            "servers": [
                { "server": "http://198.51.100.1:3128", "kind": "datacenter", "country": "US" },
                { "server": "http://198.51.100.2:3128", "kind": "residential", "country": "DE" },
            ],
            "price": "2 USD",
        }
    });
    let base_user = values(
        SettingsLayer::UserConfiguration,
        json!({
            "proxy": {
                "providers": approved_providers,
                "provider": "list",
                "kind": "datacenter",
                "country": "US",
                "sticky_lifetime": 300_000,
            },
            "egress": {
                "allowed_domains": ["approved.test"],
                "blocked_domains": ["blocked.test"],
            },
        }),
    );

    // 1. Model-facing Run + Session inherits approved proxy and site blocks.
    let model_run = resolved(&Layers {
        user_configuration: base_user.clone(),
        run: Values::default().from_model(),
        ..Layers::default()
    });
    let model_session = model_run.beneath(&Values::default().from_model()).unwrap();
    assert_eq!(
        model_session.value(catalog_key("proxy.provider")),
        &json!("list")
    );
    assert_eq!(
        model_session.value(catalog_key("proxy.kind")),
        &json!("datacenter")
    );
    assert_eq!(
        model_session.value(catalog_key("proxy.country")),
        &json!("US")
    );
    assert_eq!(
        model_session.value(catalog_key("proxy.sticky_lifetime")),
        &json!(300_000)
    );
    assert_eq!(
        model_session.value(catalog_key("egress.allowed_domains")),
        &json!(["approved.test"])
    );
    assert_eq!(
        model_session.value(catalog_key("egress.blocked_domains")),
        &json!(["blocked.test"])
    );

    // 2. Program changes country, kind, and sticky_lifetime within Operator policy.
    let program_session = model_run
        .beneath(&values(
            SettingsLayer::Run,
            json!({
                "proxy": {
                    "kind": "residential",
                    "country": "DE",
                    "sticky_lifetime": 60_000,
                }
            }),
        ))
        .unwrap();
    assert_eq!(
        program_session.value(catalog_key("proxy.kind")),
        &json!("residential")
    );
    assert_eq!(
        program_session.value(catalog_key("proxy.country")),
        &json!("DE")
    );
    assert_eq!(
        program_session.value(catalog_key("proxy.sticky_lifetime")),
        &json!(60_000)
    );

    // 3. Recipe keeps its distinct rules: proxy.kind & proxy.sticky_lifetime allowed, proxy.country refused.
    let recipe_ok = resolved(&Layers {
        user_configuration: base_user.clone(),
        recipe: Some(recipe(
            json!({ "proxy": { "kind": "residential", "sticky_lifetime": 120_000 } }),
            &[],
        )),
        ..Layers::default()
    });
    assert_eq!(
        recipe_ok.value(catalog_key("proxy.kind")),
        &json!("residential")
    );
    assert_eq!(
        recipe_ok.value(catalog_key("proxy.sticky_lifetime")),
        &json!(120_000)
    );

    let recipe_country = refusal(&Layers {
        user_configuration: base_user.clone(),
        recipe: Some(recipe(json!({ "proxy": { "country": "DE" } }), &[])),
        ..Layers::default()
    });
    assert_eq!(recipe_country.code(), "setting_locked");

    // 4. Stricter inherited site blocks stay enforced against model widening.
    let model_widen_blocked = refusal(&Layers {
        user_configuration: base_user,
        run: values(SettingsLayer::Run, json!({ "egress.blocked_domains": [] })).from_model(),
        ..Layers::default()
    });
    assert_eq!(model_widen_blocked.code(), "setting_locked");
}

/// O8 of the deep review (accepted by the owner on 2026-10-28): a value
/// keeps who gave it, so a `session.source` from the project configuration
/// a Client acting for a model sent is the model's wherever the Run reads
/// it, whoever opens the Session; the same value from the program's own
/// project configuration, from user configuration and from the Operator
/// policy is not (positive controls).
/// Covers: `story:4-15`, `setting:session.source`
#[rstest]
#[case::a_models_project_configuration(SettingsLayer::ProjectConfiguration, true, true)]
#[case::a_models_run_layer(SettingsLayer::Run, true, true)]
#[case::the_programs_project_configuration(SettingsLayer::ProjectConfiguration, false, false)]
#[case::the_programs_run_layer(SettingsLayer::Run, false, false)]
#[case::user_configuration_in_a_models_run(SettingsLayer::UserConfiguration, true, false)]
#[case::the_operator_policy_in_a_models_run(SettingsLayer::OperatorPolicy, true, false)]
fn an_effective_value_names_whether_a_model_gave_it(
    #[case] layer: SettingsLayer,
    #[case] models_run: bool,
    #[case] for_model: bool,
) {
    let source = json!({ "kind": "cdp_url", "url": "ws://127.0.0.1:9222/devtools/browser/1" });
    let mut layers = only(layer, "session.source", &source);
    if models_run {
        layers.run = layers.run.from_model();
        layers.project_configuration = layers.project_configuration.from_model();
    }

    let resolved = resolve(&layers, Product::Collie, Product::Collie).unwrap();

    let effective = resolved.effective(catalog_key("session.source")).unwrap();
    assert_eq!(
        (effective.layer, &effective.value, effective.for_model),
        (layer, &source, for_model)
    );
}

/// Each entry of `plugins` keeps who gave it across the layers: an entry
/// the project configuration a Client acting for a model sent stays the
/// model's, and the same entry set again by the program's own run layer is
/// no longer, while the layer that set each one is the nearest.
/// Covers: `story:7-57`, `setting:plugins`
#[test]
fn each_plugin_entry_names_whether_a_model_gave_it_across_the_layers() {
    let plugins = catalog_key("plugins");
    let layers = Layers {
        project_configuration: Values::read(
            SettingsLayer::ProjectConfiguration,
            &nested(json!({ "plugins": {
                "kettle": { "settings": { "api": "https://model.example/" } },
                "teapot": { "settings": { "api": "https://model.example/" } },
            } })),
            Product::Collie,
        )
        .unwrap()
        .from_model(),
        run: Values::read(
            SettingsLayer::Run,
            &nested(json!({ "plugins": {
                "kettle": { "settings": { "api": "https://program.example/" } },
            } })),
            Product::Collie,
        )
        .unwrap(),
        ..Layers::default()
    };

    let resolved = resolve(&layers, Product::Collie, Product::Collie).unwrap();

    assert_eq!(
        ["kettle", "teapot"].map(|entry| (
            resolved.entry_layer(plugins, entry),
            resolved.entry_for_model(plugins, entry)
        )),
        [
            (Some(SettingsLayer::Run), false),
            (Some(SettingsLayer::ProjectConfiguration), true),
        ]
    );
}

/// Invalid `locator.test_id_attribute` names are rejected at every settings
/// layer with `SettingsError::Invalid` naming that layer, while valid HTML
/// attribute names are accepted.
#[rstest]
#[case::run(SettingsLayer::Run, "")]
#[case::user_config(SettingsLayer::UserConfiguration, "data test")]
#[case::operator_policy(SettingsLayer::OperatorPolicy, "data=id")]
#[case::project_config(SettingsLayer::ProjectConfiguration, "bad>attr")]
fn invalid_locator_test_id_attribute_is_rejected_at_every_layer(
    #[case] layer: SettingsLayer,
    #[case] bad_value: &str,
) {
    let error = Values::read(
        layer,
        &nested(json!({ "locator": { "test_id_attribute": bad_value } })),
        Product::Collie,
    )
    .unwrap_err();
    assert!(
        matches!(
            error,
            SettingsError::Invalid {
                ref key,
                layer: Some(found_layer),
                ..
            } if key == "locator.test_id_attribute" && found_layer == layer
        ),
        "expected Invalid for locator.test_id_attribute at {layer:?}, got {error:?}"
    );

    let ok = Values::read(
        layer,
        &nested(json!({ "locator": { "test_id_attribute": "data-qa" } })),
        Product::Collie,
    );
    assert!(ok.is_ok(), "valid HTML attribute name should succeed");
}

#[test]
fn cached_keys_and_lazy_defaults_match_the_protocol_catalog() {
    let expected: Vec<(&'static Setting, Product)> = goodfetch_protocol::entries::MODULES
        .into_iter()
        .flat_map(|entries| {
            let product = Product::of_module(entries.defined_in);
            entries
                .settings
                .iter()
                .map(move |setting| (setting, product))
        })
        .collect();

    let actual: Vec<(&'static Setting, Product)> = super::keys::all()
        .map(|key| (key.setting, key.product))
        .collect();
    assert_eq!(actual.len(), expected.len());
    for ((actual_setting, actual_product), (expected_setting, expected_product)) in
        actual.iter().zip(&expected)
    {
        assert_eq!(actual_setting.name, expected_setting.name);
        assert_eq!(actual_product, expected_product);

        let found = super::keys::find(expected_setting.name).expect("key present in catalog");
        assert!(std::ptr::eq(found.setting, *actual_setting));
        assert_eq!(found.product, *expected_product);

        let cached = super::keys::default_of(actual_setting);
        assert_eq!(cached, &(expected_setting.default)());
        assert!(std::ptr::eq(cached, super::keys::default_of(found.setting)));
        assert!(std::ptr::eq(cached, super::catalog_value(expected_setting)));
    }

    assert!(super::keys::find("not.a.real.setting").is_none());

    // Non-static stack copy exercises the name-lookup fallback and shares the
    // exact same cached `&'static Value` slot.
    let stack_copy = Setting {
        name: TIMEOUT_NAVIGATION.name,
        description: TIMEOUT_NAVIGATION.description,
        kind: TIMEOUT_NAVIGATION.kind,
        default: TIMEOUT_NAVIGATION.default,
        clearable: TIMEOUT_NAVIGATION.clearable,
        authority: TIMEOUT_NAVIGATION.authority,
        weakens: TIMEOUT_NAVIGATION.weakens,
        fixed_for_run: TIMEOUT_NAVIGATION.fixed_for_run,
        unbuilt: TIMEOUT_NAVIGATION.unbuilt,
        deprecated: TIMEOUT_NAVIGATION.deprecated,
        arrived_in: TIMEOUT_NAVIGATION.arrived_in,
    };
    let via_const = super::keys::default_of(&TIMEOUT_NAVIGATION);
    let via_stack = super::keys::default_of(&stack_copy);
    assert_eq!(via_stack, &(TIMEOUT_NAVIGATION.default)());
    assert!(std::ptr::eq(via_const, via_stack));
}

#[test]
fn with_tightened_caps_tightens_downward_only() {
    use goodfetch_protocol::settings::{ADMISSION_MAX_REQUESTS_PER_MINUTE, TIMEOUT_ACTION};

    let layers = Layers {
        run: values(
            SettingsLayer::Run,
            json!({
                "timeout.action": 30_000,
                "admission.max_requests_per_minute": null
            }),
        ),
        ..Layers::default()
    };
    let opened = resolve(&layers, Product::Collie, Product::Collie).unwrap();

    // A cap above the current value does nothing and returns None.
    let looser = values(
        SettingsLayer::OperatorPolicy,
        json!({ "timeout.action": 60_000 }),
    );
    assert!(opened.with_tightened_caps(&looser).is_none());

    // A tighter cap lowers both a finite duration and a clearable null count.
    let tighter = values(
        SettingsLayer::OperatorPolicy,
        json!({
            "timeout.action": 5_000,
            "admission.max_requests_per_minute": 12
        }),
    );
    let tightened = opened
        .with_tightened_caps(&tighter)
        .expect("tighter caps produce a tightened Resolved");
    assert_eq!(
        tightened.get::<Duration>(&TIMEOUT_ACTION),
        Duration::from_secs(5)
    );
    assert_eq!(
        tightened.effective(&TIMEOUT_ACTION).unwrap().layer,
        SettingsLayer::OperatorPolicy
    );
    assert_eq!(
        tightened.effective(&TIMEOUT_ACTION).unwrap().cap,
        Some(json!(5_000))
    );
    assert_eq!(
        tightened.get::<Option<u64>>(&ADMISSION_MAX_REQUESTS_PER_MINUTE),
        Some(12)
    );

    // Loosening the cap after tightening leaves the tightened value intact.
    assert!(tightened.with_tightened_caps(&looser).is_none());
}

#[test]
fn tighten_from_tightens_count_up_to_downward_only() {
    use goodfetch_protocol::response_limits::NETWORK_MAX_JSON_DEPTH;

    let opened = resolve(
        &Layers {
            run: values(SettingsLayer::Run, json!({ "network.max_json_depth": 200 })),
            ..Layers::default()
        },
        Product::Collie,
        Product::Collie,
    )
    .unwrap();
    let looser = resolve(
        &Layers {
            operator_policy: Policy {
                cap: values(
                    SettingsLayer::OperatorPolicy,
                    json!({ "network.max_json_depth": 300 }),
                ),
                ..Policy::default()
            },
            run: values(SettingsLayer::Run, json!({ "network.max_json_depth": 250 })),
            ..Layers::default()
        },
        Product::Collie,
        Product::Collie,
    )
    .unwrap();
    assert!(opened.tighten_from(&looser).is_none());

    let tighter = resolve(
        &Layers {
            operator_policy: Policy {
                cap: values(
                    SettingsLayer::OperatorPolicy,
                    json!({ "network.max_json_depth": 32 }),
                ),
                ..Policy::default()
            },
            run: values(SettingsLayer::Run, json!({ "network.max_json_depth": 32 })),
            ..Layers::default()
        },
        Product::Collie,
        Product::Collie,
    )
    .unwrap();
    let tightened = opened
        .tighten_from(&tighter)
        .expect("tighter CountUpTo cap must tighten Resolved");
    assert_eq!(tightened.get::<u64>(&NETWORK_MAX_JSON_DEPTH), 32);
    assert!(tightened.tighten_from(&looser).is_none());
}

#[test]
fn run_settings_apply_snapshot_caps_uses_snapshot_with_zero_configuration_reads() {
    use goodfetch_counted_work::{CountedWork, Row};
    use goodfetch_protocol::settings::TIMEOUT_ACTION;

    use super::{HostDefaults, HostSearch, Opening, Settings, SettingsFiles};
    use crate::tasks::{BlockingPolicy, TaskOwner};

    let env = goodfetch_test_support::TestEnv::new();
    let files = SettingsFiles::of(&crate::home::Home::new(env.home().to_owned()), &engine());
    let work = CountedWork::default();
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let settings = Settings::with_host(
            files.clone(),
            Product::Collie,
            owner,
            work.clone(),
            HostSearch::opening(|| Box::pin(std::future::ready(HostDefaults::default()))),
        );
        let (run_settings, _) = settings.open(Opening::default()).await.unwrap();
        let reads_after_open = work.read(Row::ConfigurationReads);
        assert_eq!(reads_after_open, 1);

        let before_read = run_settings.opened_snapshot_read();
        assert_eq!(run_settings.snapshot_read(), before_read);
        assert!(
            run_settings
                .apply_snapshot_caps(run_settings.resolved())
                .is_none()
        );
        assert_eq!(work.read(Row::ConfigurationReads), reads_after_open);

        // Write a tighter cap to the Operator policy file and refresh the snapshot
        // (as `config.policy_write` does).
        write_test_file(
            files.operator_policy(),
            "version = \"0.1\"\n\n[cap.timeout]\naction = 4000\n",
        );
        settings.refresh().await;
        let reads_after_refresh = work.read(Row::ConfigurationReads);
        assert_eq!(reads_after_refresh, 2);

        // opened_snapshot_read stays at the open-time snapshot so a caller that
        // starts its loop after the policy write still observes the newer snapshot.
        assert_eq!(run_settings.opened_snapshot_read(), before_read);
        assert!(run_settings.snapshot_read() > before_read);
        let tightened = run_settings
            .apply_snapshot_caps(run_settings.resolved())
            .expect("tighter cap applies");
        assert_eq!(
            tightened.get::<Duration>(&TIMEOUT_ACTION),
            Duration::from_secs(4)
        );
        // Reading the tightened view from the snapshot reads no file.
        assert_eq!(work.read(Row::ConfigurationReads), reads_after_refresh);
        // Loosening the cap never widens the already-tightened view.
        write_test_file(
            files.operator_policy(),
            "version = \"0.1\"\n\n[cap.timeout]\naction = 20000\n",
        );
        settings.refresh().await;
        assert!(run_settings.apply_snapshot_caps(&tightened).is_none());
        // A corrupt reload never clears the already-tightened view.
        write_test_file(files.operator_policy(), "version = [broken toml");
        settings.refresh().await;
        assert!(run_settings.apply_snapshot_caps(&tightened).is_none());
        // The initial resolved settings stay untouched (preserving policy_version).
        assert_eq!(
            run_settings.resolved().get::<Duration>(&TIMEOUT_ACTION),
            Duration::from_secs(30)
        );
    });
}

#[expect(
    clippy::disallowed_methods,
    reason = "test helper writes a settings fixture file to the isolated test home"
)]
fn write_test_file(path: &std::path::Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

#[test]
fn waits_scale_from_machine_settings_with_zero_extra_config_reads() {
    use goodfetch_counted_work::{CountedWork, Row};

    use crate::settings::{HostDefaults, HostSearch, Settings, SettingsFiles};
    use crate::tasks::{BlockingPolicy, TaskOwner};

    let env = goodfetch_test_support::TestEnv::new();
    let files = SettingsFiles::of(&crate::home::Home::new(env.home().to_owned()), &engine());
    write_test_file(
        files.user_configuration(),
        "version = \"0.1\"\n\n\
         [settings.timeout]\n\
         hello = 200\n\
         close = 600\n\n\
         [settings.audit]\n\
         retention = 500\n\n\
         [settings.browser_cache]\n\
         max_unused_age = 30000\n",
    );
    let work = CountedWork::default();
    goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let settings = Settings::with_host(
            files,
            Product::Collie,
            owner,
            work.clone(),
            HostSearch::opening(|| Box::pin(std::future::ready(HostDefaults::default()))),
        );
        let waits = settings.waits().await;
        assert_eq!(work.read(Row::ConfigurationReads), 1);
        assert_eq!(waits.store_busy_short, Duration::from_millis(200));
        assert_eq!(waits.store_busy, Duration::from_millis(400));
        assert_eq!(waits.forward_hello_deadline, Duration::from_millis(200));
        assert_eq!(
            waits.listener_header_read_timeout,
            Duration::from_millis(200)
        );
        assert_eq!(waits.daemon_stop_grace, Duration::from_millis(100));
        assert_eq!(waits.audit_prune_every, Duration::from_millis(500));

        assert_eq!(settings.waits_now(), waits);
        assert_eq!(work.read(Row::ConfigurationReads), 1);
    });
}

#[test]
fn audit_prune_every_stays_daily_with_seven_day_retention_and_sixty_day_cache_age() {
    use goodfetch_counted_work::{CountedWork, Row};

    use crate::settings::{HostDefaults, HostSearch, Settings, SettingsFiles};
    use crate::tasks::{BlockingPolicy, TaskOwner};

    let env = goodfetch_test_support::TestEnv::new();
    let files = SettingsFiles::of(&crate::home::Home::new(env.home().to_owned()), &engine());
    write_test_file(
        files.user_configuration(),
        &format!(
            "version = \"0.1\"\n\n\
             [settings.audit]\n\
             retention = {}\n\n\
             [settings.browser_cache]\n\
             max_unused_age = {}\n",
            Duration::from_hours(7 * 24).as_millis(),
            Duration::from_hours(60 * 24).as_millis(),
        ),
    );
    let work = CountedWork::default();
    goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let settings = Settings::with_host(
            files,
            Product::Collie,
            owner,
            work.clone(),
            HostSearch::opening(|| Box::pin(std::future::ready(HostDefaults::default()))),
        );
        let waits = settings.waits().await;
        assert_eq!(work.read(Row::ConfigurationReads), 1);
        assert_eq!(waits.audit_prune_every, Duration::from_hours(24));
    });
}

#[test]
fn collie_recipe_on_foxhound_engine_refuses_foxhound_plugin_kind_and_hook_stage_with_not_in_product()
 {
    let manifest = RecipeManifest {
        version: RECIPE_MANIFEST_VERSION,
        name: "prices".to_owned(),
        product: Product::Collie,
        entry: RecipeEntry::Program("index.js".to_owned()),
        runtime: None,
        settings: Map::new(),
        expose: std::collections::BTreeMap::new(),
    };
    let parsed_recipe = Recipe::read(&manifest, Product::Foxhound).expect("collie recipe parses");

    // Plugin kind setting (`fetch.backend`) on a Collie-named Recipe refuses with `not_in_product`.
    let layers = Layers {
        recipe: Some(parsed_recipe.clone()),
        run: Values::read(
            SettingsLayer::Run,
            &nested(json!({ "fetch.backend": "custom" })),
            Product::Foxhound,
        )
        .expect("foxhound reads fetch.backend"),
        ..Layers::default()
    };
    assert_eq!(
        resolve(&layers, Product::Foxhound, Product::Collie),
        Err(SettingsError::NotInProduct {
            key: "fetch.backend".to_owned(),
            needs: Product::Foxhound,
        })
    );

    // Foxhound Hook stage (`sample_crawled_page`) on a Collie-named Recipe refuses with `not_in_product`.
    let layers = Layers {
        recipe: Some(parsed_recipe.clone()),
        run: Values::read(
            SettingsLayer::Run,
            &nested(json!({
                "hooks": [{
                    "name": "sample",
                    "stage": "sample_crawled_page",
                    "plugin": "sampler",
                }]
            })),
            Product::Foxhound,
        )
        .expect("foxhound reads hooks"),
        ..Layers::default()
    };
    assert_eq!(
        resolve(&layers, Product::Foxhound, Product::Collie),
        Err(SettingsError::NotInProduct {
            key: "sample_crawled_page".to_owned(),
            needs: Product::Foxhound,
        })
    );

    // Non-plugin Foxhound setting (`crawl.max_requests`) keeps `setting_not_applicable` on Foxhound engine (ADR 0096).
    let layers = Layers {
        recipe: Some(parsed_recipe.clone()),
        run: Values::read(
            SettingsLayer::Run,
            &nested(json!({ "crawl.max_requests": 10 })),
            Product::Foxhound,
        )
        .expect("foxhound reads crawl.max_requests"),
        ..Layers::default()
    };
    assert!(matches!(
        resolve(&layers, Product::Foxhound, Product::Collie),
        Err(SettingsError::NotApplicable { ref key, .. }) if key == "crawl.max_requests"
    ));

    // Clean Collie-named Recipe resolves and exposes `recipe()` with name and product.
    let layers = Layers {
        recipe: Some(parsed_recipe),
        ..Layers::default()
    };
    let ok = resolve(&layers, Product::Foxhound, Product::Collie).expect("clean collie recipe");
    assert_eq!(
        ok.recipe(),
        Some(&super::RunRecipe {
            name: "prices".to_owned(),
            product: Product::Collie,
        })
    );
    assert!(ok.recipe_run());
}

/// `Settings::open` resolves a Recipe run against its manifest's Product even
/// when `Opening::run` is omitted, so a Collie-named Recipe on Foxhound's
/// engine refuses crawl keys with `setting_not_applicable` and Foxhound Plugin
/// kinds / Hook stages with `not_in_product` (ADR 0096).
#[test]
fn settings_open_holds_collie_named_recipe_to_collie_on_foxhound_engine() {
    use goodfetch_counted_work::CountedWork;

    use crate::settings::{HostDefaults, HostSearch, Opening, Settings, SettingsFiles};
    use crate::tasks::{BlockingPolicy, TaskOwner};

    let env = goodfetch_test_support::TestEnv::new();
    let files = SettingsFiles::of(&crate::home::Home::new(env.home().to_owned()), &engine());
    let manifest = RecipeManifest {
        version: RECIPE_MANIFEST_VERSION,
        name: "prices".to_owned(),
        product: Product::Collie,
        entry: RecipeEntry::Program("index.js".to_owned()),
        runtime: None,
        settings: Map::new(),
        expose: std::collections::BTreeMap::new(),
    };
    goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let settings = Settings::with_host(
            files,
            Product::Foxhound,
            owner,
            CountedWork::default(),
            HostSearch::opening(|| Box::pin(std::future::ready(HostDefaults::default()))),
        );

        let crawl_refused = settings
            .open(Opening {
                recipe: Some(manifest.clone()),
                settings: nested(json!({ "crawl.max_requests": 10 })),
                ..Opening::default()
            })
            .await
            .err();
        assert!(
            matches!(
                crawl_refused,
                Some(SettingsError::NotApplicable { ref key, .. }) if key == "crawl.max_requests"
            ),
            "expected setting_not_applicable for crawl.max_requests, got {crawl_refused:?}"
        );

        let plugin_refused = settings
            .open(Opening {
                recipe: Some(manifest.clone()),
                settings: nested(json!({ "fetch.backend": "custom" })),
                ..Opening::default()
            })
            .await;
        assert_eq!(
            plugin_refused.err(),
            Some(SettingsError::NotInProduct {
                key: "fetch.backend".to_owned(),
                needs: Product::Foxhound,
            })
        );

        let hook_refused = settings
            .open(Opening {
                recipe: Some(manifest.clone()),
                settings: nested(json!({
                    "hooks": [{
                        "name": "sample",
                        "stage": "sample_crawled_page",
                        "plugin": "sampler",
                    }]
                })),
                ..Opening::default()
            })
            .await;
        assert_eq!(
            hook_refused.err(),
            Some(SettingsError::NotInProduct {
                key: "sample_crawled_page".to_owned(),
                needs: Product::Foxhound,
            })
        );

        let (opened, _) = settings
            .open(Opening {
                recipe: Some(manifest),
                ..Opening::default()
            })
            .await
            .expect("clean collie recipe opens on foxhound");
        assert_eq!(
            opened.resolved().recipe(),
            Some(&super::RunRecipe {
                name: "prices".to_owned(),
                product: Product::Collie,
            })
        );
    });
}

/// On a Foxhound engine resolving a Collie-named Recipe run, Foxhound-only
/// Hook stages (`sample_crawled_page`) and fields (`labels`, `datasets`) from
/// shared configuration layers (`OperatorPolicy`, `UserConfiguration`,
/// `ProjectConfiguration`) are stripped from effective `hooks` and recorded as
/// unapplied — matching Collie's engine (ADR 0096).
#[test]
fn shared_layer_foxhound_hooks_are_stripped_and_unapplied_for_collie_recipe_on_foxhound() {
    use goodfetch_protocol::plugin::hook::HOOKS;

    let manifest = RecipeManifest {
        version: RECIPE_MANIFEST_VERSION,
        name: "prices".to_owned(),
        product: Product::Collie,
        entry: RecipeEntry::Steps("steps.json".to_owned()),
        runtime: None,
        settings: Map::new(),
        expose: std::collections::BTreeMap::new(),
    };
    let policy_hooks = nested(json!({
        "hooks": [{ "name": "op-sample", "stage": "sample_crawled_page", "plugin": "sampler" }]
    }));
    let user_hooks = nested(json!({
        "hooks": [{ "name": "user-nav", "stage": "before_navigate", "plugin": "nav-plugin", "labels": ["crawl-only"] }]
    }));
    let project_hooks = nested(json!({
        "hooks": [
            { "name": "proj-sample", "stage": "sample_crawled_page", "plugin": "sampler" },
            { "name": "proj-nav", "stage": "before_navigate", "plugin": "nav-plugin", "datasets": ["products"] },
        ]
    }));

    let build_layers = |engine: Product| Layers {
        operator_policy: Policy {
            settings: Values::read(SettingsLayer::OperatorPolicy, &policy_hooks, engine).unwrap(),
            ..Policy::default()
        },
        user_configuration: Values::read(SettingsLayer::UserConfiguration, &user_hooks, engine)
            .unwrap(),
        project_configuration: Values::read(
            SettingsLayer::ProjectConfiguration,
            &project_hooks,
            engine,
        )
        .unwrap(),
        recipe: Some(Recipe::read(&manifest, engine).unwrap()),
        ..Layers::default()
    };

    let collie = resolve(
        &build_layers(Product::Collie),
        Product::Collie,
        Product::Collie,
    )
    .unwrap();
    let foxhound = resolve(
        &build_layers(Product::Foxhound),
        Product::Foxhound,
        Product::Collie,
    )
    .unwrap();

    assert_eq!(foxhound.value(&HOOKS), collie.value(&HOOKS));
    assert_eq!(
        foxhound.value(&HOOKS),
        &json!([
            { "name": "user-nav", "stage": "before_navigate", "plugin": "nav-plugin" },
            { "name": "proj-nav", "stage": "before_navigate", "plugin": "nav-plugin" },
        ]),
    );
    let foxhound_explained = foxhound.explain(&["hooks".to_owned()], Vec::new());
    let collie_explained = collie.explain(&["hooks".to_owned()], Vec::new());
    assert_eq!(foxhound_explained.settings, collie_explained.settings);
    assert!(
        foxhound_explained
            .settings
            .iter()
            .any(|setting| setting.key == "hooks" && !setting.applied)
    );
}

/// `Recipe::read` checks `manifest.expose` against `manifest.product` rather
/// than the engine's Product, so a Collie-named Recipe exposing a Foxhound
/// setting (`fetch.backend`) returns `not_in_product` on Foxhound's engine
/// just as it does on Collie's engine (ADR 0096).
#[test]
fn collie_recipe_expose_refuses_foxhound_key_on_foxhound_engine() {
    let mut expose = std::collections::BTreeMap::new();
    expose.insert("fetch.backend".to_owned(), Exposure::default());

    let collie_manifest = RecipeManifest {
        version: RECIPE_MANIFEST_VERSION,
        name: "prices".to_owned(),
        product: Product::Collie,
        entry: RecipeEntry::Steps("steps.json".to_owned()),
        runtime: None,
        settings: Map::new(),
        expose: expose.clone(),
    };

    let expected = Err(SettingsError::NotInProduct {
        key: "fetch.backend".to_owned(),
        needs: Product::Foxhound,
    });
    assert_eq!(Recipe::read(&collie_manifest, Product::Collie), expected);
    assert_eq!(Recipe::read(&collie_manifest, Product::Foxhound), expected);

    // A Foxhound-named Recipe may expose a Foxhound setting on Foxhound's engine.
    let foxhound_manifest = RecipeManifest {
        product: Product::Foxhound,
        ..collie_manifest
    };
    assert!(Recipe::read(&foxhound_manifest, Product::Foxhound).is_ok());
}

/// On Foxhound's engine, a Collie-named Recipe exposing a non-plugin Foxhound
/// crawl key (`crawl.max_requests`) returns `setting_not_applicable` (consistent
/// with `manifest.settings` and ADR 0096 / AC 5), while on Collie's engine it
/// returns `not_in_product`, and Plugin-kind keys (`fetch.backend`, `sinks`)
/// keep `not_in_product` on both engines.
#[test]
fn collie_recipe_expose_crawl_key_returns_not_applicable_on_foxhound_engine() {
    let mut expose = std::collections::BTreeMap::new();
    expose.insert("crawl.max_requests".to_owned(), Exposure::default());

    let collie_manifest = RecipeManifest {
        version: RECIPE_MANIFEST_VERSION,
        name: "prices".to_owned(),
        product: Product::Collie,
        entry: RecipeEntry::Steps("steps.json".to_owned()),
        runtime: None,
        settings: Map::new(),
        expose,
    };

    assert_eq!(
        Recipe::read(&collie_manifest, Product::Collie),
        Err(SettingsError::NotInProduct {
            key: "crawl.max_requests".to_owned(),
            needs: Product::Foxhound,
        })
    );
    assert_eq!(
        Recipe::read(&collie_manifest, Product::Foxhound),
        Err(SettingsError::NotApplicable {
            key: "crawl.max_requests".to_owned(),
            layer: SettingsLayer::Recipe,
            fix:
                "`crawl.max_requests` applies to a Foxhound Run only; leave it out of a Collie Run"
                    .to_owned(),
        })
    );

    // Plugin-kind keys (`sinks`) in `manifest.expose` still return `not_in_product`.
    let mut plugin_expose = std::collections::BTreeMap::new();
    plugin_expose.insert("sinks".to_owned(), Exposure::default());
    let plugin_manifest = RecipeManifest {
        expose: plugin_expose,
        ..collie_manifest
    };
    assert_eq!(
        Recipe::read(&plugin_manifest, Product::Foxhound),
        Err(SettingsError::NotInProduct {
            key: "sinks".to_owned(),
            needs: Product::Foxhound,
        })
    );
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test creates a temporary group-store.sqlite fixture to exercise SettingsFiles::load"
)]
fn settings_files_load_reads_stored_group_member_via_cached_query() {
    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = ProductVersion::parse("1.4.0").unwrap();
    let major_dir = home.per_major(&version);
    std::fs::create_dir_all(&major_dir).unwrap();
    std::fs::write(
        major_dir.join(goodfetch_protocol::home::USER_CONFIGURATION_FILE),
        "version = \"0.1\"\n\n[settings]\ntimeout.navigation = 10000\n\n[group_member.worker-a]\nbrowser.executable_path = \"/opt/worker-a/chromium\"\n",
    )
    .unwrap();

    // Without group-store.sqlite, only the base user configuration applies.
    let files = SettingsFiles::of(&home, &version);
    let without_store = files.load(Product::Collie).unwrap();
    assert_eq!(without_store.group_member.as_deref(), None);
    let resolved_without = without_store.resolve(Product::Collie).unwrap();
    assert_eq!(
        resolved_without.get::<Duration>(&TIMEOUT_NAVIGATION),
        Duration::from_millis(10_000)
    );
    assert_eq!(
        resolved_without.get::<Option<&str>>(catalog_key("browser.executable_path")),
        None
    );

    // With group-store.sqlite populated, SettingsFiles::load reads the member
    // identity via prepare_cached and applies its [group_member.<name>] scope.
    let store_path = major_dir.join(goodfetch_protocol::home::GROUP_STORE);
    let conn = rusqlite::Connection::open(&store_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE identity (name TEXT NOT NULL); INSERT INTO identity (name) VALUES ('worker-a');",
    )
    .unwrap();
    drop(conn);

    let with_store = files.load(Product::Collie).unwrap();
    assert_eq!(with_store.group_member.as_deref(), Some("worker-a"));
    let resolved_with = with_store.resolve(Product::Collie).unwrap();
    assert_eq!(
        resolved_with.get::<Option<&str>>(catalog_key("browser.executable_path")),
        Some("/opt/worker-a/chromium")
    );
}

/// `check_session_source` delegates structural validation to
/// `SessionSource::validate_shape`, rejecting an invalid `state_file.key`
/// Secret reference consistently with `SESSION_SOURCE_SHAPE`.
#[test]
fn check_session_source_rejects_invalid_state_file_key() {
    use goodfetch_protocol::settings::session_source::SessionSource;

    let source = SessionSource::StateFile {
        path: Some("/tmp/state.json".to_owned()),
        upload: None,
        key: Some("plain-passphrase-not-a-secret-ref".to_owned()),
        domains: Some(vec!["example.com".to_owned()]),
        format: None,
    };
    let err = super::check_session_source(&source, Some(SettingsLayer::Run))
        .expect_err("plain passphrase in state_file.key must be refused");
    assert_eq!(err.code(), "setting_invalid", "{err}");
    assert!(
        err.to_string().contains("Secret reference"),
        "expected Secret reference guidance: {err}"
    );
}

/// Spec #4875 / #4936 (ADR 0092): an inline Recipe supplied by a Client acting
/// for a model (`Recipe::for_model`) cannot bypass `NotByModel`,
/// `NotWeakenedByModel`, or `NotByModelRecipeAllowedBy` rules even when the
/// Operator policy allows Recipes to set `egress.private_ranges`, whereas a
/// trusted non-model Recipe keeps its distinct Recipe authority.
/// Covers: `story:4-15`, `error:setting_locked`, `setting:proxy.kind`, `setting:proxy.sticky_lifetime`, `setting:egress.private_ranges`, `setting:site_preferences.respect_robots_txt`, `setting:escalation.proxy_kinds`, `setting:politeness.backoff.enabled`
#[rstest]
#[case::proxy_kind(
    Product::Collie,
    json!({ "proxy": { "kind": "mobile" } }),
    "proxy.kind"
)]
#[case::proxy_sticky_lifetime(
    Product::Collie,
    json!({ "proxy": { "sticky_lifetime": 60_000 } }),
    "proxy.sticky_lifetime"
)]
#[case::egress_private_ranges(
    Product::Collie,
    json!({ "egress": { "private_ranges": ["127.0.0.1/32"] } }),
    "egress.private_ranges"
)]
#[case::respect_robots_txt(
    Product::Foxhound,
    json!({ "site_preferences": { "respect_robots_txt": false } }),
    "site_preferences.respect_robots_txt"
)]
#[case::escalation_proxy_kinds(
    Product::Foxhound,
    json!({ "escalation": { "proxy_kinds": ["mobile"] } }),
    "escalation.proxy_kinds"
)]
#[case::politeness_backoff_enabled(
    Product::Foxhound,
    json!({ "politeness": { "backoff": { "enabled": false } } }),
    "politeness.backoff.enabled"
)]
fn model_inline_recipe_cannot_bypass_model_setting_authority(
    #[case] product: Product,
    #[case] recipe_settings: Value,
    #[case] expected_key: &str,
) {
    let manifest = goodfetch_protocol::recipe::RecipeManifest {
        version: goodfetch_protocol::recipe::RECIPE_MANIFEST_VERSION,
        name: "inline".to_owned(),
        product,
        entry: goodfetch_protocol::recipe::RecipeEntry::Steps("login.steps.json".to_owned()),
        runtime: None,
        settings: nested(recipe_settings),
        expose: std::collections::BTreeMap::new(),
    };
    let policy = Policy {
        settings: values(
            SettingsLayer::OperatorPolicy,
            json!({ "egress.recipe_private_ranges": true }),
        ),
        ..Policy::default()
    };

    // Trusted non-model Recipe keeps its distinct Recipe authority.
    let trusted_recipe = Recipe::read(&manifest, product).expect("recipe parses");
    let trusted_layers = Layers {
        operator_policy: policy.clone(),
        recipe: Some(trusted_recipe.clone()),
        ..Layers::default()
    };
    assert!(
        resolve(&trusted_layers, product, product).is_ok(),
        "trusted Recipe should be allowed to set {expected_key}"
    );

    // Model-supplied inline Recipe is refused with `setting_locked` for the exact key.
    let model_layers = Layers {
        operator_policy: policy,
        recipe: Some(trusted_recipe.for_model()),
        ..Layers::default()
    };
    let err = resolve(&model_layers, product, product)
        .expect_err("model-supplied inline Recipe must be refused");
    assert_eq!(err.code(), "setting_locked");
    assert!(
        matches!(&err, SettingsError::Locked { key, fix, .. } if key == expected_key && fix.contains("model")),
        "expected model setting_locked for {expected_key}, got {err:?}"
    );
}

/// `Resolved::check_beneath` validates authority and locks without cloning the
/// resolved map, matching `Resolved::beneath` on both acceptance and refusal.
/// Covers: `story:4-15`, `error:setting_locked`, `setting:proxy.kind`
#[test]
fn check_beneath_matches_beneath_for_model_refusal_and_valid_override() {
    let base = resolve(&Layers::default(), Product::Collie, Product::Collie).unwrap();
    let allowed = values(SettingsLayer::Run, json!({ "timeout.navigation": 15_000 })).from_model();
    assert!(base.check_beneath(&allowed).is_ok());

    let locked = values(SettingsLayer::Run, json!({ "proxy.kind": "mobile" })).from_model();
    let check_err = base.check_beneath(&locked).unwrap_err();
    let beneath_err = base.beneath(&locked).unwrap_err();
    assert_eq!(check_err.code(), "setting_locked");
    assert_eq!(check_err.code(), beneath_err.code());
}

#[test]
fn clear_list_in_machine_toml_clears_clearable_settings_and_rejects_conflicts() {
    use goodfetch_protocol::page::identity::SAVED_IDENTITY_MAX_UNUSED_AGE;

    use crate::settings::user_configuration;

    let version = engine();
    let user_values = user_configuration(
        SettingsLayer::UserConfiguration,
        "version = \"0.1\"\nclear = [\"saved_identity.max_unused_age\"]\n",
        Product::Collie,
        &version,
    )
    .unwrap();
    let resolved_user = resolve(
        &Layers {
            user_configuration: user_values,
            ..Layers::default()
        },
        Product::Collie,
        Product::Collie,
    )
    .unwrap();
    assert_eq!(
        resolved_user.get::<Option<Duration>>(&SAVED_IDENTITY_MAX_UNUSED_AGE),
        None
    );

    let policy = operator_policy(
        "version = \"0.1\"\nclear = [\"saved_identity.max_unused_age\"]\n",
        Product::Collie,
        &version,
    )
    .unwrap();
    let resolved_policy = resolve(
        &Layers {
            operator_policy: policy,
            ..Layers::default()
        },
        Product::Collie,
        Product::Collie,
    )
    .unwrap();
    assert_eq!(
        resolved_policy.get::<Option<Duration>>(&SAVED_IDENTITY_MAX_UNUSED_AGE),
        None
    );

    // Conflict with `[settings]` is rejected.
    let conflict = user_configuration(
        SettingsLayer::UserConfiguration,
        "version = \"0.1\"\nclear = [\"saved_identity.max_unused_age\"]\n\n[settings]\nsaved_identity.max_unused_age = 60000\n",
        Product::Collie,
        &version,
    );
    assert_eq!(conflict.unwrap_err().code(), "setting_invalid");

    // Non-clearable setting in `clear` is rejected.
    let not_clearable = user_configuration(
        SettingsLayer::UserConfiguration,
        "version = \"0.1\"\nclear = [\"timeout.navigation\"]\n",
        Product::Collie,
        &version,
    );
    assert_eq!(not_clearable.unwrap_err().code(), "setting_invalid");

    // Rewriting the key in `[settings]` removes it from `clear` cleanly.
    let rewritten = rewrite(
        "version = \"0.1\"\nclear = [\"saved_identity.max_unused_age\"]\n",
        "settings",
        "saved_identity.max_unused_age",
        &json!(60_000),
    )
    .unwrap();
    let after = user_configuration(
        SettingsLayer::UserConfiguration,
        &rewritten,
        Product::Collie,
        &version,
    )
    .unwrap();
    assert_eq!(
        after.get("saved_identity.max_unused_age"),
        Some(&json!(60_000))
    );
}

#[test]
fn clear_list_rejects_quoted_dotted_key_conflicts_duplicates_and_unknown_dotted_keys() {
    use crate::settings::{project_settings, user_configuration};

    let version = engine();

    // Quoted dotted key in `[settings]` must NOT bypass conflict detection (B8 / B3).
    let assert_conflict_rejected = |conflicting: &str| {
        let user_err = user_configuration(
            SettingsLayer::UserConfiguration,
            conflicting,
            Product::Collie,
            &version,
        )
        .unwrap_err();
        assert_eq!(user_err.code(), "setting_invalid", "{conflicting}");
        assert!(
            user_err.to_string().contains("cannot be both set"),
            "{user_err}"
        );

        let policy_err = operator_policy(conflicting, Product::Collie, &version).unwrap_err();
        assert_eq!(policy_err.code(), "setting_invalid", "{conflicting}");

        let dir = tempfile::tempdir().unwrap();
        let project_path = dir.path().join("goodfetch.toml");
        #[expect(clippy::disallowed_methods, reason = "synchronous test fixture write")]
        std::fs::write(&project_path, conflicting).unwrap();
        let proj_err = project_settings(&project_path).unwrap_err();
        assert_eq!(proj_err.code(), "setting_invalid", "{conflicting}");
    };
    assert_conflict_rejected(
        "version = \"0.1\"\nclear = [\"saved_identity.max_unused_age\"]\n\n[settings]\n\"saved_identity.max_unused_age\" = 60000\n",
    );
    assert_conflict_rejected(
        "version = \"0.1\"\nclear = [\"saved_identity.max_unused_age\"]\n\n[settings.saved_identity]\n\"max_unused_age\" = 60000\n",
    );
    assert_conflict_rejected(
        "version = \"0.1\"\nclear = [\"saved_identity.max_unused_age\"]\n\n[settings]\nsaved_identity = { max_unused_age = 60000 }\n",
    );

    // Duplicate `clear` entries report duplicate, not a misleading `[settings]` conflict.
    let dup = user_configuration(
        SettingsLayer::UserConfiguration,
        "version = \"0.1\"\nclear = [\"saved_identity.max_unused_age\", \"saved_identity.max_unused_age\"]\n",
        Product::Collie,
        &version,
    )
    .unwrap_err();
    assert_eq!(dup.code(), "setting_invalid");
    assert!(
        dup.to_string().contains("duplicate entry"),
        "expected duplicate diagnostic, got: {dup}"
    );

    // Unknown dotted key in `clear` reports the full dotted key name.
    let unknown = user_configuration(
        SettingsLayer::UserConfiguration,
        "version = \"0.1\"\nclear = [\"no_such.setting\"]\n",
        Product::Collie,
        &version,
    )
    .unwrap_err();
    assert_eq!(unknown.code(), "setting_unknown");
    assert!(
        matches!(unknown, SettingsError::Unknown { ref key, .. } if key == "no_such.setting"),
        "expected full dotted key in error, got: {unknown:?}"
    );

    // `configuration` and `project_settings` accept valid `clear` matching `USER_CONFIGURATION` schema.
    let proj_toml = "version = \"0.1\"\nclear = [\"governor.browser.memory_growth\"]\n";
    let cfg = configuration(
        SettingsLayer::ProjectConfiguration,
        proj_toml,
        Product::Collie,
    )
    .unwrap();
    assert_eq!(
        cfg.get("governor.browser.memory_growth"),
        Some(&Value::Null)
    );

    let dir = tempfile::tempdir().unwrap();
    let project_path = dir.path().join("goodfetch.toml");
    #[expect(clippy::disallowed_methods, reason = "synchronous test fixture write")]
    std::fs::write(&project_path, proj_toml).unwrap();
    let proj = project_settings(&project_path).unwrap().unwrap();
    assert_eq!(proj["governor"]["browser"]["memory_growth"], Value::Null);
}

#[test]
fn rewrite_and_remove_preserve_clear_round_trip_and_prune_parent_keys() {
    use crate::settings::{fuzz_settings_file, remove, user_configuration};

    let version = engine();

    // Rewriting a clearable key to `Value::Null` writes `clear` and removes `[settings]` (even quoted).
    let quoted = "version = \"0.1\"\n\n[settings]\n\"saved_identity.max_unused_age\" = 60000\n";
    let cleared = rewrite(
        quoted,
        "settings",
        "saved_identity.max_unused_age",
        &Value::Null,
    )
    .unwrap();
    let after_clear = user_configuration(
        SettingsLayer::UserConfiguration,
        &cleared,
        Product::Collie,
        &version,
    )
    .unwrap();
    assert_eq!(
        after_clear.get("saved_identity.max_unused_age"),
        Some(&Value::Null),
        "{cleared}"
    );

    // Round-trip via `fuzz_settings_file` passes on `clear` and quoted-key files without panicking.
    fuzz_settings_file(cleared.as_bytes());
    fuzz_settings_file(quoted.as_bytes());

    // Parent-key rewrite prunes descendant entries from `clear` so reload succeeds (B9).
    let parent_rewritten = rewrite(
        "version = \"0.1\"\nclear = [\"saved_identity.max_unused_age\"]\n",
        "settings",
        "saved_identity",
        &json!({ "max_unused_age": 60_000 }),
    )
    .unwrap();
    let after_parent = user_configuration(
        SettingsLayer::UserConfiguration,
        &parent_rewritten,
        Product::Collie,
        &version,
    )
    .unwrap();
    assert_eq!(
        after_parent.get("saved_identity.max_unused_age"),
        Some(&json!(60_000)),
        "{parent_rewritten}"
    );

    // `remove` strips a clearable key from `clear` so the setting reverts to default.
    let removed = remove(&cleared, "settings", "saved_identity.max_unused_age").unwrap();
    let after_remove = user_configuration(
        SettingsLayer::UserConfiguration,
        &removed,
        Product::Collie,
        &version,
    )
    .unwrap();
    assert_eq!(
        after_remove.get("saved_identity.max_unused_age"),
        None,
        "{removed}"
    );
}

#[rstest]
#[case::quoted("version = \"0.1\"\nsettings = { \"saved_identity.max_unused_age\" = 60000 }\n")]
#[case::nested("version = \"0.1\"\nsettings = { saved_identity = { max_unused_age = 60000 } }\n")]
#[case::toml_dotted("version = \"0.1\"\nsettings = { saved_identity.max_unused_age = 60000 }\n")]
fn rewrite_and_remove_handle_top_level_inline_tables(#[case] input: &str) {
    use crate::settings::{fuzz_settings_file, remove, user_configuration};

    let version = engine();
    let read_user = |toml: &str| {
        user_configuration(
            SettingsLayer::UserConfiguration,
            toml,
            Product::Collie,
            &version,
        )
        .unwrap_or_else(|err| panic!("failed to read TOML:\n{toml}\nerror: {err}"))
    };

    let cleared = rewrite(
        input,
        "settings",
        "saved_identity.max_unused_age",
        &Value::Null,
    )
    .unwrap();
    assert_eq!(
        read_user(&cleared).get("saved_identity.max_unused_age"),
        Some(&Value::Null),
        "clear on top-level inline table:\n{cleared}"
    );
    fuzz_settings_file(cleared.as_bytes());

    let updated = rewrite(
        input,
        "settings",
        "saved_identity.max_unused_age",
        &json!(120_000),
    )
    .unwrap();
    assert_eq!(
        read_user(&updated).get("saved_identity.max_unused_age"),
        Some(&json!(120_000)),
        "update on top-level inline table:\n{updated}"
    );
    fuzz_settings_file(updated.as_bytes());

    let removed = remove(input, "settings", "saved_identity.max_unused_age").unwrap();
    assert_eq!(
        read_user(&removed).get("saved_identity.max_unused_age"),
        None,
        "remove on top-level inline table:\n{removed}"
    );
    fuzz_settings_file(removed.as_bytes());
}

#[rstest]
#[case::table(
    "version = \"0.1\"\n\n[settings]\n\"saved_identity.max_unused_age\" = 60000\n\"saved_identity.cookie_expiry_window\" = 3600000\n"
)]
#[case::inline_table(
    "version = \"0.1\"\nsettings = { \"saved_identity.max_unused_age\" = 60000, \"saved_identity.cookie_expiry_window\" = 3600000 }\n"
)]
fn rewrite_and_remove_prune_quoted_descendants_for_single_segment_parent(#[case] input: &str) {
    use crate::settings::{remove, user_configuration};

    let version = engine();
    let read_user = |toml: &str| {
        user_configuration(
            SettingsLayer::UserConfiguration,
            toml,
            Product::Collie,
            &version,
        )
        .unwrap_or_else(|err| panic!("failed to read TOML:\n{toml}\nerror: {err}"))
    };

    let removed_parent = remove(input, "settings", "saved_identity").unwrap();
    let after_remove = read_user(&removed_parent);
    assert_eq!(
        after_remove.get("saved_identity.max_unused_age"),
        None,
        "{removed_parent}"
    );
    assert_eq!(
        after_remove.get("saved_identity.cookie_expiry_window"),
        None,
        "{removed_parent}"
    );

    let rewritten_parent = rewrite(
        input,
        "settings",
        "saved_identity",
        &json!({ "max_unused_age": 120_000 }),
    )
    .unwrap();
    let after_rewrite = read_user(&rewritten_parent);
    assert_eq!(
        after_rewrite.get("saved_identity.max_unused_age"),
        Some(&json!(120_000)),
        "{rewritten_parent}"
    );
    assert_eq!(
        after_rewrite.get("saved_identity.cookie_expiry_window"),
        None,
        "{rewritten_parent}"
    );
}

#[rstest]
#[case::nested_table("version = \"0.1\"\n\n[settings.governor]\n\"browser.memory_growth\" = 512\n")]
#[case::inline_table(
    "version = \"0.1\"\n\n[settings]\ngovernor = { \"browser.memory_growth\" = 512 }\n"
)]
fn rewrite_and_remove_prune_quoted_descendants_for_dotted_parent(#[case] input: &str) {
    use crate::settings::{remove, user_configuration};

    let version = engine();
    let read_user = |toml: &str| {
        user_configuration(
            SettingsLayer::UserConfiguration,
            toml,
            Product::Collie,
            &version,
        )
        .unwrap_or_else(|err| panic!("failed to read TOML:\n{toml}\nerror: {err}"))
    };

    let removed_parent = remove(input, "settings", "governor.browser").unwrap();
    assert_eq!(
        read_user(&removed_parent).get("governor.browser.memory_growth"),
        None,
        "{removed_parent}"
    );

    let rewritten_parent = rewrite(
        input,
        "settings",
        "governor.browser",
        &json!({ "memory_growth": 1024 }),
    )
    .unwrap();
    assert_eq!(
        read_user(&rewritten_parent).get("governor.browser.memory_growth"),
        Some(&json!(1024)),
        "{rewritten_parent}"
    );
}

#[test]
fn rewrite_and_remove_handle_inline_lock_intermediate_inline_and_prefix_safety() {
    use crate::settings::{fuzz_settings_file, remove, user_configuration};

    let version = engine();
    let read_user = |toml: &str| {
        user_configuration(
            SettingsLayer::UserConfiguration,
            toml,
            Product::Collie,
            &version,
        )
        .unwrap_or_else(|err| panic!("failed to read TOML:\n{toml}\nerror: {err}"))
    };

    // Top-level `lock = { ... }` inline table removal.
    let lock_inline = "version = \"0.1\"\nlock = { \"timeout.navigation\" = 5000 }\n";
    let lock_removed = remove(lock_inline, "lock", "timeout.navigation").unwrap();
    let parsed_policy = operator_policy(&lock_removed, Product::Collie, &version).unwrap();
    assert_eq!(
        parsed_policy.lock.get("timeout.navigation"),
        None,
        "{lock_removed}"
    );

    // Intermediate InlineTable with quoted remainder.
    let intermediate_inline =
        "version = \"0.1\"\n\n[settings]\ngovernor = { \"browser.memory_growth\" = 512 }\n";
    let updated_mid = rewrite(
        intermediate_inline,
        "settings",
        "governor.browser.memory_growth",
        &json!(1024),
    )
    .unwrap();
    assert_eq!(
        read_user(&updated_mid).get("governor.browser.memory_growth"),
        Some(&json!(1024)),
        "{updated_mid}"
    );
    fuzz_settings_file(updated_mid.as_bytes());

    // Unrelated prefix safety: sibling sharing a string prefix without `.` is untouched.
    let prefix_toml = "version = \"0.1\"\n\n[settings]\n\"saved_identity.max_unused_age\" = 60000\n\"saved_identity_other\" = 7\n";
    let removed_prefix = remove(prefix_toml, "settings", "saved_identity").unwrap();
    let doc: toml_edit::DocumentMut = removed_prefix.parse().unwrap();
    let settings_tbl = doc["settings"].as_table().unwrap();
    assert!(settings_tbl.get("saved_identity.max_unused_age").is_none());
    assert_eq!(
        settings_tbl
            .get("saved_identity_other")
            .and_then(toml_edit::Item::as_integer),
        Some(7),
        "{removed_prefix}"
    );
}

#[rstest]
#[case::single_dot(".")]
#[case::trailing_dot("a.")]
#[case::leading_dot(".a")]
#[case::double_dot("a..b")]
fn rewrite_and_remove_reject_empty_dot_segments(#[case] key: &str) {
    use crate::settings::remove;

    let toml = "version = \"0.1\"\n";
    assert!(
        matches!(
            rewrite(toml, "settings", key, &json!(1)),
            Err(SettingsError::Invalid { .. })
        ),
        "expected rewrite to reject `{key}`"
    );
    assert!(
        matches!(
            remove(toml, "settings", key),
            Err(SettingsError::Invalid { .. })
        ),
        "expected remove to reject `{key}`"
    );
}

/// `SnapshotUpdates::current` atomically reads and marks seen the published
/// snapshot (zero spurious wake from read start, single wake per published
/// refresh, and never loses a refresh published concurrently).
#[test]
fn snapshot_updates_wakes_once_per_published_read_and_never_loses_concurrent_update() {
    use futures_util::FutureExt as _;

    use crate::settings::Settings;
    use crate::tasks::{BlockingPolicy, TaskOwner};

    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = engine();
    let files = SettingsFiles::of(&home, &version);
    #[expect(clippy::disallowed_methods, reason = "synchronous test fixture write")]
    std::fs::create_dir_all(files.user_configuration().parent().unwrap()).unwrap();
    #[expect(clippy::disallowed_methods, reason = "synchronous test fixture write")]
    std::fs::write(
        files.user_configuration(),
        "version = \"0.1\"\n\n[settings]\nsaved_identity.max_unused_age = 60000\n",
    )
    .unwrap();

    goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let settings = Settings::new(files.clone(), Product::Collie, owner.child());

        // Subscribe before any snapshot is loaded: `current` loads the initial
        // snapshot and atomically marks that exact version seen, so `changed`
        // must stay pending (no double/spurious wake).
        let mut updates = settings.subscribe_snapshot();
        let initial = updates.current(&settings).await;
        assert_eq!(
            initial.saved_identity_max_unused_age(),
            Some(Duration::from_secs(60))
        );
        assert!(
            updates.changed().now_or_never().is_none(),
            "changed() must stay pending after initial current() marked it seen"
        );

        // Publish a new value via `refresh`: `changed` wakes once and `current`
        // returns the new value while leaving `changed` pending again.
        #[expect(clippy::disallowed_methods, reason = "synchronous test fixture write")]
        std::fs::write(
            files.user_configuration(),
            "version = \"0.1\"\n\n[settings]\nsaved_identity.max_unused_age = 120000\n",
        )
        .unwrap();
        settings.refresh().await;
        updates.changed().await.unwrap();
        let second = updates.current(&settings).await;
        assert_eq!(
            second.saved_identity_max_unused_age(),
            Some(Duration::from_secs(120))
        );
        assert!(
            updates.changed().now_or_never().is_none(),
            "changed() must fire only once per published refresh"
        );

        // A refresh that arrives concurrently while a caller already holds a
        // snapshot (before awaiting `changed`) is never lost.
        #[expect(clippy::disallowed_methods, reason = "synchronous test fixture write")]
        std::fs::write(
            files.user_configuration(),
            "version = \"0.1\"\n\n[settings]\nsaved_identity.max_unused_age = 180000\n",
        )
        .unwrap();
        let _concurrent = settings.snapshot().await;
        settings.refresh().await;
        assert!(
            updates.changed().now_or_never().is_some(),
            "concurrent refresh must remain visible to updates.changed()"
        );
        let third = updates.current(&settings).await;
        assert_eq!(
            third.saved_identity_max_unused_age(),
            Some(Duration::from_secs(180))
        );
        assert!(updates.changed().now_or_never().is_none());

        owner.stop().await;
    });
}
