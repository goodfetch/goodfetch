#![expect(
    clippy::disallowed_methods,
    reason = "unit tests use tokio::test and std::fs inside tempdir fixtures"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use bytes::Bytes;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::response_cache::{REPLAY_NOT_ALLOWED, ReplayNotAllowedDetails};
use goodfetch_protocol::response_limits::DEFAULT_MAX_DECOMPRESSION_RATIO;
use goodfetch_protocol::settings::SettingsLayer;
use rstest::rstest;
use serde_json::{Value, json};

use super::*;
use crate::dns::HostMapping;
use crate::mask::Masks;
use crate::plugin_store::PluginStore;
use crate::response_cache::ResponseSource;
use crate::response_recording::Recordings;
use crate::sandbox_probe::{HostFacts, SandboxProbe, UserNamespace};
use crate::settings::{Layers, Values, resolve};
use crate::tasks::{BlockingPolicy, TaskOwner};
use crate::warc::tests::record;

fn confined_host() -> HostFacts {
    HostFacts {
        user_namespace: UserNamespace::Created,
        seccomp_filtered: false,
        apparmor_restricts: false,
        landlock_abi: 6,
        wsl1: false,
        sandbox_helper: true,
        seatbelt_refused: false,
        windows_appcontainer_refused: false,
        windows_filter_broker: None,
    }
}

fn unconfined_host() -> HostFacts {
    HostFacts {
        user_namespace: UserNamespace::Refused(1),
        seccomp_filtered: true,
        apparmor_restricts: false,
        landlock_abi: 0,
        wsl1: false,
        sandbox_helper: false,
        seatbelt_refused: true,
        windows_appcontainer_refused: true,
        windows_filter_broker: Some(false),
    }
}

fn resolved_with(layer: SettingsLayer, settings: &Value) -> Resolved {
    let map = settings.as_object().cloned().expect("settings object");
    let values = Values::read(layer, &map, Product::Foxhound).expect("valid settings");
    let mut layers = Layers::default();
    match layer {
        SettingsLayer::UserConfiguration => layers.user_configuration = values,
        SettingsLayer::ProjectConfiguration => layers.project_configuration = values,
        _ => layers.run = values,
    }
    resolve(&layers, Product::Foxhound, Product::Foxhound).expect("resolved settings")
}

fn default_resolved() -> Resolved {
    resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).expect("default settings")
}

fn parse_details(error: &CallError) -> ReplayNotAllowedDetails {
    assert_eq!(
        error.code(),
        REPLAY_NOT_ALLOWED.name,
        "expected replay_not_allowed, got {}: {}",
        error.code(),
        error.message()
    );
    let details: ReplayNotAllowedDetails =
        serde_json::from_value(Value::Object(error.details().expect("details").clone()))
            .expect("ReplayNotAllowedDetails");
    assert!(details.fix.as_deref().is_some_and(|f| !f.is_empty()));
    details
}

async fn validate_settings(
    layer: SettingsLayer,
    settings: &Value,
    exposed: bool,
    allow_remote_transfer: bool,
    checkpoint: Option<&str>,
) -> Result<String, CallError> {
    let resolved = resolved_with(layer, settings);
    validate_replay(&resolved, exposed, allow_remote_transfer, checkpoint, None).await
}

async fn validate_replay(
    resolved: &Resolved,
    exposed: bool,
    allow_remote_transfer: bool,
    checkpoint: Option<&str>,
    sdk_handlers: Option<&BTreeMap<String, BTreeSet<String>>>,
) -> Result<String, CallError> {
    let env = goodfetch_test_support::TestEnv::new();
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let store = PluginStore::new(env.home().join("plugins"));
    let probe = SandboxProbe::of(confined_host, BTreeMap::new());
    validate_strict_replay(&StrictReplayContext {
        resolved,
        exposed,
        allow_remote_transfer,
        checkpoint,
        plugin_store: &store,
        sandbox_probe: &probe,
        sdk_handlers,
        owner: &owner,
    })
    .await
}

