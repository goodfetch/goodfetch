//! Which `registered` values and validation checks a `hello`'s handlers give
//! (ADR 0104).

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_protocol::catalog::{PluginKind, Product, ProtocolVersion, Stability};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::notifications::NOTIFICATIONS_CHANNELS;
use goodfetch_protocol::page::CONTENT_EXTRACTOR;
use goodfetch_protocol::page::proxy::PROXY_PROVIDER;
use goodfetch_protocol::plugin::extractor::EXTRACTOR;
use goodfetch_protocol::plugin::notification::NOTIFICATION_CHANNEL;
use goodfetch_protocol::settings::{SETTING_INVALID, SettingsLayer};
use serde_json::{Map, Value, json};

use super::{
    check_ambiguous, check_clashes, check_extractor_known, chosen_sdk_handler_key, registered,
};
use crate::plugin_store::PluginStore;
use crate::settings::{Layers, Values, resolve};

/// A kind one setting chooses, as area 7 declares a Proxy provider.
static CHOSEN_BY_ONE_SETTING: PluginKind = PluginKind {
    name: "proxy_provider",
    description: "Gives a Session's proxy.",
    methods: &[],
    chosen_by: Some(&PROXY_PROVIDER),
    sdk_option: None,
    sdk_builder: None,
    sdk_stream: None,
    handler_failed: None,
    unavailable: None,
    stability: Stability::Experimental,
    arrived_in: ProtocolVersion { major: 0, minor: 1 },
};

/// A kind a reference names, as a Model provider is.
static NAMED_BY_A_REFERENCE: PluginKind = PluginKind {
    name: "model_provider",
    description: "Answers a Model reference's calls.",
    methods: &[],
    chosen_by: None,
    sdk_option: None,
    sdk_builder: None,
    sdk_stream: None,
    handler_failed: None,
    unavailable: None,
    stability: Stability::Experimental,
    arrived_in: ProtocolVersion { major: 0, minor: 1 },
};

const KINDS: &[&PluginKind] = &[&CHOSEN_BY_ONE_SETTING, &NAMED_BY_A_REFERENCE, &EXTRACTOR];

fn handlers(kinds: &[(&str, &[&str])]) -> BTreeMap<String, BTreeSet<String>> {
    kinds
        .iter()
        .map(|(kind, names)| {
            (
                (*kind).to_owned(),
                names.iter().map(|name| (*name).to_owned()).collect(),
            )
        })
        .collect()
}

/// The only handler of a kind one setting chooses is that setting's value.
#[test]
fn the_only_handler_of_a_kind_one_setting_chooses_is_its_value() {
    let given = registered(&handlers(&[("proxy_provider", &["my_pool"])]), KINDS).unwrap();

    assert_eq!(Value::Object(given), json!({ "proxy.provider": "my_pool" }));
}

/// Two handlers of such a kind, or a kind no setting chooses, give no
/// value: nothing chooses between two, and a reference names the other.
#[test]
fn two_handlers_or_a_kind_no_setting_chooses_give_no_value() {
    let given = registered(
        &handlers(&[
            ("proxy_provider", &["east", "west"]),
            ("model_provider", &["inhouse"]),
        ]),
        KINDS,
    )
    .unwrap();

    assert!(given.is_empty(), "{given:?}");
}

/// A kind the engine does not carry is refused, never ignored (ADR 0083).
#[test]
fn a_kind_the_engine_does_not_carry_is_refused() {
    let refused = registered(&handlers(&[("fetch_backend", &["mine"])]), KINDS).unwrap_err();

    assert_eq!(refused.code(), ProtocolFailure::InvalidParams.name());
}

/// A handler named as a built-in Extractor or an installed Extractor Plugin
/// fails `hello` with `setting_invalid` (ADR 0104).
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "unit test writes a fixture manifest into a tempdir on its own thread"
)]
fn handler_named_as_builtin_or_installed_plugin_fails_with_setting_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let store = PluginStore::new(dir.path().to_path_buf());

    let builtin =
        check_clashes(&handlers(&[("extract", &["dom_smoothie"])]), KINDS, &store).unwrap_err();
    assert_eq!(builtin.code(), SETTING_INVALID.name);

    let bundle = dir.path().join("installed_ext").join("1.0.0");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(
        bundle.join("goodfetch-plugin.json"),
        json!({
            "manifest_version": "0.1",
            "name": "installed_ext",
            "version": "1.0.0",
            "kinds": ["extract"],
            "protocol": { "min": "0.1", "max": "0.1" },
            "entrypoint": "plugin",
            "network_level": "none",
        })
        .to_string(),
    )
    .unwrap();

    let installed =
        check_clashes(&handlers(&[("extract", &["installed_ext"])]), KINDS, &store).unwrap_err();
    assert_eq!(installed.code(), SETTING_INVALID.name);

    check_clashes(&handlers(&[("extract", &["custom_ext"])]), KINDS, &store).unwrap();
}