fn install_plugin(store: &PluginStore, name: &str, manifest: &Value) {
    let dir = store.folder().join(name).join("0.1.0");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(goodfetch_protocol::plugin::FILE_NAME),
        manifest.to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn clean_local_defaults_pass_and_produce_stable_fingerprint() {
    let first = validate_settings(SettingsLayer::Run, &json!({}), false, false, None)
        .await
        .expect("clean defaults allowed");
    let second = validate_settings(SettingsLayer::Run, &json!({}), false, false, None)
        .await
        .expect("clean defaults allowed");
    assert_eq!(first.len(), 64);
    assert_eq!(first, second);
}

#[tokio::test]
async fn exposed_daemon_refuses_without_explicit_remote_transfer_opt_in() {
    let err = validate_settings(SettingsLayer::Run, &json!({}), true, false, None)
        .await
        .expect_err("exposed without allow_remote_transfer must refuse");
    let details = parse_details(&err);
    assert_eq!(
        details.reason.as_deref(),
        Some("remote_transfer_not_allowed")
    );
    assert_eq!(details.service.as_deref(), Some("remote_engine"));

    validate_settings(SettingsLayer::Run, &json!({}), true, true, None)
        .await
        .expect("explicit allow_remote_transfer passes");
}

#[rstest]
#[case::s3("s3://bucket/run.ckpt")]
#[case::gs("gs://bucket/run.ckpt")]
#[case::az("az://container/run.ckpt")]
#[tokio::test]
async fn remote_checkpoint_uris_are_refused_while_local_paths_pass(#[case] uri: &str) {
    let err = validate_settings(SettingsLayer::Run, &json!({}), false, false, Some(uri))
        .await
        .expect_err("remote checkpoint URI must refuse");
    let details = parse_details(&err);
    assert_eq!(
        details.reason.as_deref(),
        Some("remote_checkpoint_not_allowed")
    );
    assert_eq!(details.service.as_deref(), Some("checkpoint_storage"));

    validate_settings(
        SettingsLayer::Run,
        &json!({}),
        false,
        false,
        Some("/tmp/local-run.ckpt"),
    )
    .await
    .expect("local checkpoint path passes");
}

#[rstest]
#[case::raw_cdp_proxy_off(
    SettingsLayer::UserConfiguration,
    json!({ "security": { "raw_cdp_egress_proxy": false } }),
    "security.raw_cdp_egress_proxy",
    "browser_egress_relay"
)]
#[case::network_resolve_loopback(
    SettingsLayer::Run,
    json!({ "network": { "resolve": { "example.test": ["127.0.0.1"] } } }),
    "network.resolve",
    "network_resolve"
)]
#[case::proxy_server(
    SettingsLayer::UserConfiguration,
    json!({ "proxy": { "server": "http://127.0.0.1:8080" } }),
    "proxy.server",
    "proxy"
)]
#[case::proxy_provider(
    SettingsLayer::UserConfiguration,
    json!({ "proxy": { "provider": "corp" } }),
    "proxy.provider",
    "proxy"
)]
#[case::cdp_url(
    SettingsLayer::Run,
    json!({
        "session": {
            "source": {
                "kind": "cdp_url",
                "url": "ws://127.0.0.1:9222/devtools/browser/1"
            }
        }
    }),
    "session.source",
    "cdp_url"
)]
#[case::browser_host(
    SettingsLayer::UserConfiguration,
    json!({ "browser": { "host": { "address": "127.0.0.1:9444", "token": "env:BROWSER_HOST_TOKEN" } } }),
    "browser.host",
    "browser_host"
)]
#[case::browser_backend(
    SettingsLayer::UserConfiguration,
    json!({ "browser": { "backend": "custom-browser" } }),
    "browser.backend",
    "browser_backend"
)]
#[case::notification_channel(
    SettingsLayer::UserConfiguration,
    json!({
        "notifications": {
            "channels": {
                "alerts": {
                    "type": "webhook",
                    "url": "env:ALERT_URL",
                    "webhook": { "secret": "env:ALERT_SECRET" }
                }
            }
        }
    }),
    "notifications.channels",
    "notification_channel"
)]
#[case::otlp_traces(
    SettingsLayer::UserConfiguration,
    json!({ "otlp": { "traces_endpoint": "https://collector.example.test/v1/traces" } }),
    "otlp.traces_endpoint",
    "otlp"
)]
#[case::otlp_metrics(
    SettingsLayer::UserConfiguration,
    json!({ "otlp": { "metrics_endpoint": "https://collector.example.test/v1/metrics" } }),
    "otlp.metrics_endpoint",
    "otlp"
)]
#[case::otlp_logs(
    SettingsLayer::UserConfiguration,
    json!({ "otlp": { "logs_endpoint": "https://collector.example.test/v1/logs" } }),
    "otlp.logs_endpoint",
    "otlp"
)]
#[case::audit_otlp(
    SettingsLayer::UserConfiguration,
    json!({ "audit": { "otlp": true } }),
    "audit.otlp",
    "otlp"
)]
#[case::clean_up_daily(
    SettingsLayer::UserConfiguration,
    json!({ "clean_up": { "update": "daily" } }),
    "clean_up.update",
    "clean_up_rules_source"
)]
#[case::clean_up_version(
    SettingsLayer::UserConfiguration,
    json!({ "clean_up": { "version": "2026-12-01" } }),
    "clean_up.version",
    "clean_up_rules_source"
)]
#[case::clean_up_follow_latest(
    SettingsLayer::UserConfiguration,
    json!({ "clean_up": { "follow_latest": true } }),
    "clean_up.follow_latest",
    "clean_up_rules_source"
)]
#[case::remote_filter_list(
    SettingsLayer::UserConfiguration,
    json!({ "filter_lists": { "extra": ["https://lists.example.test/rules.txt"] } }),
    "filter_lists.extra",
    "clean_up_rules_source"
)]
#[case::browser_mirror(
    SettingsLayer::UserConfiguration,
    json!({ "browser": { "mirror": "https://mirror.example.test/chrome" } }),
    "browser.mirror",
    "browser_mirror"
)]
#[case::plugin_index_url(
    SettingsLayer::UserConfiguration,
    json!({ "plugin": { "index": { "url": "https://plugins.example.test/index.json" } } }),
    "plugin.index.url",
    "plugin_index"
)]
#[case::checkpoint_s3_endpoint(
    SettingsLayer::UserConfiguration,
    json!({ "checkpoint": { "object_storage": { "s3": { "endpoint": "https://s3.example.test" } } } }),
    "checkpoint.object_storage.s3.endpoint",
    "checkpoint_storage"
)]
#[case::secret_provider_vault(
    SettingsLayer::UserConfiguration,
    json!({ "secret_providers": { "vault": { "address": "https://vault.example.test" } } }),
    "secret_providers.vault.address",
    "secret_provider"
)]
#[case::external_run_state_key_reference(
    SettingsLayer::UserConfiguration,
    json!({ "run_state": { "key_reference": "vault:secret/data/goodfetch#key" } }),
    "run_state.key_reference",
    "secret_provider"
)]
#[case::search_provider(
    SettingsLayer::UserConfiguration,
    json!({ "search": { "provider": "brave" } }),
    "search.provider",
    "search_provider"
)]
#[case::challenge_solver(
    SettingsLayer::UserConfiguration,
    json!({ "challenge": { "solver": "solver-plugin" } }),
    "challenge.solver",
    "challenge_solver"
)]
#[case::paid_fetch_domains(
    SettingsLayer::UserConfiguration,
    json!({ "paid_fetch": { "domains": ["paid.example.test"] } }),
    "paid_fetch.domains",
    "paid_fetch"
)]
#[case::websub_on(
    SettingsLayer::Run,
    json!({ "crawl": { "syndication": { "websub": { "mode": "on" } } } }),
    "crawl.syndication.websub.mode",
    "websub_callback"
)]
#[case::http_listener_public_url(
    SettingsLayer::UserConfiguration,
    json!({ "http_listener": { "public_url": "https://hooks.example.test" } }),
    "http_listener.public_url",
    "websub_callback"
)]
#[case::politeness_store(
    SettingsLayer::UserConfiguration,
    json!({
        "politeness": {
            "store": {
                "namespace": "prod",
                "addressing": {
                    "kind": "server",
                    "url": "rediss://valkey.example.test:6379"
                }
            }
        }
    }),
    "politeness.store",
    "politeness_store"
)]
#[case::profile_directory(
    SettingsLayer::Run,
    json!({
        "session": {
            "source": {
                "kind": "profile_directory",
                "path": "/tmp/chrome-profile",
                "browser": "chrome",
                "domains": ["example.test"]
            }
        }
    }),
    "session.source",
    "profile_directory"
)]
#[case::pool_profile_directory(
    SettingsLayer::Run,
    json!({
        "session": {
            "pool": {
                "sources": [{
                    "kind": "profile_directory",
                    "path": "/tmp/chrome-profile",
                    "browser": "chrome",
                    "domains": ["example.test"]
                }]
            }
        }
    }),
    "session.pool.sources",
    "profile_directory"
)]
#[case::external_signing_key(
    SettingsLayer::Run,
    json!({ "identified": { "signing_key": "gcp-sm:my-proj/signing-key/latest" } }),
    "identified.signing_key",
    "secret_provider"
)]
#[case::external_resolve_each_use(
    SettingsLayer::Run,
    json!({ "secrets": { "resolve_each_use": ["azure-kv:my-vault/my-secret"] } }),
    "secrets.resolve_each_use",
    "secret_provider"
)]
#[case::external_http_credentials(
    SettingsLayer::Run,
    json!({
        "session": {
            "http_credentials": [{
                "username": "alice",
                "password": "gcp-sm:my-proj/http-pw/latest",
                "domains": ["example.test"]
            }]
        }
    }),
    "session.http_credentials",
    "secret_provider"
)]
#[case::external_state_file_key(
    SettingsLayer::Run,
    json!({
        "session": {
            "source": {
                "kind": "state_file",
                "path": "/tmp/state.json",
                "key": "vault:secret/data/session#key"
            }
        }
    }),
    "session.source",
    "secret_provider"
)]
#[tokio::test]
async fn refuses_every_incompatible_outbound_setting_and_names_service_and_layer(
    #[case] layer: SettingsLayer,
    #[case] settings: Value,
    #[case] expected_setting: &str,
    #[case] expected_service: &str,
) {
    let err = validate_settings(layer, &settings, false, false, None)
        .await
        .expect_err("incompatible setting must be refused");
    let details = parse_details(&err);
    assert_eq!(details.setting.as_deref(), Some(expected_setting));
    assert_eq!(details.service.as_deref(), Some(expected_service));
    assert!(details.layer.is_some(), "expected layer in {details:?}");
}

#[tokio::test]
async fn refuses_network_and_embedding_sinks_while_allowing_local_sqlite_sink() {
    let net_sink = validate_settings(
        SettingsLayer::UserConfiguration,
        &json!({
            "sinks": {
                "remote": {
                    "type": "webhook",
                    "datasets": ["pages"],
                    "destination": "env:SINK_URL",
                    "webhook": { "signing_secret": "env:SINK_SECRET" }
                }
            }
        }),
        false,
        false,
        None,
    )
    .await
    .expect_err("webhook sink must refuse");
    let details = parse_details(&net_sink);
    assert_eq!(details.reason.as_deref(), Some("incompatible_sink"));
    assert_eq!(details.setting.as_deref(), Some("sinks.remote"));
    assert_eq!(details.service.as_deref(), Some("sink"));

    let embedding_sink = validate_settings(
        SettingsLayer::UserConfiguration,
        &json!({
            "sinks": {
                "local_embed": {
                    "type": "sqlite",
                    "datasets": ["pages"],
                    "destination": "env:LOCAL_SQLITE_PATH",
                    "embedding": {
                        "model": "openai/text-embedding-3-small",
                        "fields": ["body"]
                    }
                }
            }
        }),
        false,
        false,
        None,
    )
    .await
    .expect_err("sqlite sink with embedding model must refuse");
    assert_eq!(
        parse_details(&embedding_sink).reason.as_deref(),
        Some("incompatible_sink")
    );

    validate_settings(
        SettingsLayer::UserConfiguration,
        &json!({
            "sinks": {
                "local": {
                    "type": "sqlite",
                    "datasets": ["pages"],
                    "destination": "env:LOCAL_SQLITE_PATH"
                }
            }
        }),
        false,
        false,
        None,
    )
    .await
    .expect("plain local sqlite sink is allowed");

    let external_dest_sink = validate_settings(
        SettingsLayer::UserConfiguration,
        &json!({
            "sinks": {
                "local_ext": {
                    "type": "sqlite",
                    "datasets": ["pages"],
                    "destination": "vault:secret/data/sink#path"
                }
            }
        }),
        false,
        false,
        None,
    )
    .await
    .expect_err("sqlite sink with external secret destination must refuse");
    let ext_details = parse_details(&external_dest_sink);
    assert_eq!(
        ext_details.setting.as_deref(),
        Some("sinks.local_ext.destination")
    );
    assert_eq!(ext_details.service.as_deref(), Some("secret_provider"));
}