/// Two handlers of a single-key kind fail `hello` with `setting_invalid`
/// when nothing else sets the choosing key, and succeed once a layer sets it.
#[test]
fn two_handlers_without_setting_fail_and_with_setting_pass() {
    let two = handlers(&[("extract", &["alpha", "beta"])]);
    let default_resolved = resolve(&Layers::default(), Product::Collie, Product::Collie).unwrap();
    let refused = check_ambiguous(&two, KINDS, &default_resolved).unwrap_err();
    assert_eq!(refused.code(), SETTING_INVALID.name);

    let mut run_values = Map::new();
    run_values.insert("content".to_owned(), json!({ "extractor": "alpha" }));
    let layers = Layers {
        run: Values::read(SettingsLayer::Run, &run_values, Product::Collie).unwrap(),
        ..Default::default()
    };
    let chosen_resolved = resolve(&layers, Product::Collie, Product::Collie).unwrap();
    check_ambiguous(&two, KINDS, &chosen_resolved).unwrap();
}

/// A `content.extractor` naming an unknown handler (neither built-in,
/// installed Plugin, nor registered SDK handler) fails with `setting_invalid`.
#[test]
fn unknown_extractor_fails_and_registered_sdk_handler_passes() {
    let dir = tempfile::tempdir().unwrap();
    let store = PluginStore::new(dir.path().to_path_buf());
    let mut run_values = Map::new();
    run_values.insert("content".to_owned(), json!({ "extractor": "my_custom" }));
    let layers = Layers {
        run: Values::read(SettingsLayer::Run, &run_values, Product::Collie).unwrap(),
        ..Default::default()
    };
    let resolved = resolve(&layers, Product::Collie, Product::Collie).unwrap();

    let refused = check_extractor_known(&resolved, &BTreeMap::new(), &store).unwrap_err();
    assert_eq!(refused.code(), SETTING_INVALID.name);

    check_extractor_known(&resolved, &handlers(&[("extract", &["my_custom"])]), &store).unwrap();
    let _ = CONTENT_EXTRACTOR;
}

/// A lone registered handler of a single-setting kind sets its choosing key in
/// the `registered` origin, whereas a lone registered handler of a map-valued
/// kind never overwrites the map-valued setting (ADR 0104, issue 1140).
///
/// Covers: story:7-209, story:7-216
#[test]
fn lone_single_key_handler_sets_setting_and_lone_map_kind_does_not_overwrite_map() {
    let kinds: &[&PluginKind] = &[&CHOSEN_BY_ONE_SETTING, &NOTIFICATION_CHANNEL];
    let given = registered(
        &handlers(&[
            ("proxy_provider", &["own-pool"]),
            ("notification", &["own-chan"]),
        ]),
        kinds,
    )
    .unwrap();

    assert_eq!(
        Value::Object(given),
        json!({ "proxy.provider": "own-pool" })
    );
}