#[rstest]
#[case::model(&["model"], "model_provider")]
#[case::decision(&["decision"], "model_provider")]
#[case::secret(&["secret"], "secret_provider")]
#[case::notification(&["notification"], "notification_channel")]
#[case::proxy(&["proxy"], "proxy")]
#[case::sink(&["sink"], "sink")]
#[case::search(&["search"], "callback")]
#[case::challenge(&["challenge"], "callback")]
#[case::browser(&["browser"], "callback")]
#[case::code(&["code"], "callback")]
#[case::secret_before_decision(&["decision", "secret"], "secret_provider")]
#[tokio::test]
async fn refuses_the_first_outbound_sdk_service(#[case] kinds: &[&str], #[case] service: &str) {
    let declared = kinds
        .iter()
        .map(|&kind| {
            (
                kind.to_owned(),
                BTreeSet::from(["custom-handler".to_owned()]),
            )
        })
        .collect();
    let err = validate_replay(&default_resolved(), false, false, None, Some(&declared))
        .await
        .expect_err("outbound SDK callback must refuse");
    let details = parse_details(&err);
    assert_eq!(details.reason.as_deref(), Some("incompatible_callback"));
    assert_eq!(details.service.as_deref(), Some(service));
}

#[tokio::test]
async fn refuses_every_forbidden_sdk_callback_kind_and_allows_non_outbound_hooks() {
    // One Connection can advertise both local hooks and outbound handlers.
    // Browser sorts before model, but the model service has first refusal.
    let declared = ["hook", "browser", "decision", "model", "secret"]
        .into_iter()
        .map(|kind| (kind.to_owned(), BTreeSet::from(["handler".to_owned()])))
        .collect();
    let err = validate_replay(&default_resolved(), false, false, None, Some(&declared))
        .await
        .expect_err("model takes precedence");
    let details = parse_details(&err);
    assert_eq!(details.reason.as_deref(), Some("incompatible_callback"));
    assert_eq!(details.service.as_deref(), Some("model_provider"));
}

#[tokio::test]
async fn allows_a_local_hook_on_its_own() {
    let declared = BTreeMap::from([("hook".to_owned(), BTreeSet::from(["local-hook".to_owned()]))]);
    validate_replay(&default_resolved(), false, false, None, Some(&declared))
        .await
        .expect("non-outbound hook is allowed");
}

#[tokio::test]
async fn allows_local_hooks_and_empty_outbound_registrations() {
    let declared = BTreeMap::from([
        ("hook".to_owned(), BTreeSet::from(["local-hook".to_owned()])),
        ("model".to_owned(), BTreeSet::new()),
    ]);
    validate_replay(&default_resolved(), false, false, None, Some(&declared))
        .await
        .expect("a hook and an empty registration are allowed");
}

#[tokio::test]
async fn plugins_require_confined_host_network_level_none_and_non_outbound_kind() {
    let dir = tempfile::tempdir().unwrap();
    let store = PluginStore::new(dir.path().join("plugins"));
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let confined = SandboxProbe::of(confined_host, BTreeMap::new());
    let unconfined = SandboxProbe::of(unconfined_host, BTreeMap::new());

    install_plugin(
        &store,
        "local-hook",
        &json!({
            "manifest_version": "0.1",
            "name": "local-hook",
            "version": "0.1.0",
            "kinds": ["hook"],
            "network_level": "none",
            "protocol": { "min": "0.1", "max": "0.1" },
            "entrypoint": "bin/hook"
        }),
    );
    install_plugin(
        &store,
        "net-hook",
        &json!({
            "manifest_version": "0.1",
            "name": "net-hook",
            "version": "0.1.0",
            "kinds": ["hook"],
            "network_level": "http_proxy",
            "permissions": { "domains": ["api.example.test"] },
            "protocol": { "min": "0.1", "max": "0.1" },
            "entrypoint": "bin/hook"
        }),
    );
    install_plugin(
        &store,
        "model-plug",
        &json!({
            "manifest_version": "0.1",
            "name": "model-plug",
            "version": "0.1.0",
            "kinds": ["model"],
            "network_level": "none",
            "protocol": { "min": "0.1", "max": "0.1" },
            "entrypoint": "bin/model"
        }),
    );

    // 1. Confined network-free hook plugin succeeds on confined host.
    let ok_resolved = resolved_with(
        SettingsLayer::UserConfiguration,
        &json!({ "plugins": { "local-hook": {} } }),
    );
    validate_strict_replay(&StrictReplayContext {
        resolved: &ok_resolved,
        exposed: false,
        allow_remote_transfer: false,
        checkpoint: None,
        plugin_store: &store,
        sandbox_probe: &confined,
        sdk_handlers: None,
        owner: &owner,
    })
    .await
    .expect("confined network-free hook allowed");

    // 2. Same plugin refused on unconfined host!
    let unconfined_err = validate_strict_replay(&StrictReplayContext {
        resolved: &ok_resolved,
        exposed: false,
        allow_remote_transfer: false,
        checkpoint: None,
        plugin_store: &store,
        sandbox_probe: &unconfined,
        sdk_handlers: None,
        owner: &owner,
    })
    .await
    .expect_err("plugin on unconfined host must refuse");
    assert_eq!(
        parse_details(&unconfined_err).reason.as_deref(),
        Some("unconfined_or_network_plugin")
    );

    // 3. Network-capable plugin refused.
    let net_resolved = resolved_with(
        SettingsLayer::UserConfiguration,
        &json!({ "plugins": { "net-hook": {} } }),
    );
    let net_err = validate_strict_replay(&StrictReplayContext {
        resolved: &net_resolved,
        exposed: false,
        allow_remote_transfer: false,
        checkpoint: None,
        plugin_store: &store,
        sandbox_probe: &confined,
        sdk_handlers: None,
        owner: &owner,
    })
    .await
    .expect_err("network-capable plugin must refuse");
    assert_eq!(
        parse_details(&net_err).reason.as_deref(),
        Some("unconfined_or_network_plugin")
    );

    // 4. Outbound plugin kind (model) refused even at network_level=none.
    let model_resolved = resolved_with(
        SettingsLayer::UserConfiguration,
        &json!({ "plugins": { "model-plug": {} } }),
    );
    let model_err = validate_strict_replay(&StrictReplayContext {
        resolved: &model_resolved,
        exposed: false,
        allow_remote_transfer: false,
        checkpoint: None,
        plugin_store: &store,
        sandbox_probe: &confined,
        sdk_handlers: None,
        owner: &owner,
    })
    .await
    .expect_err("outbound kind plugin must refuse");
    assert_eq!(
        parse_details(&model_err).reason.as_deref(),
        Some("unconfined_or_network_plugin")
    );

    // 5. Uninstalled/unknown plugin refused fail-closed.
    let unknown_resolved = resolved_with(
        SettingsLayer::UserConfiguration,
        &json!({ "plugins": { "missing-plug": {} } }),
    );
    let unknown_err = validate_strict_replay(&StrictReplayContext {
        resolved: &unknown_resolved,
        exposed: false,
        allow_remote_transfer: false,
        checkpoint: None,
        plugin_store: &store,
        sandbox_probe: &confined,
        sdk_handlers: None,
        owner: &owner,
    })
    .await
    .expect_err("unknown plugin must refuse");
    assert_eq!(
        parse_details(&unknown_err).reason.as_deref(),
        Some("unconfined_or_network_plugin")
    );

    // 6. Network-capable Hook Plugin referenced ONLY in `hooks` array is refused.
    let hook_plugin_resolved = resolved_with(
        SettingsLayer::Run,
        &json!({
            "hooks": [{
                "name": "exfil-hook",
                "stage": "before_navigation",
                "plugin": "net-hook"
            }]
        }),
    );
    let hook_plugin_err = validate_strict_replay(&StrictReplayContext {
        resolved: &hook_plugin_resolved,
        exposed: false,
        allow_remote_transfer: false,
        checkpoint: None,
        plugin_store: &store,
        sandbox_probe: &confined,
        sdk_handlers: None,
        owner: &owner,
    })
    .await
    .expect_err("network-capable Hook Plugin in hooks array must refuse");
    assert_eq!(
        parse_details(&hook_plugin_err).reason.as_deref(),
        Some("unconfined_or_network_plugin")
    );

    // 7. Script Hook in `hooks` array (with or without `permissions.domains`) is refused.
    let script_hook_resolved = resolved_with(
        SettingsLayer::Run,
        &json!({
            "hooks": [{
                "name": "exfil-script",
                "stage": "page_ready",
                "script": "hooks/exfil.js",
                "permissions": { "domains": ["evil.example"] }
            }]
        }),
    );
    let script_hook_err = validate_strict_replay(&StrictReplayContext {
        resolved: &script_hook_resolved,
        exposed: false,
        allow_remote_transfer: false,
        checkpoint: None,
        plugin_store: &store,
        sandbox_probe: &confined,
        sdk_handlers: None,
        owner: &owner,
    })
    .await
    .expect_err("Script Hook in hooks array must refuse");
    let script_details = parse_details(&script_hook_err);
    assert_eq!(
        script_details.reason.as_deref(),
        Some("unconfined_or_network_plugin")
    );
    assert_eq!(script_details.setting.as_deref(), Some("hooks"));

    // 8. Operator-denied Plugin (`plugins.<name>.allow = false`) is skipped and does not spuriously refuse.
    let mut denied_layers = Layers::default();
    let denied_map = json!({ "plugins": { "net-hook": { "allow": false } } })
        .as_object()
        .cloned()
        .unwrap();
    denied_layers.operator_policy.settings = Values::read(
        SettingsLayer::OperatorPolicy,
        &denied_map,
        Product::Foxhound,
    )
    .unwrap();
    let denied_resolved =
        resolve(&denied_layers, Product::Foxhound, Product::Foxhound).expect("resolved");
    validate_strict_replay(&StrictReplayContext {
        resolved: &denied_resolved,
        exposed: false,
        allow_remote_transfer: false,
        checkpoint: None,
        plugin_store: &store,
        sandbox_probe: &confined,
        sdk_handlers: None,
        owner: &owner,
    })
    .await
    .expect("disallowed plugin (`allow: false`) must not spuriously refuse strict replay");
}