/// Detached Runs refuse any chosen single-key or map-valued SDK handler, naming
/// the choosing setting key (ADR 0104, issue 1140).
///
/// Covers: story:7-209, story:7-216
#[test]
fn chosen_sdk_handler_key_detects_single_key_and_map_valued_handlers() {
    let kinds: &[&PluginKind] = &[&CHOSEN_BY_ONE_SETTING, &NOTIFICATION_CHANNEL];
    let single_only = handlers(&[("proxy_provider", &["own-pool"])]);
    let mut reg = Map::new();
    reg.insert("proxy.provider".to_owned(), json!("own-pool"));
    assert_eq!(
        chosen_sdk_handler_key(&single_only, kinds, &reg, &Map::new(), &Map::new()).as_deref(),
        Some("proxy.provider")
    );

    let map_only = handlers(&[("notification", &["own-chan"])]);
    let mut run_settings = Map::new();
    run_settings.insert(
        NOTIFICATIONS_CHANNELS.name.to_owned(),
        json!({ "own-chan": { "url": "https://example.test" } }),
    );
    assert_eq!(
        chosen_sdk_handler_key(&map_only, kinds, &Map::new(), &run_settings, &Map::new())
            .as_deref(),
        Some("notifications.channels.own-chan")
    );

    // An entry naming a non-registered `type` does not choose the SDK handler.
    let mut typed_run = Map::new();
    typed_run.insert(
        NOTIFICATIONS_CHANNELS.name.to_owned(),
        json!({ "own-chan": { "type": "webhook", "url": "https://example.test" } }),
    );
    assert_eq!(
        chosen_sdk_handler_key(&map_only, kinds, &Map::new(), &typed_run, &Map::new()),
        None
    );

    // An entry whose `type` explicitly names the registered SDK handler does choose it.
    let mut explicit_type = Map::new();
    explicit_type.insert(
        NOTIFICATIONS_CHANNELS.name.to_owned(),
        json!({ "alerts": { "type": "own-chan" } }),
    );
    assert_eq!(
        chosen_sdk_handler_key(&map_only, kinds, &Map::new(), &explicit_type, &Map::new())
            .as_deref(),
        Some("notifications.channels.alerts")
    );

    // Code source SDK handlers live under `secrets.placeholders.<name>.code_source`
    // (both nested and flat dotted forms).
    let code_only = handlers(&[("code", &["own-otp"])]);
    let mut nested_placeholders = Map::new();
    nested_placeholders.insert(
        "secrets".to_owned(),
        json!({
            "placeholders": {
                "otp": { "code_source": "own-otp", "domains": ["example.com"] }
            }
        }),
    );
    assert_eq!(
        chosen_sdk_handler_key(
            &code_only,
            kinds,
            &Map::new(),
            &nested_placeholders,
            &Map::new()
        )
        .as_deref(),
        Some("secrets.placeholders.otp.code_source")
    );

    let mut flat_placeholders = Map::new();
    flat_placeholders.insert(
        "secrets.placeholders".to_owned(),
        json!({
            "otp": { "code_source": "own-otp", "domains": ["example.com"] }
        }),
    );
    assert_eq!(
        chosen_sdk_handler_key(
            &code_only,
            kinds,
            &Map::new(),
            &flat_placeholders,
            &Map::new()
        )
        .as_deref(),
        Some("secrets.placeholders.otp.code_source")
    );
}

/// Clearing or overriding a connection-level map-valued SDK handler entry in
/// `run_settings` lets the Run detach instead of keeping the stale connection
/// selection (ADR 0104).
#[test]
fn map_valued_sdk_handler_cleared_or_overridden_in_run_settings_allows_detach() {
    let kinds: &[&PluginKind] = &[&NOTIFICATION_CHANNEL];
    let map_only = handlers(&[("notification", &["own-chan"])]);
    let mut connection_settings = Map::new();
    connection_settings.insert(
        NOTIFICATIONS_CHANNELS.name.to_owned(),
        json!({ "own-chan": { "url": "https://example.test" } }),
    );
    assert_eq!(
        chosen_sdk_handler_key(
            &map_only,
            kinds,
            &Map::new(),
            &Map::new(),
            &connection_settings
        )
        .as_deref(),
        Some("notifications.channels.own-chan")
    );

    // Clearing the entry with `null` in run_settings removes the SDK handler.
    let mut cleared = Map::new();
    cleared.insert(
        NOTIFICATIONS_CHANNELS.name.to_owned(),
        json!({ "own-chan": null }),
    );
    assert_eq!(
        chosen_sdk_handler_key(
            &map_only,
            kinds,
            &Map::new(),
            &cleared,
            &connection_settings
        ),
        None
    );

    // Overriding the entry to a built-in `type` in run_settings removes the SDK handler.
    let mut overridden = Map::new();
    overridden.insert(
        NOTIFICATIONS_CHANNELS.name.to_owned(),
        json!({ "own-chan": { "type": "webhook", "url": "https://example.test" } }),
    );
    assert_eq!(
        chosen_sdk_handler_key(
            &map_only,
            kinds,
            &Map::new(),
            &overridden,
            &connection_settings
        ),
        None
    );
}