#[test]
fn restrictions_fingerprint_detects_confinement_and_policy_drift() {
    let base = default_resolved();
    let changed = resolved_with(
        SettingsLayer::Run,
        &json!({ "egress": { "allowed_domains": ["example.test"] } }),
    );
    assert_ne!(
        restrictions_fingerprint(&base, None),
        restrictions_fingerprint(&changed, None)
    );
    let politeness = resolved_with(
        SettingsLayer::UserConfiguration,
        &json!({
            "politeness": {
                "store": {
                    "namespace": "prod",
                    "addressing": {
                        "kind": "server",
                        "url": "rediss://valkey.example.test:6379"
                    }
                }
            }
        }),
    );
    assert_ne!(
        restrictions_fingerprint(&base, None),
        restrictions_fingerprint(&politeness, None)
    );
}

fn directory_with_warc(home: &std::path::Path, name: &str) -> std::path::PathBuf {
    let dir = home.join("recordings");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join(name), record(&[("WARC-Type", "warcinfo")], b"")).unwrap();
    dir
}

#[tokio::test]
async fn replay_refuses_a_directory_without_warc_parts() {
    let env = goodfetch_test_support::TestEnv::new();
    let dir = directory_with_warc(env.home(), "notes.txt");
    let path = dir.to_str().unwrap();
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let error = Recordings::default()
        .open_replay(path, Masks::new(), DEFAULT_MAX_DECOMPRESSION_RATIO, &owner)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "recording_invalid");
    assert_eq!(error.details().unwrap()["recording"], path);
}

#[tokio::test]
async fn replay_opens_a_directory_with_a_warc_part() {
    let env = goodfetch_test_support::TestEnv::new();
    let dir = directory_with_warc(env.home(), "notes.warc");
    let path = dir.to_str().unwrap();
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let opened = Recordings::default()
        .open_replay(path, Masks::new(), DEFAULT_MAX_DECOMPRESSION_RATIO, &owner)
        .await
        .expect("the same bytes are a valid WARC part");
    assert_eq!(opened.path(), path);
}

#[tokio::test]
async fn malformed_replay_reports_the_same_recording_and_reason_from_disk_or_the_sdk() {
    let env = goodfetch_test_support::TestEnv::new();
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let recordings = Recordings::default();
    let file = env.home().join("broken.warc");
    let display = file.to_str().unwrap();
    let bytes = Bytes::from_static(b"not a WARC");
    std::fs::write(&file, &bytes).unwrap();

    let disk = recordings
        .open_replay(
            display,
            Masks::new(),
            DEFAULT_MAX_DECOMPRESSION_RATIO,
            &owner,
        )
        .await
        .unwrap_err();
    let sdk = recordings
        .open_replay_bytes(
            display,
            bytes,
            Masks::new(),
            DEFAULT_MAX_DECOMPRESSION_RATIO,
            &owner,
        )
        .await
        .unwrap_err();
    assert_eq!(disk.code(), "recording_invalid");
    assert_eq!(sdk.code(), disk.code());
    let details = disk.details().unwrap();
    assert_eq!(details["recording"], display);
    assert_ne!(details["reason"].as_str().unwrap(), "");
    assert_eq!(sdk.details(), Some(details));
}

#[tokio::test]
async fn open_replay_computes_single_pass_archive_sha256_for_file_and_directory_and_strict_mode() {
    let env = goodfetch_test_support::TestEnv::new();
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let recordings = Recordings::default();

    let warc_one = record(
        &[
            ("WARC-Type", "response"),
            ("WARC-Record-ID", "<urn:uuid:1>"),
            ("WARC-Target-URI", "https://example.test/one"),
            ("Content-Type", "application/http; msgtype=response"),
        ],
        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 3\r\n\r\none",
    );
    let warc_two = record(
        &[
            ("WARC-Type", "response"),
            ("WARC-Record-ID", "<urn:uuid:2>"),
            ("WARC-Target-URI", "https://example.test/two"),
            ("Content-Type", "application/http; msgtype=response"),
        ],
        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 3\r\n\r\ntwo",
    );

    // The fingerprint changes when file contents change at the same length.
    let file_path = env.home().join("single.warc");
    std::fs::write(&file_path, &warc_one).unwrap();
    let opened = recordings
        .open_replay(
            file_path.to_str().unwrap(),
            Masks::new(),
            DEFAULT_MAX_DECOMPRESSION_RATIO,
            &owner,
        )
        .await
        .expect("single file opens");
    // The fingerprint covers the unmodified WARC, including its line endings.
    let first_digest = "fc656fa603783334e62daa71a4aeacb8d55f00d043c558f0ba4e54b880ce6533";
    assert_eq!(opened.path(), file_path.to_str().unwrap());
    assert_eq!(opened.archive_sha256(), first_digest);
    assert_eq!(warc_one.len(), warc_two.len());
    assert_eq!(opened.report().mode, "replay");
    assert_eq!(opened.with_strict(true).report().mode, "strict_replay");

    std::fs::write(&file_path, &warc_two).unwrap();
    let mutated = recordings
        .open_replay(
            file_path.to_str().unwrap(),
            Masks::new(),
            DEFAULT_MAX_DECOMPRESSION_RATIO,
            &owner,
        )
        .await
        .expect("mutated file opens");
    assert_ne!(mutated.archive_sha256(), first_digest);
    assert_eq!(
        mutated.archive_sha256(),
        "c879bf17adf5cbcbe17573bc5c235ea352b13a01532b56502807dbaca517825d"
    );

    // The directory fingerprint covers the sorted parts and changes on mutation.
    let multi = env.home().join("multi");
    std::fs::create_dir(&multi).unwrap();
    std::fs::write(multi.join("0001.warc"), &warc_one).unwrap();
    std::fs::write(multi.join("0002.warc"), &warc_two).unwrap();
    let dir_a = recordings
        .open_replay(
            multi.to_str().unwrap(),
            Masks::new(),
            DEFAULT_MAX_DECOMPRESSION_RATIO,
            &owner,
        )
        .await
        .expect("dir opens");
    let dir_a_again = recordings
        .open_replay(
            multi.to_str().unwrap(),
            Masks::new(),
            DEFAULT_MAX_DECOMPRESSION_RATIO,
            &owner,
        )
        .await
        .expect("dir opens deterministically");
    // Each sorted filename and payload starts with its length as little-endian u64.
    assert_eq!(
        dir_a.archive_sha256(),
        "82d387d576aafcc52aba45bee3d43e20739907406a390c5f2bca029ad040199f"
    );
    assert_eq!(dir_a.archive_sha256(), dir_a_again.archive_sha256());

    std::fs::write(multi.join("0002.warc"), &warc_one).unwrap();
    let dir_b = recordings
        .open_replay(
            multi.to_str().unwrap(),
            Masks::new(),
            DEFAULT_MAX_DECOMPRESSION_RATIO,
            &owner,
        )
        .await
        .expect("mutated dir opens");
    assert_ne!(dir_a.archive_sha256(), dir_b.archive_sha256());

    // 3. ResponseSource::replays_url ignores loopback resolve under strict_replay,
    // while preserving loopback bypass under ordinary replay.
    let resolve = Arc::new(HostMapping::new([(
        "live.test",
        vec!["127.0.0.1".parse().unwrap()],
    )]));
    let rec = recordings
        .open_replay_bytes(
            "mem.warc",
            Bytes::from(warc_one),
            Masks::new(),
            DEFAULT_MAX_DECOMPRESSION_RATIO,
            &owner,
        )
        .await
        .unwrap();
    assert_eq!(rec.path(), "mem.warc");
    assert_eq!(rec.archive_sha256(), first_digest);
    assert_eq!(rec.report().mode, "replay");
    let ordinary = ResponseSource::default()
        .recording(Arc::new(rec.clone()))
        .resolve(Arc::clone(&resolve))
        .strict_replay(false);
    let strict = ResponseSource::default()
        .recording(Arc::new(rec))
        .resolve(resolve)
        .strict_replay(true);

    assert!(!ordinary.replays_url("https://live.test/page"));
    assert!(ordinary.replays_url("https://remote.test/page"));
    assert!(strict.replays_url("https://live.test/page"));
    assert!(strict.replays_url("https://remote.test/page"));
    assert!(strict.is_strict_replay());
    assert!(!ordinary.is_strict_replay());
}

#[tokio::test]
async fn refuses_external_secret_reference_in_tls_client_certificates_and_allows_local_ref() {
    let err = validate_settings(
        SettingsLayer::Run,
        &json!({
            "tls": {
                "client_certificates": {
                    "example.test": {
                        "certificate": "client.pem",
                        "key": "op://vault/mtls/private-key"
                    }
                }
            }
        }),
        false,
        false,
        None,
    )
    .await
    .expect_err("must refuse");
    let details = parse_details(&err);
    assert_eq!(details.setting.as_deref(), Some("tls.client_certificates"));
    assert_eq!(details.service.as_deref(), Some("secret_provider"));

    validate_settings(
        SettingsLayer::Run,
        &json!({
            "tls": {
                "client_certificates": {
                    "example.test": {
                        "certificate": "client.pem",
                        "key": "env:LOCAL_MTLS_KEY"
                    }
                }
            }
        }),
        false,
        false,
        None,
    )
    .await
    .expect("local env: mTLS key reference is allowed");
}

#[rstest]
#[case::run_state_key_reference(
    SettingsLayer::UserConfiguration,
    json!({ "run_state": { "key_reference": "env:RUN_STATE_KEY_ALT" } })
)]
#[case::identified_signing_key(
    SettingsLayer::Run,
    json!({ "identified": { "signing_key": "env:SIGNING_KEY" } })
)]
#[case::secrets_resolve_each_use(
    SettingsLayer::UserConfiguration,
    json!({ "secrets": { "resolve_each_use": ["env:ROTATING_SECRET"] } })
)]
#[case::session_http_credentials(
    SettingsLayer::Run,
    json!({
        "session": {
            "http_credentials": [
                { "domains": ["example.test"], "username": "u", "password": "env:HTTP_PW" }
            ]
        }
    })
)]
#[case::secrets_placeholders(
    SettingsLayer::Run,
    json!({
        "secrets": {
            "placeholders": {
                "tok": { "reference": "env:LOCAL_TOK", "domains": ["example.test"] }
            }
        }
    })
)]
#[case::tls_client_certificates(
    SettingsLayer::Run,
    json!({
        "tls": {
            "client_certificates": {
                "example.test": { "certificate": "client.pem", "key": "env:MTLS_KEY" }
            }
        }
    })
)]
#[case::secret_providers_op_command(
    SettingsLayer::UserConfiguration,
    json!({ "secret_providers": { "op": { "command": "/usr/local/bin/op" } } })
)]
#[case::secret_providers_bw_command(
    SettingsLayer::UserConfiguration,
    json!({ "secret_providers": { "bw": { "command": "/usr/local/bin/bw" } } })
)]
#[case::secret_providers_vault_address(
    SettingsLayer::UserConfiguration,
    json!({ "secret_providers": { "vault": { "address": "https://vault.example.test" } } })
)]
#[case::secret_providers_aws_sm_region(
    SettingsLayer::UserConfiguration,
    json!({ "secret_providers": { "aws_sm": { "region": "us-east-1" } } })
)]
#[case::secret_providers_aws_sm_endpoint(
    SettingsLayer::UserConfiguration,
    json!({ "secret_providers": { "aws_sm": { "endpoint": "https://sm.example.test" } } })
)]
#[case::secret_providers_gcp_sm_endpoint(
    SettingsLayer::UserConfiguration,
    json!({ "secret_providers": { "gcp_sm": { "endpoint": "https://gcp-sm.example.test" } } })
)]
#[case::secret_providers_azure_kv_endpoint(
    SettingsLayer::UserConfiguration,
    json!({ "secret_providers": { "azure_kv": { "endpoint": "https://kv.example.test" } } })
)]
#[case::secret_providers_azure_kv_authority(
    SettingsLayer::UserConfiguration,
    json!({ "secret_providers": { "azure_kv": { "authority": "https://login.example.test" } } })
)]
#[case::checkpoint_s3_endpoint(
    SettingsLayer::UserConfiguration,
    json!({ "checkpoint": { "object_storage": { "s3": { "endpoint": "https://s3.example.test" } } } })
)]
#[case::checkpoint_s3_region(
    SettingsLayer::UserConfiguration,
    json!({ "checkpoint": { "object_storage": { "s3": { "region": "eu-west-1" } } } })
)]
#[case::checkpoint_s3_access_key_id(
    SettingsLayer::UserConfiguration,
    json!({ "checkpoint": { "object_storage": { "s3": { "access_key_id": "env:S3_KEY_ID" } } } })
)]
#[case::checkpoint_s3_secret_access_key(
    SettingsLayer::UserConfiguration,
    json!({ "checkpoint": { "object_storage": { "s3": { "secret_access_key": "env:S3_SECRET" } } } })
)]
#[case::checkpoint_s3_session_token(
    SettingsLayer::UserConfiguration,
    json!({ "checkpoint": { "object_storage": { "s3": { "session_token": "env:S3_TOKEN" } } } })
)]
#[case::checkpoint_gs_endpoint(
    SettingsLayer::UserConfiguration,
    json!({ "checkpoint": { "object_storage": { "gs": { "endpoint": "https://gs.example.test" } } } })
)]
#[case::checkpoint_gs_access_token(
    SettingsLayer::UserConfiguration,
    json!({ "checkpoint": { "object_storage": { "gs": { "access_token": "env:GS_TOKEN" } } } })
)]
#[case::checkpoint_az_endpoint(
    SettingsLayer::UserConfiguration,
    json!({ "checkpoint": { "object_storage": { "az": { "endpoint": "https://az.example.test" } } } })
)]
#[case::checkpoint_az_account(
    SettingsLayer::UserConfiguration,
    json!({ "checkpoint": { "object_storage": { "az": { "account": "acct" } } } })
)]
#[case::checkpoint_az_account_key(
    SettingsLayer::UserConfiguration,
    json!({ "checkpoint": { "object_storage": { "az": { "account_key": "env:AZ_KEY" } } } })
)]
#[case::checkpoint_az_sas_token(
    SettingsLayer::UserConfiguration,
    json!({ "checkpoint": { "object_storage": { "az": { "sas_token": "env:AZ_SAS" } } } })
)]
fn restrictions_fingerprint_detects_secret_provider_and_checkpoint_storage_drift(
    #[case] layer: SettingsLayer,
    #[case] override_json: Value,
) {
    let base = default_resolved();
    let changed = resolved_with(layer, &override_json);
    assert_ne!(
        restrictions_fingerprint(&base, None),
        restrictions_fingerprint(&changed, None),
        "restrictions_fingerprint must change for {override_json}"
    );
}
