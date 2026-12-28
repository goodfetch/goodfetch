//! A Run's process Plugins through [`RunPlugins`], on the paused `Clock`
//! and a Plugin store in the test's home.
#![expect(
    clippy::disallowed_methods,
    reason = "tests run on the test Clock and Entropy (ADR 0059) and write the bundle the store reads"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::audit::AuditEntry;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::plugin::approvals::PLUGIN_SECRET_VALUE_RELEASED;
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use serde_json::{Map, Value, json};

use super::{PluginRunRecorder, RunPlugins, SecretStartError, StartError};
use crate::audit::AuditLog;
use crate::clock::Clock;
use crate::entropy::Entropy;
use crate::home::Home;
use crate::mask::Redaction;
use crate::run_state::{RunState, RunStateOptions};
use crate::sandbox_probe::{HostFacts, SandboxProbe, UserNamespace};
use crate::secrets::{Carried, Keychain, Secrets};
use crate::settings::{Layers, Policy, Values, resolve};
use crate::tasks::{BlockingPolicy, TaskOwner};

/// A visibly fake image index digest.
const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000000";

/// A visibly fake value of the variable `TOKEN`.
const TOKEN: &str = "test-token";

/// A host that refuses the user namespace, on a kernel whose Landlock ABI
/// 4 cannot confine a Plugin without one.
fn refusing_host() -> HostFacts {
    HostFacts {
        user_namespace: UserNamespace::Refused(1),
        landlock_abi: 4,
        ..HostFacts::NO_NAMESPACE_NEEDED
    }
}

/// A host that confines a Plugin.
fn confining_host() -> HostFacts {
    HostFacts::NO_NAMESPACE_NEEDED
}

/// Installs the Extractor `scripted` in `home`'s Plugin store, whose
/// manifest values `EXTRACT_TOKEN` from its secret field `token`.
fn install(home: &Home) {
    let bundle = home.plugins().join("scripted").join("1.0.0");
    std::fs::create_dir_all(&bundle).unwrap();
    let manifest = json!({
        "manifest_version": "0.1",
        "name": "scripted",
        "version": "1.0.0",
        "kinds": ["extract"],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": "plugin",
        "network_level": "none",
        "settings_schema": {
            "type": "object",
            "properties": { "token": { "type": "string", "secret": true } },
        },
        "env": { "EXTRACT_TOKEN": "token" },
        "permissions": { "grants": ["secret_value"] },
    });
    std::fs::write(bundle.join("goodfetch-plugin.json"), manifest.to_string()).unwrap();
}

/// The settings `value` gives, an object.
fn object(value: Value) -> Map<String, Value> {
    let Value::Object(map) = value else {
        panic!("settings are an object");
    };
    map
}

/// Starts `scripted`, installed in `home`, under an Operator policy whose
/// `plugins` entry for it is `policy` (none when null), with the run's
/// `token` `env:TOKEN`, on `host`, in an engine whose environment values
/// `TOKEN`: what the start gives, and the Audit log's entries after it.
fn start(
    env: &TestEnv,
    home: &Home,
    policy: &Value,
    host: fn() -> HostFacts,
) -> (Result<(), StartError>, Vec<AuditEntry>) {
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let policy = if policy.is_null() {
        Map::new()
    } else {
        object(json!({ "plugins": { "scripted": policy } }))
    };
    let run =
        object(json!({ "plugins": { "scripted": { "settings": { "token": "env:TOKEN" } } } }));
    let layers = Layers {
        operator_policy: Policy {
            settings: Values::read(SettingsLayer::OperatorPolicy, &policy, Product::Collie)
                .unwrap(),
            ..Policy::default()
        },
        run: Values::read(SettingsLayer::Run, &run, Product::Collie).unwrap(),
        ..Layers::default()
    };
    let resolved = resolve(&layers, Product::Collie, Product::Collie).unwrap();
    let probe = SandboxProbe::of(host, BTreeMap::new());
    let audit = Arc::new(AuditLog::of(home, None, Arc::clone(&owner)));

    let started = goodfetch_test_support::runtime().block_on(async {
        let secrets = Secrets::new(
            Carried {
                environment: BTreeMap::from([(OsString::from("TOKEN"), OsString::from(TOKEN))]),
                keychain: Keychain::absent(),
                home: home.clone(),
                entropy: Entropy::seeded(env.seed()),
            },
            Arc::clone(&audit),
            Arc::clone(&owner),
            Clock::paused(env.start_time()),
        )
        .for_run_under(&resolved, Duration::from_secs(30), Redaction::On);
        let plugins = RunPlugins::new(
            home,
            None,
            Product::Collie,
            RunId::parse("confined").unwrap(),
            (Arc::clone(&owner), Clock::paused(env.start_time())),
        );
        plugins
            .extractor("scripted", Some(&resolved), &secrets, &probe)
            .await
            .map(drop)
    });
    let entries = audit
        .export()
        .unwrap()
        .into_iter()
        .map(|exported| exported.entry)
        .collect();
    (started, entries)
}

/// The code and the details of the refusal `started` holds.
fn refusal(started: Result<(), StartError>) -> (&'static str, Map<String, Value>) {
    match started {
        Ok(()) => ("started", Map::new()),
        Err(StartError::Refused(refusal)) => (
            refusal.code(),
            refusal.details().cloned().unwrap_or_default(),
        ),
        Err(StartError::Secret(_)) => ("a secret did not resolve", Map::new()),
    }
}

/// On a host that cannot confine a Plugin, the start of an allowed Plugin
/// is refused with `confinement_unavailable` before any of its settings is
/// read: the reference of its secret field is never resolved.
///
/// Covers: `story:7-27`, `error:confinement_unavailable`
#[test]
fn a_host_that_cannot_confine_refuses_the_start_before_resolving_a_secret() {
    let env = TestEnv::new();
    let home = Home::new(env.home().to_path_buf());
    install(&home);

    let policy = json!({ "allow": true, "approved": { "secret_values": ["env:TOKEN"] } });
    let (started, entries) = start(&env, &home, &policy, refusing_host);

    assert_eq!(refusal(started).0, "confinement_unavailable");
    assert!(entries.is_empty(), "{entries:?}");
}

/// A store Plugin, which is not first-party, loads only when the Operator
/// policy allows it at the digest it was added at: left out, denied or
/// pinned to another digest, its start is refused with
/// `plugin_not_allowed` naming the reason and the entry that lifts it,
/// before the host is probed.
///
/// Covers: `story:7-16`, `story:7-17`, `error:plugin_not_allowed`
#[rstest]
#[case::left_out(Value::Null, "not_allowed", "allow", None)]
#[case::denied(json!({ "allow": false }), "denied", "allow", None)]
#[case::pinned_elsewhere(
    json!({ "allow": true, "digest": DIGEST }),
    "digest",
    "digest",
    Some(json!(DIGEST))
)]
fn a_plugin_the_policy_does_not_allow_is_refused(
    #[case] policy: Value,
    #[case] reason: &str,
    #[case] entry: &str,
    #[case] pinned: Option<Value>,
) {
    let env = TestEnv::new();
    let home = Home::new(env.home().to_path_buf());
    install(&home);
    let found = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
    std::fs::write(home.plugins().join("scripted").join("1.0.0.digest"), found).unwrap();

    let (started, _) = start(&env, &home, &policy, refusing_host);

    let (code, details) = refusal(started);
    assert_eq!(code, "plugin_not_allowed", "{details:?}");
    assert_eq!(details["reason"], json!(reason));
    assert!(
        details["fix"]
            .as_str()
            .unwrap()
            .contains(&format!("plugins.scripted.{entry}")),
        "{details:?}"
    );
    assert_eq!(details.get("pinned").cloned(), pinned);
    let found = pinned.map(|_| json!(found));
    assert_eq!(details.get("found").cloned(), found);
}

/// A Plugin the policy allows but whose Secret value it has not approved is
/// refused with `plugin_permission_denied`, naming the permission, and the
/// Secret's value is never resolved.
///
/// Covers: `story:7-18`, `story:7-45`, `error:plugin_permission_denied`
#[test]
fn a_secret_value_not_approved_is_refused() {
    let env = TestEnv::new();
    let home = Home::new(env.home().to_path_buf());
    install(&home);

    let (started, entries) = start(&env, &home, &json!({ "allow": true }), confining_host);

    let (code, details) = refusal(started);
    assert_eq!(code, "plugin_permission_denied", "{details:?}");
    assert_eq!(
        details["permission"],
        json!({ "permission": "secret_value", "reference": "env:TOKEN" })
    );
    assert!(
        details["fix"]
            .as_str()
            .unwrap()
            .contains("plugins.scripted.approved")
    );
    assert!(entries.is_empty(), "{entries:?}");
}

/// A Secret's value the policy approved is released into the Plugin's
/// environment, and the release is in the Audit log, naming the Plugin and
/// the reference and never the value.
///
/// Covers: `story:7-18`, `story:7-20`, `story:7-45`
#[test]
fn an_approved_secret_value_released_is_audited() {
    let env = TestEnv::new();
    let home = Home::new(env.home().to_path_buf());
    install(&home);

    let policy = json!({ "allow": true, "approved": { "secret_values": ["env:TOKEN"] } });
    let (_, entries) = start(&env, &home, &policy, confining_host);

    let released: Vec<_> = entries
        .iter()
        .filter(|entry| entry.kind == PLUGIN_SECRET_VALUE_RELEASED.name)
        .collect();
    assert_eq!(released.len(), 1, "{entries:?}");
    assert_eq!(
        released[0].details,
        json!({ "plugin": "scripted", "reference": "env:TOKEN" })
    );
    assert!(!format!("{entries:?}").contains(TOKEN));
}

/// Installs a `notification` Plugin named `name` at `network_level: "direct"`,
/// with an `endpoint` setting and a secret field `aws_secret_access_key`
/// mapped to `AWS_SECRET_ACCESS_KEY`.
fn install_direct_plugin(home: &Home, name: &str) {
    let plugin_dir = home.plugins().join(name);
    let bundle = plugin_dir.join("1.0.0");
    std::fs::create_dir_all(&bundle).unwrap();
    let manifest = json!({
        "manifest_version": "0.1",
        "name": name,
        "version": "1.0.0",
        "kinds": ["notification"],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": "plugin",
        "network_level": "direct",
        "settings_schema": {
            "type": "object",
            "properties": {
                "endpoint": { "type": "string" },
                "aws_secret_access_key": { "type": "string", "secret": true },
            },
        },
        "env": { "AWS_SECRET_ACCESS_KEY": "aws_secret_access_key" },
        "permissions": { "grants": ["secret_value"] },
    });
    std::fs::write(bundle.join("goodfetch-plugin.json"), manifest.to_string()).unwrap();
    std::fs::write(plugin_dir.join("1.0.0.digest"), DIGEST).unwrap();
}

/// Persists a signed Plugin index in `home` registering `name` at [`DIGEST`]
/// with `origin`.
fn write_index_with_origin(
    home: &Home,
    name: &str,
    origin: goodfetch_protocol::plugin::approvals::Origin,
    now: jiff::Timestamp,
) {
    use goodfetch_protocol::plugin::PluginKindName;
    use goodfetch_protocol::plugin::index::{IndexEntry, PluginIndex, SignerIdentity};

    let (signer, trust) = crate::signed_set::SignedSetSigner::for_root(
        "direct-test-key",
        "https://token.actions.githubusercontent.com",
        "https://github.com/goodfetch/goodfetch/.github/workflows/plugin-index-publish.yml@refs/heads/main",
        [0x42; 32],
    );
    let expires_at = now
        .checked_add(jiff::Span::new().hours(24))
        .expect("invariant: valid test expiry");
    let index = PluginIndex {
        version: 1,
        signed_at: now.to_string(),
        expires_at: expires_at.to_string(),
        plugins: vec![IndexEntry {
            name: name.to_owned(),
            reference: format!("ghcr.io/goodfetch/goodfetch-plugin-{name}"),
            digest: DIGEST.to_owned(),
            kinds: vec![PluginKindName::NOTIFICATION],
            signer: SignerIdentity {
                issuer: "https://token.actions.githubusercontent.com".to_owned(),
                workflow:
                    "https://github.com/goodfetch/goodfetch/.github/workflows/release.yml@refs/tags/v1.0.0"
                        .to_owned(),
                repository: "github.com/goodfetch/goodfetch".to_owned(),
            },
            origin,
            conformance: Vec::new(),
        }],
        revocations: Vec::new(),
    };
    let bundle = signer.sign(index).unwrap();
    crate::plugin_index::PluginIndexStore::new(home.plugin_index())
        .apply(bundle, &trust, now)
        .unwrap();
}

/// Reads every recorded [`PluginRun`] row from `state`'s `run_plugins` table in
/// name order, matching `RunReport::plugins`.
async fn read_recorded_plugins(state: &RunState) -> Vec<goodfetch_protocol::run::PluginRun> {
    use goodfetch_protocol::plugin::approvals::Origin;
    use goodfetch_protocol::run::{PluginConfinement, PluginForm, PluginRun};

    state
        .read(|connection| {
            let mut statement = connection.prepare_cached(
                "SELECT name, form, kind, origin, digest, network_level, confinement, confinement_missing \
                 FROM run_plugins ORDER BY name",
            )?;
            let rows = statement
                .query_map([], |row| {
                    let form: String = row.get(1)?;
                    let kind: Option<String> = row.get(2)?;
                    let origin: Option<String> = row.get(3)?;
                    let confinement: String = row.get(6)?;
                    let missing: String = row.get(7)?;
                    Ok(PluginRun {
                        name: row.get(0)?,
                        form: PluginForm::from_stored(&form),
                        kind,
                        origin: origin.as_deref().and_then(Origin::from_stored),
                        digest: row.get(4)?,
                        network_level: row.get(5)?,
                        confinement: PluginConfinement::from_stored(&confinement),
                        confinement_missing: serde_json::from_str(&missing).map_err(|error| {
                            rusqlite::Error::ToSqlConversionFailure(Box::new(error))
                        })?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
        .unwrap()
}

/// Starts a `direct` notification Plugin `name` through [`RunPlugins`] with
/// real [`AuditLog`], [`RunState`]-backed [`PluginRunRecorder`], and [`Places`].
fn start_direct(
    env: &TestEnv,
    home: &Home,
    name: &str,
    operator_policy: Value,
    user_config: Value,
    run_settings: Value,
    env_vars: BTreeMap<OsString, OsString>,
) -> (
    Result<(), StartError>,
    Vec<AuditEntry>,
    Option<Vec<goodfetch_protocol::run::PluginRun>>,
) {
    use goodfetch_confinement::deny_list::Places;

    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let layers = Layers {
        operator_policy: Policy {
            settings: Values::read(
                SettingsLayer::OperatorPolicy,
                &object(operator_policy),
                Product::Collie,
            )
            .unwrap(),
            ..Policy::default()
        },
        user_configuration: Values::read(
            SettingsLayer::UserConfiguration,
            &object(user_config),
            Product::Collie,
        )
        .unwrap(),
        run: Values::read(SettingsLayer::Run, &object(run_settings), Product::Collie).unwrap(),
        ..Layers::default()
    };
    let resolved = resolve(&layers, Product::Collie, Product::Collie).unwrap();
    let probe = SandboxProbe::of(confining_host, BTreeMap::new());
    let audit = Arc::new(AuditLog::of(home, None, Arc::clone(&owner)));
    let places = Arc::new(Places {
        home: env.folder().to_path_buf(),
        goodfetch_home: home.root().to_path_buf(),
        app_data: None,
        local_app_data: None,
    });
    let run_id = RunId::parse("direct-run").unwrap();
    let state_dir = tempfile::tempdir().unwrap();

    let (started, report_plugins) = goodfetch_test_support::runtime().block_on(async {
        let state_owner = TaskOwner::root(BlockingPolicy::Inline);
        let state = RunState::open(
            state_dir.path().join("run.sqlite"),
            &RunStateOptions::default(),
            Vec::new(),
            1,
            &state_owner,
        )
        .await
        .unwrap();
        let secrets = Secrets::new(
            Carried {
                environment: env_vars,
                keychain: Keychain::absent(),
                home: home.clone(),
                entropy: Entropy::seeded(env.seed()),
            },
            Arc::clone(&audit),
            Arc::clone(&owner),
            Clock::paused(env.start_time()),
        )
        .for_run_under(&resolved, Duration::from_secs(30), Redaction::On);
        let plugins = RunPlugins::new(
            home,
            Some(places),
            Product::Collie,
            run_id,
            (Arc::clone(&owner), Clock::paused(env.start_time())),
        )
        .with_audit((*audit).clone())
        .with_run_recorder(PluginRunRecorder::new(state.clone()));
        let started = plugins
            .notification_channel(name, "alerts", Some(&resolved), &secrets, &probe)
            .await
            .map(drop);
        let plugins_list = read_recorded_plugins(&state).await;
        drop(plugins);
        drop(state);
        state_owner.wait().await;
        let report_plugins = (!plugins_list.is_empty()).then_some(plugins_list);
        (started, report_plugins)
    });
    let entries = audit
        .export()
        .unwrap()
        .into_iter()
        .map(|exported| exported.entry)
        .collect();
    (started, entries, report_plugins)
}

/// A third-party Plugin declaring `network_level = "direct"` is refused with
/// `plugin_permission_denied` naming `Permission::Direct` unless Operator
/// policy explicitly approves `direct`.
///
/// Covers: `story:7-56`, `error:plugin_permission_denied`
#[test]
fn a_third_party_direct_plugin_is_refused_unless_operator_policy_approves_direct() {
    let env = TestEnv::new();
    let home = Home::new(env.home().to_path_buf());
    install_direct_plugin(&home, "pager");

    let (started, entries, report_plugins) = start_direct(
        &env,
        &home,
        "pager",
        json!({ "plugins": { "pager": { "allow": true } } }),
        json!({}),
        json!({}),
        BTreeMap::new(),
    );

    let (code, details) = refusal(started);
    assert_eq!(code, "plugin_permission_denied", "{details:?}");
    assert_eq!(details["permission"], json!({ "permission": "direct" }));
    assert!(entries.is_empty(), "{entries:?}");
    assert_eq!(report_plugins, None);
}

/// Every configured destination on a `direct` Plugin is checked under ADR 0017
/// before starting (and before resolving any Secrets): cloud metadata,
/// hostnames resolving to metadata, private addresses under
/// `egress.no_private_endpoints`, and unconfigured Run-layer private hosts for
/// a third-party Plugin all stop the start with `egress_refused`.
///
/// Covers: `story:7-111`, `error:egress_refused`
#[rstest]
#[case::cloud_metadata_literal(
    json!({ "plugins": { "pager": { "allow": true, "approved": { "direct": true } } } }),
    json!({ "plugins": { "pager": { "settings": { "endpoint": "http://169.254.169.254/latest/meta-data", "aws_secret_access_key": "env:AWS_KEY" } } } }),
    json!({}),
)]
#[case::cloud_metadata_postgres(
    json!({ "plugins": { "pager": { "allow": true, "approved": { "direct": true } } } }),
    json!({ "plugins": { "pager": { "settings": { "endpoint": "postgres://user:pass@169.254.169.254:5432/db", "aws_secret_access_key": "env:AWS_KEY" } } } }),
    json!({}),
)]
#[case::resolved_to_cloud_metadata(
    json!({ "plugins": { "pager": { "allow": true, "approved": { "direct": true } } } }),
    json!({
        "network": { "resolve": { "meta.example": ["169.254.169.254"] } },
        "plugins": { "pager": { "settings": { "endpoint": "https://meta.example/hook", "aws_secret_access_key": "env:AWS_KEY" } } },
    }),
    json!({}),
)]
#[case::private_endpoint_under_no_private_endpoints(
    json!({
        "egress": { "no_private_endpoints": true },
        "plugins": { "pager": { "allow": true, "approved": { "direct": true } } },
    }),
    json!({ "plugins": { "pager": { "settings": { "endpoint": "postgres://user:pass@127.0.0.1:5432/db", "aws_secret_access_key": "env:AWS_KEY" } } } }),
    json!({}),
)]
#[case::third_party_run_layer_loopback(
    json!({ "plugins": { "pager": { "allow": true, "approved": { "direct": true } } } }),
    json!({}),
    json!({ "plugins": { "pager": { "settings": { "endpoint": "http://127.0.0.1:8080/hook", "aws_secret_access_key": "env:AWS_KEY" } } } }),
)]
fn a_direct_plugin_with_a_disallowed_destination_stops_the_start_before_secrets(
    #[case] operator_policy: Value,
    #[case] user_config: Value,
    #[case] run_settings: Value,
) {
    let env = TestEnv::new();
    let home = Home::new(env.home().to_path_buf());
    install_direct_plugin(&home, "pager");

    let (started, entries, report_plugins) = start_direct(
        &env,
        &home,
        "pager",
        operator_policy,
        user_config,
        run_settings,
        BTreeMap::from([(OsString::from("AWS_KEY"), OsString::from("fake-aws-secret"))]),
    );

    let (code, details) = refusal(started);
    assert_eq!(code, "egress_refused", "{details:?}");
    assert!(entries.is_empty(), "{entries:?}");
    assert_eq!(report_plugins, None);
}

/// A first-party Plugin declaring `direct` runs by default without Operator
/// policy naming it, receives cloud credentials from the engine as Secrets
/// (audited and masked), and is marked at `direct` in both the Audit log and
/// the Run report.
///
/// Covers: `story:7-56`, `story:7-111`
#[test]
fn a_first_party_direct_plugin_runs_by_default_receives_cloud_credentials_as_secrets_and_is_marked()
{
    use goodfetch_protocol::plugin::approvals::{Origin, PLUGIN_DIRECT_STARTED};
    use goodfetch_protocol::run::PluginRun;

    let env = TestEnv::new();
    let home = Home::new(env.home().to_path_buf());
    install_direct_plugin(&home, "cloud-notify");
    write_index_with_origin(
        &home,
        "cloud-notify",
        Origin::FirstParty,
        jiff::Timestamp::try_from(env.start_time()).unwrap(),
    );

    let cloud_secret = "fake-cloud-credential-value";
    let (started, entries, report_plugins) = start_direct(
        &env,
        &home,
        "cloud-notify",
        json!({}),
        json!({
            "network": { "resolve": { "notify.example": ["93.184.216.34"] } },
            "plugins": {
                "cloud-notify": {
                    "settings": {
                        "endpoint": "https://notify.example/send",
                        "aws_secret_access_key": "env:AWS_SECRET_ACCESS_KEY",
                    }
                }
            }
        }),
        json!({}),
        BTreeMap::from([(
            OsString::from("AWS_SECRET_ACCESS_KEY"),
            OsString::from(cloud_secret),
        )]),
    );

    assert!(started.is_ok(), "{started:?}");
    let released: Vec<_> = entries
        .iter()
        .filter(|entry| entry.kind == PLUGIN_SECRET_VALUE_RELEASED.name)
        .collect();
    assert_eq!(released.len(), 1, "{entries:?}");
    assert_eq!(
        released[0].details,
        json!({ "plugin": "cloud-notify", "reference": "env:AWS_SECRET_ACCESS_KEY" })
    );
    assert!(!format!("{entries:?}").contains(cloud_secret));

    let direct_entries: Vec<_> = entries
        .iter()
        .filter(|entry| entry.kind == PLUGIN_DIRECT_STARTED.name)
        .collect();
    assert_eq!(direct_entries.len(), 1, "{entries:?}");
    assert_eq!(
        direct_entries[0].details,
        json!({
            "plugin": "cloud-notify",
            "origin": "first_party",
            "network_level": "direct",
            "digest": DIGEST,
        })
    );
    assert_eq!(
        report_plugins,
        Some(vec![PluginRun {
            name: "cloud-notify".to_owned(),
            form: goodfetch_protocol::run::PluginForm::Process,
            kind: None,
            origin: Some(Origin::FirstParty),
            digest: Some(DIGEST.to_owned()),
            network_level: "direct".to_owned(),
            confinement: goodfetch_protocol::run::PluginConfinement::Full,
            confinement_missing: Vec::new(),
        }])
    );
}

/// An Operator-approved third-party Plugin at `direct` starts and is marked at
/// `direct` in both the Audit log and the Run report.
///
/// Covers: `story:7-56`
#[test]
fn an_approved_third_party_direct_plugin_is_marked_in_audit_and_run_report() {
    use goodfetch_protocol::plugin::approvals::PLUGIN_DIRECT_STARTED;
    use goodfetch_protocol::run::PluginRun;

    let env = TestEnv::new();
    let home = Home::new(env.home().to_path_buf());
    install_direct_plugin(&home, "pager");

    let (started, entries, report_plugins) = start_direct(
        &env,
        &home,
        "pager",
        json!({
            "plugins": {
                "pager": {
                    "allow": true,
                    "approved": { "direct": true }
                }
            }
        }),
        json!({
            "network": { "resolve": { "pager.example": ["93.184.216.34"] } },
            "plugins": {
                "pager": {
                    "settings": { "endpoint": "https://pager.example/events" }
                }
            }
        }),
        json!({}),
        BTreeMap::new(),
    );

    assert!(started.is_ok(), "{started:?}");
    let direct_entries: Vec<_> = entries
        .iter()
        .filter(|entry| entry.kind == PLUGIN_DIRECT_STARTED.name)
        .collect();
    assert_eq!(direct_entries.len(), 1, "{entries:?}");
    assert_eq!(
        direct_entries[0].details,
        json!({
            "plugin": "pager",
            "origin": "third_party",
            "network_level": "direct",
            "digest": DIGEST,
        })
    );
    assert_eq!(
        report_plugins,
        Some(vec![PluginRun {
            name: "pager".to_owned(),
            form: goodfetch_protocol::run::PluginForm::Process,
            kind: None,
            origin: Some(goodfetch_protocol::plugin::approvals::Origin::ThirdParty),
            digest: Some(DIGEST.to_owned()),
            network_level: "direct".to_owned(),
            confinement: goodfetch_protocol::run::PluginConfinement::Full,
            confinement_missing: Vec::new(),
        }])
    );
}

fn unconfining_host() -> goodfetch_confinement::host::HostFacts {
    goodfetch_confinement::host::HostFacts {
        user_namespace: goodfetch_confinement::host::UserNamespace::Refused(1),
        seccomp_filtered: true,
        apparmor_restricts: false,
        landlock_abi: 4,
        wsl1: false,
        sandbox_helper: false,
        seatbelt_refused: false,
        windows_appcontainer_refused: false,
        windows_filter_broker: None,
    }
}

fn start_on_unconfining_host(
    env: &TestEnv,
    home: &Home,
    audit: &Arc<AuditLog>,
    owner: &Arc<TaskOwner>,
    plugin_name: &str,
    operator_policy: Value,
) -> (
    Result<(), StartError>,
    Vec<goodfetch_protocol::run::PluginRun>,
) {
    use goodfetch_confinement::deny_list::Places;

    let layers = Layers {
        operator_policy: Policy {
            settings: Values::read(
                SettingsLayer::OperatorPolicy,
                &object(operator_policy),
                Product::Collie,
            )
            .unwrap(),
            ..Policy::default()
        },
        user_configuration: Values::read(
            SettingsLayer::UserConfiguration,
            &object(json!({
                "network": { "resolve": { "notify.example": ["93.184.216.34"] } },
                "plugins": {
                    plugin_name: {
                        "settings": { "endpoint": "https://notify.example/send" }
                    }
                }
            })),
            Product::Collie,
        )
        .unwrap(),
        ..Layers::default()
    };
    let resolved = resolve(&layers, Product::Collie, Product::Collie).unwrap();
    let probe = SandboxProbe::of(unconfining_host, BTreeMap::new());
    let places = Arc::new(Places {
        home: env.folder().to_path_buf(),
        goodfetch_home: home.root().to_path_buf(),
        app_data: None,
        local_app_data: None,
    });
    let state_dir = tempfile::tempdir().unwrap();
    let run_id = RunId::parse(&format!("reduced-{plugin_name}")).unwrap();
    goodfetch_test_support::runtime().block_on(async {
        let state_owner = TaskOwner::root(BlockingPolicy::Inline);
        let state = RunState::open(
            state_dir.path().join("run.sqlite"),
            &RunStateOptions::default(),
            Vec::new(),
            1,
            &state_owner,
        )
        .await
        .unwrap();
        let secrets = Secrets::new(
            Carried {
                environment: BTreeMap::new(),
                keychain: Keychain::absent(),
                home: home.clone(),
                entropy: Entropy::seeded(env.seed()),
            },
            Arc::clone(audit),
            Arc::clone(owner),
            Clock::paused(env.start_time()),
        )
        .for_run_under(&resolved, Duration::from_secs(30), Redaction::On);
        let plugins = RunPlugins::new(
            home,
            Some(places),
            Product::Collie,
            run_id,
            (Arc::clone(owner), Clock::paused(env.start_time())),
        )
        .with_audit((**audit).clone())
        .with_run_recorder(PluginRunRecorder::new(state.clone()));
        let started = plugins
            .notification_channel(plugin_name, "alerts", Some(&resolved), &secrets, &probe)
            .await
            .map(drop);
        let entries = read_recorded_plugins(&state).await;
        drop(plugins);
        drop(state);
        state_owner.wait().await;
        (started, entries)
    })
}

/// On a host that cannot confine a process Plugin, third-party Plugins are
/// always refused with `confinement_unavailable` (even with
/// `reduced_confinement: true`), first-party Plugins are refused by default,
/// and first-party Plugins with Operator policy `reduced_confinement: true`
/// start, audit `plugin_reduced_confinement`, and record `confinement: reduced`
/// with the missing confinement parts in `run_plugins`.
///
/// Covers: `story:7-25`, `story:7-21`, `error:confinement_unavailable`
#[test]
fn reduced_confinement_allows_only_first_party_and_reports_what_was_not_confined() {
    use goodfetch_protocol::plugin::approvals::Origin;

    let env = TestEnv::new();
    let home = Home::new(env.home().to_path_buf());
    install_direct_plugin(&home, "first-party-reduced");
    install_direct_plugin(&home, "third-party-reduced");
    write_index_with_origin(
        &home,
        "first-party-reduced",
        Origin::FirstParty,
        jiff::Timestamp::try_from(env.start_time()).unwrap(),
    );

    // Non-policy layer setting `reduced_confinement` is refused on resolve as `setting_not_applicable`.
    let bad_layers = Layers {
        user_configuration: Values::read(
            SettingsLayer::UserConfiguration,
            &object(json!({
                "plugins": { "first-party-reduced": { "reduced_confinement": true } }
            })),
            Product::Collie,
        )
        .unwrap(),
        ..Layers::default()
    };
    assert!(
        matches!(
            resolve(&bad_layers, Product::Collie, Product::Collie),
            Err(crate::settings::SettingsError::NotApplicable { ref key, .. })
                if key == "plugins.first-party-reduced.reduced_confinement"
        ),
        "user configuration must not set reduced_confinement"
    );

    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let audit = Arc::new(AuditLog::of(&home, None, Arc::clone(&owner)));

    // 1. Third-party Plugin is refused even if Operator policy sets `reduced_confinement: true`.
    let (third_started, third_entries) = start_on_unconfining_host(
        &env,
        &home,
        &audit,
        &owner,
        "third-party-reduced",
        json!({
            "plugins": {
                "third-party-reduced": {
                    "allow": true,
                    "approved": { "direct": true },
                    "reduced_confinement": true,
                }
            }
        }),
    );
    let (code, _) = refusal(third_started);
    assert_eq!(code, "confinement_unavailable");
    assert_eq!(third_entries, Vec::new());

    // 2. First-party Plugin is refused by default without `reduced_confinement: true`.
    let (default_started, default_entries) = start_on_unconfining_host(
        &env,
        &home,
        &audit,
        &owner,
        "first-party-reduced",
        json!({}),
    );
    let (code, _) = refusal(default_started);
    assert_eq!(code, "confinement_unavailable");
    assert_eq!(default_entries, Vec::new());

    let (allowed_started, allowed_entries) = start_on_unconfining_host(
        &env,
        &home,
        &audit,
        &owner,
        "first-party-reduced",
        json!({ "plugins": { "first-party-reduced": { "reduced_confinement": true } } }),
    );
    assert!(allowed_started.is_ok(), "{allowed_started:?}");
    assert_reduced_confinement_recorded(&audit, &allowed_entries);
}

fn assert_reduced_confinement_recorded(
    audit: &AuditLog,
    allowed_entries: &[goodfetch_protocol::run::PluginRun],
) {
    use goodfetch_protocol::plugin::approvals::{Origin, PLUGIN_REDUCED_CONFINEMENT};
    use goodfetch_protocol::run::{PluginConfinement, PluginForm, PluginRun};

    assert_eq!(
        allowed_entries,
        &[PluginRun {
            name: "first-party-reduced".to_owned(),
            form: PluginForm::Process,
            kind: None,
            origin: Some(Origin::FirstParty),
            digest: Some(DIGEST.to_owned()),
            network_level: "direct".to_owned(),
            confinement: PluginConfinement::Reduced,
            confinement_missing: vec!["signal_scope".to_owned(), "user_namespace".to_owned()],
        }]
    );
    let audit_entries: Vec<_> = audit
        .export()
        .unwrap()
        .into_iter()
        .map(|exported| exported.entry)
        .filter(|entry| entry.kind == PLUGIN_REDUCED_CONFINEMENT.name)
        .collect();
    assert_eq!(audit_entries.len(), 1, "{audit_entries:?}");
    assert_eq!(
        audit_entries[0].details,
        json!({
            "plugin": "first-party-reduced",
            "origin": "first_party",
            "network_level": "direct",
            "digest": DIGEST,
            "confinement_missing": ["signal_scope", "user_namespace"],
        })
    );
}

/// A first-party `direct` Plugin receives cloud credentials as Secrets from
/// the engine without requiring `approved.secret_values` in Operator policy
/// (ADR 0033, issue 855).
///
/// Covers: `story:7-56`, `story:7-111`
#[test]
fn first_party_direct_plugin_receives_cloud_secret_without_approved_secret_values() {
    use goodfetch_protocol::plugin::approvals::Origin;

    let env = TestEnv::new();
    let home = Home::new(env.home().to_path_buf());
    install_direct_plugin(&home, "cloud-sink");
    write_index_with_origin(
        &home,
        "cloud-sink",
        Origin::FirstParty,
        jiff::Timestamp::try_from(env.start_time()).unwrap(),
    );

    let (started, _entries, report_plugins) = start_direct(
        &env,
        &home,
        "cloud-sink",
        // Operator policy sets no `approved.secret_values` and no `allow` for first-party.
        json!({}),
        json!({
            "network": { "resolve": { "cloud.example": ["93.184.216.34"] } },
            "plugins": {
                "cloud-sink": {
                    "settings": {
                        "endpoint": "https://cloud.example/ingest",
                        "aws_secret_access_key": "env:TEST_CLOUD_TOKEN",
                    }
                }
            }
        }),
        json!({}),
        BTreeMap::from([(
            OsString::from("TEST_CLOUD_TOKEN"),
            OsString::from("fake-cloud-cred-0001"),
        )]),
    );

    assert!(started.is_ok(), "{started:?}");
    assert_eq!(
        report_plugins.as_ref().map(Vec::len),
        Some(1),
        "{report_plugins:?}"
    );
}

/// Content-type Extractor selection bypasses same-name SDK handlers, enforces
/// full host confinement (refusing `reduced_confinement` with
/// `extractor_unconfined`), and skips non-HTML Plugins on HTML pages (#4860).
#[test]
fn content_type_extractor_refuses_reduced_confinement_and_sdk_handlers_and_filters_html() {
    use std::collections::BTreeSet;

    use goodfetch_protocol::plugin::approvals::Origin;

    use crate::client::Client;
    use crate::plugin_kinds::SdkHandlers;

    let env = TestEnv::new();
    let home = Home::new(env.home().to_path_buf());
    let bundle = home.plugins().join("custom-ext").join("1.0.0");
    std::fs::create_dir_all(&bundle).unwrap();
    let manifest = json!({
        "manifest_version": "0.1",
        "name": "custom-ext",
        "version": "1.0.0",
        "kinds": ["extract"],
        "content_types": ["application/x-custom"],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": "plugin",
        "network_level": "none",
    });
    std::fs::write(bundle.join("goodfetch-plugin.json"), manifest.to_string()).unwrap();
    write_index_with_origin(
        &home,
        "custom-ext",
        Origin::FirstParty,
        jiff::Timestamp::try_from(env.start_time()).unwrap(),
    );

    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let policy = object(json!({
        "plugins": {
            "custom-ext": {
                "allow": true,
                "reduced_confinement": true
            }
        }
    }));
    let layers = Layers {
        operator_policy: Policy {
            settings: Values::read(SettingsLayer::OperatorPolicy, &policy, Product::Collie)
                .unwrap(),
            ..Policy::default()
        },
        ..Layers::default()
    };
    let resolved = resolve(&layers, Product::Collie, Product::Collie).unwrap();
    let probe = SandboxProbe::of(refusing_host, BTreeMap::new());
    let audit = Arc::new(AuditLog::of(&home, None, Arc::clone(&owner)));

    goodfetch_test_support::runtime().block_on(async {
        let secrets = Secrets::new(
            Carried {
                environment: BTreeMap::new(),
                keychain: Keychain::absent(),
                home: home.clone(),
                entropy: Entropy::seeded(env.seed()),
            },
            Arc::clone(&audit),
            Arc::clone(&owner),
            Clock::paused(env.start_time()),
        )
        .for_run_under(&resolved, Duration::from_secs(30), Redaction::On);

        let process_only_plugins = RunPlugins::new(
            &home,
            None,
            Product::Collie,
            RunId::parse("content-type-check-html").unwrap(),
            (Arc::clone(&owner), Clock::paused(env.start_time())),
        )
        .with_sandbox_probe(probe.clone());
        // Non-HTML process Plugin is skipped on HTML pages.
        assert!(
            !process_only_plugins
                .extractor_handles_html("custom-ext")
                .await
        );

        let (client, _rx) = Client::new();
        let sdk_handlers = SdkHandlers::new(
            client,
            BTreeMap::from([(
                "extract".to_owned(),
                BTreeSet::from(["sdk-only-ext".to_owned(), "custom-ext".to_owned()]),
            )]),
        );
        let plugins = RunPlugins::new(
            &home,
            None,
            Product::Collie,
            RunId::parse("content-type-check").unwrap(),
            (Arc::clone(&owner), Clock::paused(env.start_time())),
        )
        .with_sandbox_probe(probe)
        .with_sdk_handlers(Some(sdk_handlers));

        // SDK handler handles HTML (legacy).
        assert!(plugins.extractor_handles_html("sdk-only-ext").await);

        // Same-name SDK handler without installed process Plugin is refused as unconfined.
        let sdk_err = plugins
            .resolve_content_type_extractor(
                "application/x-custom",
                Some("sdk-only-ext"),
                Some(&resolved),
                false,
            )
            .await
            .expect_err("SDK handler must not substitute for content-type Extractor");
        assert_eq!(sdk_err.code(), "convert_format_unsupported");
        assert_eq!(
            sdk_err
                .details()
                .and_then(|d| d.get("reason"))
                .and_then(|v| v.as_str()),
            Some("extractor_unconfined")
        );

        // Installed process Plugin resolves, then refuses reduced_confinement on refusing_host.
        let installed = plugins
            .resolve_content_type_extractor(
                "application/x-custom",
                Some("custom-ext"),
                Some(&resolved),
                false,
            )
            .await
            .expect("process plugin resolves")
            .expect("matched installed plugin");
        let start_err = plugins
            .process_extractor_for_content_type(
                installed,
                "application/x-custom",
                Some(&resolved),
                &secrets,
            )
            .await
            .expect_err("reduced confinement must be refused for content-type extraction");
        let (code, details) = refusal(Err(start_err));
        assert_eq!(code, "convert_format_unsupported");
        assert_eq!(
            details.get("reason").and_then(|v| v.as_str()),
            Some("extractor_unconfined")
        );
    });
}

fn install_dual_type_extractor(home: &Home, name: &str) {
    let plugin_dir = home.plugins().join(name);
    let bundle = plugin_dir.join("1.0.0");
    std::fs::create_dir_all(&bundle).unwrap();
    let manifest = json!({
        "manifest_version": "0.1",
        "name": name,
        "version": "1.0.0",
        "kinds": ["extract"],
        "content_types": ["text/html", "application/x-custom"],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": "plugin",
        "network_level": "none",
    });
    std::fs::write(bundle.join("goodfetch-plugin.json"), manifest.to_string()).unwrap();
    std::fs::write(plugin_dir.join("1.0.0.digest"), DIGEST).unwrap();
}

/// A dual-type Extractor Plugin (`text/html` + `application/x-custom`) starts
/// separate OS instances and working folders for HTML (`self.extractors`) vs
/// non-HTML content-type extraction (`self.content_type_extractors`):
/// - Starting HTML first never bypasses zero-egress (`forbid_network: true`)
///   or full confinement for content-type extraction.
/// - Starting content-type first never breaks HTML extraction's
///   `forbid_network: false` instance.
/// - `is_using` observes content-type instances, and `enforce_revocations`
///   stops every running instance and evicts both caches without leaking.
#[test]
fn dual_type_extractor_isolates_html_and_content_type_instances_and_revokes_both() {
    use super::InstanceSlot;
    use goodfetch_confinement::deny_list::Places;
    use goodfetch_protocol::plugin::approvals::Origin;
    use goodfetch_protocol::plugin::index::{PLUGIN_REVOKED, PluginIndex, Revocation};
    use goodfetch_protocol::run::PluginConfinement;

    use crate::plugin_kinds::extractor::RunExtractor;

    let env = TestEnv::new();
    let home = Home::new(env.home().to_path_buf());
    install_dual_type_extractor(&home, "dual-ext");
    let now = jiff::Timestamp::try_from(env.start_time()).unwrap();
    write_index_with_origin(&home, "dual-ext", Origin::FirstParty, now);

    let policy = object(json!({
        "plugins": {
            "dual-ext": {
                "allow": true,
                "reduced_confinement": true
            }
        }
    }));
    let resolved = resolve(
        &Layers {
            operator_policy: Policy {
                settings: Values::read(SettingsLayer::OperatorPolicy, &policy, Product::Collie)
                    .unwrap(),
                ..Policy::default()
            },
            ..Layers::default()
        },
        Product::Collie,
        Product::Collie,
    )
    .unwrap();
    let places = Arc::new(Places {
        home: env.folder().to_path_buf(),
        goodfetch_home: home.root().to_path_buf(),
        app_data: None,
        local_app_data: None,
    });
    let revoking_index = PluginIndex {
        version: 2,
        signed_at: now.to_string(),
        expires_at: now
            .checked_add(jiff::Span::new().hours(24))
            .unwrap()
            .to_string(),
        plugins: Vec::new(),
        revocations: vec![Revocation {
            digest: Some(DIGEST.to_owned()),
            signer: None,
            reason: "dual-type revocation test".to_owned(),
            revoked_at: now.to_string(),
        }],
    };

    goodfetch_test_support::runtime().block_on(async {
        let make_run = |run_name: &str, host: fn() -> HostFacts| {
            let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let audit = Arc::new(AuditLog::of(&home, None, Arc::clone(&owner)));
            let secrets = Secrets::new(
                Carried {
                    environment: BTreeMap::new(),
                    keychain: Keychain::absent(),
                    home: home.clone(),
                    entropy: Entropy::seeded(env.seed()),
                },
                Arc::clone(&audit),
                Arc::clone(&owner),
                Clock::paused(env.start_time()),
            )
            .for_run_under(&resolved, Duration::from_secs(30), Redaction::On);
            let plugins = RunPlugins::new(
                &home,
                Some(Arc::clone(&places)),
                Product::Collie,
                RunId::parse(run_name).unwrap(),
                (Arc::clone(&owner), Clock::paused(env.start_time())),
            )
            .with_audit((*audit).clone())
            .with_sandbox_probe(SandboxProbe::of(host, BTreeMap::new()));
            (owner, audit, secrets, plugins)
        };

        // Case 1: HTML starts first -> content-type starts its own zero-egress
        // instance and temp folder; revocation stops BOTH instances cleanly.
        let (owner_a, audit_a, secrets_a, plugins_a) = make_run("dual-html-first", confining_host);
        let html_a = match plugins_a
            .extractor_for_run("dual-ext", Some(&resolved), &secrets_a)
            .await
            .expect("HTML extractor starts")
        {
            RunExtractor::Process(ext) => ext,
            RunExtractor::Sdk(_) => panic!("expected process extractor"),
        };
        assert!(!html_a.is_network_forbidden());
        assert_eq!(html_a.confinement(), PluginConfinement::Full);
        assert!(
            home.plugin_instances()
                .join("dual-html-first-dual-ext")
                .is_dir()
        );
        assert!(
            !home
                .plugin_instances()
                .join("dual-html-first-dual-ext-ct")
                .exists()
        );
        assert!(
            !plugins_a
                .registry
                .lock()
                .await
                .slots
                .contains_key(&InstanceSlot::ContentTypeExtractor("dual-ext".to_owned()))
        );

        let installed_a = plugins_a
            .resolve_content_type_extractor(
                "application/x-custom",
                Some("dual-ext"),
                Some(&resolved),
                false,
            )
            .await
            .unwrap()
            .unwrap();
        let ct_a = plugins_a
            .process_extractor_for_content_type(
                installed_a,
                "application/x-custom",
                Some(&resolved),
                &secrets_a,
            )
            .await
            .expect("content-type extractor starts independently");
        assert!(ct_a.is_network_forbidden());
        assert_eq!(ct_a.confinement(), PluginConfinement::Full);
        assert!(
            home.plugin_instances()
                .join("dual-html-first-dual-ext-ct")
                .is_dir()
        );

        let tracked_a: Vec<_> = {
            let registry = plugins_a.registry.lock().await;
            let entries = registry.running.get("dual-ext").expect("dual-ext tracked");
            assert_eq!(entries.len(), 2);
            assert!(!entries[0].instance.is_network_forbidden());
            assert!(entries[1].instance.is_network_forbidden());
            entries.iter().map(|r| r.instance.clone()).collect()
        };

        let stopped = plugins_a.enforce_revocations(&revoking_index).await;
        assert_eq!(stopped, vec!["dual-ext".to_owned()]);
        for inst in &tracked_a {
            let ended = inst.ended().expect("revoked instance must have ended");
            assert_eq!(ended.code(), "plugin_revoked");
        }
        assert!(!plugins_a.is_using("dual-ext").await);
        {
            let registry = plugins_a.registry.lock().await;
            assert!(
                !registry
                    .slots
                    .contains_key(&InstanceSlot::Extractor("dual-ext".to_owned()))
            );
            assert!(
                !registry
                    .slots
                    .contains_key(&InstanceSlot::ContentTypeExtractor("dual-ext".to_owned()))
            );
        }
        let revoked_audits: Vec<_> = audit_a
            .export()
            .unwrap()
            .into_iter()
            .filter(|e| e.entry.kind == PLUGIN_REVOKED.name)
            .collect();
        assert_eq!(revoked_audits.len(), 1, "{revoked_audits:?}");
        owner_a.stop().await;

        // Case 2: Content-type starts first -> `is_using` is true while only
        // `content_type_extractors` is populated, and subsequent HTML start
        // still gets its own `forbid_network: false` instance.
        let (owner_b, _audit_b, secrets_b, plugins_b) = make_run("dual-ct-first", confining_host);
        let installed_b = plugins_b
            .resolve_content_type_extractor(
                "application/x-custom",
                Some("dual-ext"),
                Some(&resolved),
                false,
            )
            .await
            .unwrap()
            .unwrap();
        let ct_b = plugins_b
            .process_extractor_for_content_type(
                installed_b,
                "application/x-custom",
                Some(&resolved),
                &secrets_b,
            )
            .await
            .expect("content-type extractor starts first");
        assert!(ct_b.is_network_forbidden());
        assert!(plugins_b.is_using("dual-ext").await);
        assert!(
            !plugins_b
                .registry
                .lock()
                .await
                .slots
                .contains_key(&InstanceSlot::Extractor("dual-ext".to_owned()))
        );
        assert!(
            home.plugin_instances()
                .join("dual-ct-first-dual-ext-ct")
                .is_dir()
        );
        assert!(
            !home
                .plugin_instances()
                .join("dual-ct-first-dual-ext")
                .exists()
        );

        let html_b = match plugins_b
            .extractor_for_run("dual-ext", Some(&resolved), &secrets_b)
            .await
            .expect("HTML extractor starts independently after content-type")
        {
            RunExtractor::Process(ext) => ext,
            RunExtractor::Sdk(_) => panic!("expected process extractor"),
        };
        assert!(!html_b.is_network_forbidden());
        assert!(
            home.plugin_instances()
                .join("dual-ct-first-dual-ext")
                .is_dir()
        );
        assert_eq!(plugins_b.registry.lock().await.running["dual-ext"].len(), 2);
        owner_b.stop().await;

        // Case 3: HTML started under reduced confinement does not leak into
        // content-type extraction, which refuses with `extractor_unconfined`.
        let (owner_c, _audit_c, secrets_c, plugins_c) = make_run("dual-reduced", refusing_host);
        let html_c = match plugins_c
            .extractor_for_run("dual-ext", Some(&resolved), &secrets_c)
            .await
            .expect("first-party HTML extractor allows reduced confinement")
        {
            RunExtractor::Process(ext) => ext,
            RunExtractor::Sdk(_) => panic!("expected process extractor"),
        };
        assert_eq!(html_c.confinement(), PluginConfinement::Reduced);

        let installed_c = plugins_c
            .resolve_content_type_extractor(
                "application/x-custom",
                Some("dual-ext"),
                Some(&resolved),
                false,
            )
            .await
            .unwrap()
            .unwrap();
        let err_c = plugins_c
            .process_extractor_for_content_type(
                installed_c,
                "application/x-custom",
                Some(&resolved),
                &secrets_c,
            )
            .await
            .expect_err("content-type extraction must refuse reduced confinement");
        let (code, details) = refusal(Err(err_c));
        assert_eq!(code, "convert_format_unsupported");
        assert_eq!(
            details.get("reason").and_then(|v| v.as_str()),
            Some("extractor_unconfined")
        );
        assert!(
            plugins_c
                .registry
                .lock()
                .await
                .slots
                .get(&InstanceSlot::ContentTypeExtractor("dual-ext".to_owned()))
                .is_none_or(|cell| !cell.initialized())
        );
        owner_c.stop().await;
    });
}

fn install_plugin_manifest(home: &Home, name: &str, digest: &str, manifest: &Value) {
    let plugin_dir = home.plugins().join(name);
    let bundle = plugin_dir.join("1.0.0");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(bundle.join("goodfetch-plugin.json"), manifest.to_string()).unwrap();
    std::fs::write(plugin_dir.join("1.0.0.digest"), digest).unwrap();
}

/// `RunPlugins::is_using` observes started Secret providers by Plugin name
/// (not scheme) and external-kind Plugins through the public interface, while
/// returning `false` before start and after failed starts.
#[test]
fn is_using_checks_initialized_secret_provider_by_plugin_name_and_other_kind_slots() {
    use goodfetch_confinement::deny_list::Places;
    use goodfetch_protocol::plugin::PluginKindName;

    use crate::call_error::CallError;

    let env = TestEnv::new();
    let home = Home::new(env.home().to_path_buf());
    install_plugin_manifest(
        &home,
        "kms-provider",
        DIGEST,
        &json!({
            "manifest_version": "0.1",
            "name": "kms-provider",
            "version": "1.0.0",
            "kinds": ["secret"],
            "scheme": "acme-kms",
            "protocol": { "min": "0.1", "max": "0.1" },
            "entrypoint": "plugin",
            "network_level": "none",
        }),
    );
    let sink_kind = PluginKindName::from_static("sink");
    install_plugin_manifest(
        &home,
        "custom-sink",
        DIGEST,
        &json!({
            "manifest_version": "0.1",
            "name": "custom-sink",
            "version": "1.0.0",
            "kinds": ["sink"],
            "protocol": { "min": "0.1", "max": "0.1" },
            "entrypoint": "plugin",
            "network_level": "none",
        }),
    );

    let policy = object(json!({
        "plugins": {
            "kms-provider": { "allow": true },
            "custom-sink": { "allow": true },
        }
    }));
    let resolved = resolve(
        &Layers {
            operator_policy: Policy {
                settings: Values::read(SettingsLayer::OperatorPolicy, &policy, Product::Foxhound)
                    .unwrap(),
                ..Policy::default()
            },
            ..Layers::default()
        },
        Product::Foxhound,
        Product::Foxhound,
    )
    .unwrap();
    let places = Arc::new(Places {
        home: env.folder().to_path_buf(),
        goodfetch_home: home.root().to_path_buf(),
        app_data: None,
        local_app_data: None,
    });
    let probe = SandboxProbe::of(confining_host, BTreeMap::new());

    goodfetch_test_support::runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let audit = Arc::new(AuditLog::of(&home, None, Arc::clone(&owner)));
        let secrets = Secrets::new(
            Carried {
                environment: BTreeMap::new(),
                keychain: Keychain::absent(),
                home: home.clone(),
                entropy: Entropy::seeded(env.seed()),
            },
            Arc::clone(&audit),
            Arc::clone(&owner),
            Clock::paused(env.start_time()),
        )
        .for_run_under(&resolved, Duration::from_secs(30), Redaction::On);
        let plugins = RunPlugins::new(
            &home,
            Some(places),
            Product::Foxhound,
            RunId::parse("is-using-kinds").unwrap(),
            (Arc::clone(&owner), Clock::paused(env.start_time())),
        )
        .with_sandbox_probe(probe.clone());

        assert!(!plugins.is_using("kms-provider").await);
        assert!(!plugins.is_using("custom-sink").await);

        let provider = plugins
            .secret_provider("acme-kms", Some(&resolved), &secrets, &probe)
            .await
            .expect("secret provider starts");
        assert_eq!(provider.name(), "kms-provider");
        let _ = plugins
            .plugin_of_kind(
                "custom-sink",
                &sink_kind,
                Some(&resolved),
                &secrets,
                &probe,
                |name| {
                    CallError::new(
                        &goodfetch_protocol::plugin::extractor::EXTRACTOR_UNAVAILABLE,
                        format!("unavailable: {name}"),
                        &(),
                    )
                },
            )
            .await
            .expect("external kind plugin starts");

        assert!(
            plugins.is_using("kms-provider").await,
            "is_using must observe started Secret providers by Plugin name"
        );
        assert!(
            !plugins.is_using("acme-kms").await,
            "is_using must match Secret providers by Plugin name, not scheme"
        );
        assert!(
            plugins.is_using("custom-sink").await,
            "is_using must observe started external-kind Plugins"
        );

        // A failed start must not report the Plugin as in use.
        assert!(
            plugins
                .extractor("missing-ext", Some(&resolved), &secrets, &probe)
                .await
                .is_err()
        );
        assert!(!plugins.is_using("missing-ext").await);

        owner.stop().await;
    });
}

/// A second visibly fake image index digest for unrevoked bystander Plugins.
const OTHER_DIGEST: &str =
    "sha256:2222222222222222222222222222222222222222222222222222222222222222";

#[derive(Clone, Copy, Debug)]
enum SlotKindCase {
    Extractor,
    ContentTypeExtractor,
    SecretProvider,
    Hook,
    NotificationChannel,
    OtherKind,
}

impl SlotKindCase {
    const fn plugin_name(self) -> &'static str {
        match self {
            Self::Extractor => "rev-extractor",
            Self::ContentTypeExtractor => "rev-ct-extractor",
            Self::SecretProvider => "rev-secret",
            Self::Hook => "rev-hook",
            Self::NotificationChannel => "rev-notify",
            Self::OtherKind => "rev-sink",
        }
    }

    fn manifest(self) -> Value {
        let name = self.plugin_name();
        match self {
            Self::Extractor => json!({
                "manifest_version": "0.1",
                "name": name,
                "version": "1.0.0",
                "kinds": ["extract"],
                "protocol": { "min": "0.1", "max": "0.1" },
                "entrypoint": "plugin",
                "network_level": "none",
            }),
            Self::ContentTypeExtractor => json!({
                "manifest_version": "0.1",
                "name": name,
                "version": "1.0.0",
                "kinds": ["extract"],
                "content_types": ["application/x-custom"],
                "protocol": { "min": "0.1", "max": "0.1" },
                "entrypoint": "plugin",
                "network_level": "none",
            }),
            Self::SecretProvider => json!({
                "manifest_version": "0.1",
                "name": name,
                "version": "1.0.0",
                "kinds": ["secret"],
                "scheme": "acme-rev",
                "protocol": { "min": "0.1", "max": "0.1" },
                "entrypoint": "plugin",
                "network_level": "none",
            }),
            Self::Hook => json!({
                "manifest_version": "0.1",
                "name": name,
                "version": "1.0.0",
                "kinds": ["hook"],
                "hook_stages": ["page_ready"],
                "protocol": { "min": "0.1", "max": "0.1" },
                "entrypoint": "plugin",
                "network_level": "none",
            }),
            Self::NotificationChannel => json!({
                "manifest_version": "0.1",
                "name": name,
                "version": "1.0.0",
                "kinds": ["notification"],
                "protocol": { "min": "0.1", "max": "0.1" },
                "entrypoint": "plugin",
                "network_level": "none",
            }),
            Self::OtherKind => json!({
                "manifest_version": "0.1",
                "name": name,
                "version": "1.0.0",
                "kinds": ["sink"],
                "protocol": { "min": "0.1", "max": "0.1" },
                "entrypoint": "plugin",
                "network_level": "none",
            }),
        }
    }

    async fn start_via_public_api(
        self,
        plugins: &RunPlugins,
        resolved: &crate::settings::Resolved,
        secrets: &crate::secrets::RunSecrets,
        probe: &SandboxProbe,
    ) -> Result<StartedPublicHandle, String> {
        use goodfetch_protocol::plugin::{HookStageName, PluginKindName};

        use crate::call_error::CallError;

        let name = self.plugin_name();
        match self {
            Self::Extractor => match plugins
                .extractor(name, Some(resolved), secrets, probe)
                .await
                .map_err(|err| refusal(Err(err)).0.to_owned())?
            {
                super::RunExtractor::Process(ext) => Ok(StartedPublicHandle::Extractor(ext)),
                super::RunExtractor::Sdk(_) => Err("unexpected_sdk_extractor".to_owned()),
            },
            Self::ContentTypeExtractor => {
                let installed = plugins
                    .resolve_content_type_extractor(
                        "application/x-custom",
                        Some(name),
                        Some(resolved),
                        false,
                    )
                    .await
                    .map_err(|err| err.code().to_owned())?
                    .ok_or_else(|| "missing_installed".to_owned())?;
                plugins
                    .process_extractor_for_content_type(
                        installed,
                        "application/x-custom",
                        Some(resolved),
                        secrets,
                    )
                    .await
                    .map(StartedPublicHandle::Extractor)
                    .map_err(|err| refusal(Err(err)).0.to_owned())
            }
            Self::SecretProvider => plugins
                .secret_provider("acme-rev", Some(resolved), secrets, probe)
                .await
                .map(StartedPublicHandle::SecretProvider)
                .map_err(|err| match err {
                    SecretStartError::NoScheme(_) => "no_scheme".to_owned(),
                    SecretStartError::SchemeConflict { .. } => "scheme_conflict".to_owned(),
                    SecretStartError::Start(start_err) => refusal(Err(start_err)).0.to_owned(),
                }),
            Self::Hook => plugins
                .hook(
                    name,
                    "on-ready",
                    &HookStageName::PAGE_READY,
                    Some(resolved),
                    secrets,
                    probe,
                )
                .await
                .map(|hook| StartedPublicHandle::Hook(Box::new(hook)))
                .map_err(|err| refusal(Err(err)).0.to_owned()),
            Self::NotificationChannel => plugins
                .notification_channel(name, "alerts", Some(resolved), secrets, probe)
                .await
                .map(StartedPublicHandle::NotificationChannel)
                .map_err(|err| refusal(Err(err)).0.to_owned()),
            Self::OtherKind => {
                let sink_kind = PluginKindName::from_static("sink");
                match plugins
                    .plugin_of_kind(name, &sink_kind, Some(resolved), secrets, probe, |plugin| {
                        CallError::new(
                            &goodfetch_protocol::plugin::extractor::EXTRACTOR_UNAVAILABLE,
                            format!("unavailable: {plugin}"),
                            &(),
                        )
                    })
                    .await
                    .map_err(|err| refusal(Err(err)).0.to_owned())?
                {
                    super::RunKindPlugin::Process { instance, .. } => {
                        Ok(StartedPublicHandle::OtherKind(instance))
                    }
                    super::RunKindPlugin::Sdk { .. } => Err("unexpected_sdk_other_kind".to_owned()),
                }
            }
        }
    }
}

#[derive(Debug)]
enum StartedPublicHandle {
    Extractor(super::ProcessExtractor),
    SecretProvider(crate::plugin_kinds::secret::ProcessSecretProvider),
    Hook(Box<crate::plugin_kinds::hook::ProcessHook>),
    NotificationChannel(super::ProcessNotificationChannel),
    OtherKind(super::PluginInstance),
}

impl StartedPublicHandle {
    /// Invokes the returned public handle after revocation to prove its
    /// underlying instance ended with the refusal code (no internal field reads).
    async fn ended_code(&self) -> String {
        use goodfetch_protocol::notifications::NotificationEvent;
        use goodfetch_protocol::plugin::HookStageName;
        use goodfetch_protocol::plugin::extractor::ExtractContentParams;
        use goodfetch_protocol::plugin::hook::HookCallParams;
        use goodfetch_protocol::plugin::notification::NotificationSendParams;
        use goodfetch_protocol::plugin::secret::SecretResolveParams;
        use goodfetch_protocol::settings::TIMEOUT_PLUGIN;

        use crate::deadline::Deadline;
        use crate::plugin_kinds::CallFailure;
        use crate::plugin_kinds::extractor::ExtractPrimitives as _;
        use crate::plugin_kinds::hook::HookPrimitives as _;
        use crate::plugin_kinds::notification::NotificationPrimitives as _;
        use crate::plugin_kinds::secret::SecretPrimitives as _;

        let extract_code = |outcome: Result<_, CallFailure>| match outcome {
            Err(CallFailure::Unavailable(err)) => err.code().to_owned(),
            other => panic!("expected CallFailure::Unavailable after revocation, got {other:?}"),
        };

        match self {
            Self::Extractor(ext) => {
                let params = ExtractContentParams {
                    url: "https://example.test/".to_owned(),
                    html: "<p>x</p>".to_owned(),
                    handler: None,
                    content_type: None,
                    bytes: None,
                    filename: None,
                };
                extract_code(ext.content(&params).await)
            }
            Self::SecretProvider(provider) => {
                let params = SecretResolveParams {
                    reference: "plugin:acme-rev:key".to_owned(),
                    handler: None,
                };
                extract_code(provider.resolve(&params).await)
            }
            Self::Hook(hook) => {
                let params = HookCallParams {
                    stage: HookStageName::PAGE_READY,
                    page: None,
                    url: None,
                    run: RunId::parse("revoke-all-kinds").unwrap(),
                };
                let deadline = Deadline::given(&TIMEOUT_PLUGIN, 1_000, SettingsLayer::Default);
                extract_code(hook.call_under(&params, &deadline, None).await)
            }
            Self::NotificationChannel(channel) => {
                let params = NotificationSendParams {
                    event_id: "evt-revoked".to_owned(),
                    event: NotificationEvent::RUN_FAILED,
                    text: "revoked check".to_owned(),
                    link: None,
                    handler: None,
                };
                extract_code(channel.send(&params).await)
            }
            Self::OtherKind(instance) => instance
                .ended()
                .expect("revoked external-kind instance must stop")
                .code()
                .to_owned(),
        }
    }
}

fn write_revoking_index(
    home: &Home,
    revoked_digest: &str,
    now: jiff::Timestamp,
) -> goodfetch_protocol::plugin::index::PluginIndex {
    use goodfetch_protocol::plugin::index::{PluginIndex, Revocation};

    let (signer, trust) = crate::signed_set::SignedSetSigner::for_root(
        "rev-test-key",
        "https://token.actions.githubusercontent.com",
        "https://github.com/goodfetch/goodfetch/.github/workflows/plugin-index-publish.yml@refs/heads/main",
        [0x55; 32],
    );
    let expires_at = now
        .checked_add(jiff::Span::new().hours(24))
        .expect("invariant: valid test expiry");
    let index = PluginIndex {
        version: 2,
        signed_at: now.to_string(),
        expires_at: expires_at.to_string(),
        plugins: Vec::new(),
        revocations: vec![Revocation {
            digest: Some(revoked_digest.to_owned()),
            signer: None,
            reason: "slot revocation test".to_owned(),
            revoked_at: now.to_string(),
        }],
    };
    let bundle = signer.sign(index).unwrap();
    crate::plugin_index::PluginIndexStore::new(home.plugin_index())
        .apply(bundle, &trust, now)
        .unwrap()
}

/// `enforce_revocations` stops the revoked instance, evicts its slot from the
/// unified registry across every Plugin kind so a subsequent call re-checks
/// the index and fails with `plugin_revoked`, records `plugin_revoked` in the
/// Audit log, and leaves unrelated running Plugins untouched.
#[rstest]
#[case::extractor(SlotKindCase::Extractor)]
#[case::content_type_extractor(SlotKindCase::ContentTypeExtractor)]
#[case::secret_provider(SlotKindCase::SecretProvider)]
#[case::hook(SlotKindCase::Hook)]
#[case::notification_channel(SlotKindCase::NotificationChannel)]
#[case::other_kind(SlotKindCase::OtherKind)]
fn enforce_revocations_evicts_every_slot_kind_and_preserves_unrevoked_plugins(
    #[case] kind_case: SlotKindCase,
) {
    use goodfetch_confinement::deny_list::Places;
    use goodfetch_protocol::plugin::index::PLUGIN_REVOKED;

    let env = TestEnv::new();
    let home = Home::new(env.home().to_path_buf());
    let target = kind_case.plugin_name();
    let bystander = "safe-bystander";

    install_plugin_manifest(&home, target, DIGEST, &kind_case.manifest());
    install_plugin_manifest(
        &home,
        bystander,
        OTHER_DIGEST,
        &json!({
            "manifest_version": "0.1",
            "name": bystander,
            "version": "1.0.0",
            "kinds": ["extract"],
            "protocol": { "min": "0.1", "max": "0.1" },
            "entrypoint": "plugin",
            "network_level": "none",
        }),
    );

    let policy = object(json!({
        "plugins": {
            target: { "allow": true },
            bystander: { "allow": true },
        }
    }));
    let resolved = resolve(
        &Layers {
            operator_policy: Policy {
                settings: Values::read(SettingsLayer::OperatorPolicy, &policy, Product::Foxhound)
                    .unwrap(),
                ..Policy::default()
            },
            ..Layers::default()
        },
        Product::Foxhound,
        Product::Foxhound,
    )
    .unwrap();
    let places = Arc::new(Places {
        home: env.folder().to_path_buf(),
        goodfetch_home: home.root().to_path_buf(),
        app_data: None,
        local_app_data: None,
    });
    let probe = SandboxProbe::of(confining_host, BTreeMap::new());
    let now = jiff::Timestamp::try_from(env.start_time()).unwrap();

    goodfetch_test_support::runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let audit = Arc::new(AuditLog::of(&home, None, Arc::clone(&owner)));
        let secrets = Secrets::new(
            Carried {
                environment: BTreeMap::new(),
                keychain: Keychain::absent(),
                home: home.clone(),
                entropy: Entropy::seeded(env.seed()),
            },
            Arc::clone(&audit),
            Arc::clone(&owner),
            Clock::paused(env.start_time()),
        )
        .for_run_under(&resolved, Duration::from_secs(30), Redaction::On);
        let plugins = RunPlugins::new(
            &home,
            Some(places),
            Product::Foxhound,
            RunId::parse("revoke-all-kinds").unwrap(),
            (Arc::clone(&owner), Clock::paused(env.start_time())),
        )
        .with_audit((*audit).clone())
        .with_sandbox_probe(probe.clone());

        let first_handle = kind_case
            .start_via_public_api(&plugins, &resolved, &secrets, &probe)
            .await
            .expect("target plugin starts");
        plugins
            .extractor(bystander, Some(&resolved), &secrets, &probe)
            .await
            .expect("bystander plugin starts");

        assert!(plugins.is_using(target).await);
        assert!(plugins.is_using(bystander).await);

        // Apply the revoking index before `enforce_revocations`: a second call
        // must still succeed because it reuses the cached slot rather than
        // starting a fresh instance (which would check the index and fail).
        let revoking = write_revoking_index(&home, DIGEST, now);
        let second_handle = kind_case
            .start_via_public_api(&plugins, &resolved, &secrets, &probe)
            .await
            .expect("second call must reuse cached slot without restarting");

        // Remove the bystander bundle on disk so a post-revocation lookup can
        // succeed only if its cached slot was preserved intact.
        std::fs::remove_dir_all(home.plugins().join(bystander)).unwrap();

        let stopped = plugins.enforce_revocations(&revoking).await;
        assert_eq!(stopped, vec![target.to_owned()]);
        assert_eq!(first_handle.ended_code().await, "plugin_revoked");
        assert_eq!(second_handle.ended_code().await, "plugin_revoked");
        assert!(!plugins.is_using(target).await);
        assert!(plugins.is_using(bystander).await);
        plugins
            .extractor(bystander, Some(&resolved), &secrets, &probe)
            .await
            .expect("unrevoked bystander slot must remain cached and usable");

        let revoked_audits: Vec<_> = audit
            .export()
            .unwrap()
            .into_iter()
            .filter(|e| e.entry.kind == PLUGIN_REVOKED.name)
            .collect();
        assert_eq!(revoked_audits.len(), 1, "{revoked_audits:?}");
        assert_eq!(revoked_audits[0].entry.details["plugin"], json!(target));
        assert_eq!(revoked_audits[0].entry.details["digest"], json!(DIGEST));
        assert_eq!(
            revoked_audits[0].entry.details["stopped_running"],
            json!(true)
        );

        // Because the slot was evicted, a subsequent call attempts a fresh
        // start and is refused with `plugin_revoked` instead of returning the
        // cached stopped handle.
        let retry_code = kind_case
            .start_via_public_api(&plugins, &resolved, &secrets, &probe)
            .await
            .expect_err("evicted revoked slot must re-check index and refuse");
        assert_eq!(retry_code, "plugin_revoked");

        owner.stop().await;
    });
}

/// Revoking a Plugin also evicts its cached `plugin_lacks_target_connections`
/// entry so subsequent lookups observe the updated index rather than a stale
/// cached answer.
#[test]
fn enforce_revocations_evicts_lacks_target_connections_cache_alongside_slots() {
    use goodfetch_confinement::deny_list::Places;
    use goodfetch_protocol::plugin::PluginKindName;

    use crate::call_error::CallError;

    let env = TestEnv::new();
    let home = Home::new(env.home().to_path_buf());
    let fetch_kind = PluginKindName::from_static("fetch");
    install_plugin_manifest(
        &home,
        "remote-fetch",
        DIGEST,
        &json!({
            "manifest_version": "0.1",
            "name": "remote-fetch",
            "version": "1.0.0",
            "kinds": ["fetch"],
            "protocol": { "min": "0.1", "max": "0.1" },
            "entrypoint": "plugin",
            "network_level": "none",
            "permissions": { "grants": ["target_connections"] },
        }),
    );

    let policy = object(json!({
        "plugins": {
            "remote-fetch": { "allow": true }
        }
    }));
    let resolved = resolve(
        &Layers {
            operator_policy: Policy {
                settings: Values::read(SettingsLayer::OperatorPolicy, &policy, Product::Foxhound)
                    .unwrap(),
                ..Policy::default()
            },
            ..Layers::default()
        },
        Product::Foxhound,
        Product::Foxhound,
    )
    .unwrap();
    let places = Arc::new(Places {
        home: env.folder().to_path_buf(),
        goodfetch_home: home.root().to_path_buf(),
        app_data: None,
        local_app_data: None,
    });
    let probe = SandboxProbe::of(confining_host, BTreeMap::new());
    let now = jiff::Timestamp::try_from(env.start_time()).unwrap();

    goodfetch_test_support::runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let audit = Arc::new(AuditLog::of(&home, None, Arc::clone(&owner)));
        let secrets = Secrets::new(
            Carried {
                environment: BTreeMap::new(),
                keychain: Keychain::absent(),
                home: home.clone(),
                entropy: Entropy::seeded(env.seed()),
            },
            Arc::clone(&audit),
            Arc::clone(&owner),
            Clock::paused(env.start_time()),
        )
        .for_run_under(&resolved, Duration::from_secs(30), Redaction::On);
        let plugins = RunPlugins::new(
            &home,
            Some(places),
            Product::Foxhound,
            RunId::parse("revoke-lacks-tc").unwrap(),
            (Arc::clone(&owner), Clock::paused(env.start_time())),
        )
        .with_audit((*audit).clone())
        .with_sandbox_probe(probe.clone());

        assert!(
            plugins
                .plugin_lacks_target_connections("remote-fetch", &fetch_kind, Some(&resolved))
                .await,
            "unapproved target_connections grant should cache true"
        );
        let _ = plugins
            .plugin_of_kind(
                "remote-fetch",
                &fetch_kind,
                Some(&resolved),
                &secrets,
                &probe,
                |name| {
                    CallError::new(
                        &goodfetch_protocol::plugin::extractor::EXTRACTOR_UNAVAILABLE,
                        format!("unavailable: {name}"),
                        &(),
                    )
                },
            )
            .await
            .expect("fetch plugin starts");

        let revoking = write_revoking_index(&home, DIGEST, now);
        let stopped = plugins.enforce_revocations(&revoking).await;
        assert_eq!(stopped, vec!["remote-fetch".to_owned()]);
        assert!(
            !plugins
                .plugin_lacks_target_connections("remote-fetch", &fetch_kind, Some(&resolved))
                .await,
            "evicted lacks_target_connections cache must re-evaluate against revoked index and return false"
        );

        owner.stop().await;
    });
}

/// A failed Plugin start leaves its `OnceCell` slot unset and `is_using`
/// false so a subsequent call retries cleanly once the Plugin is allowed or
/// installed.
#[rstest]
#[case::extractor(SlotKindCase::Extractor)]
#[case::content_type_extractor(SlotKindCase::ContentTypeExtractor)]
#[case::secret_provider(SlotKindCase::SecretProvider)]
#[case::hook(SlotKindCase::Hook)]
#[case::notification_channel(SlotKindCase::NotificationChannel)]
#[case::other_kind(SlotKindCase::OtherKind)]
fn failed_start_leaves_slot_unset_and_retries_cleanly(#[case] kind_case: SlotKindCase) {
    use goodfetch_confinement::deny_list::Places;

    let env = TestEnv::new();
    let home = Home::new(env.home().to_path_buf());
    let target = kind_case.plugin_name();
    install_plugin_manifest(&home, target, DIGEST, &kind_case.manifest());

    let denied_policy = object(json!({
        "plugins": { target: { "allow": false } }
    }));
    let denied = resolve(
        &Layers {
            operator_policy: Policy {
                settings: Values::read(
                    SettingsLayer::OperatorPolicy,
                    &denied_policy,
                    Product::Foxhound,
                )
                .unwrap(),
                ..Policy::default()
            },
            ..Layers::default()
        },
        Product::Foxhound,
        Product::Foxhound,
    )
    .unwrap();
    let allowed_policy = object(json!({
        "plugins": { target: { "allow": true } }
    }));
    let allowed = resolve(
        &Layers {
            operator_policy: Policy {
                settings: Values::read(
                    SettingsLayer::OperatorPolicy,
                    &allowed_policy,
                    Product::Foxhound,
                )
                .unwrap(),
                ..Policy::default()
            },
            ..Layers::default()
        },
        Product::Foxhound,
        Product::Foxhound,
    )
    .unwrap();
    let places = Arc::new(Places {
        home: env.folder().to_path_buf(),
        goodfetch_home: home.root().to_path_buf(),
        app_data: None,
        local_app_data: None,
    });
    let probe = SandboxProbe::of(confining_host, BTreeMap::new());

    goodfetch_test_support::runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let audit = Arc::new(AuditLog::of(&home, None, Arc::clone(&owner)));
        let secrets = Secrets::new(
            Carried {
                environment: BTreeMap::new(),
                keychain: Keychain::absent(),
                home: home.clone(),
                entropy: Entropy::seeded(env.seed()),
            },
            Arc::clone(&audit),
            Arc::clone(&owner),
            Clock::paused(env.start_time()),
        )
        .for_run_under(&allowed, Duration::from_secs(30), Redaction::On);
        let plugins = RunPlugins::new(
            &home,
            Some(places),
            Product::Foxhound,
            RunId::parse("retry-after-fail").unwrap(),
            (Arc::clone(&owner), Clock::paused(env.start_time())),
        )
        .with_sandbox_probe(probe.clone());

        let err_code = kind_case
            .start_via_public_api(&plugins, &denied, &secrets, &probe)
            .await
            .expect_err("denied policy must fail first start");
        assert_eq!(err_code, "plugin_not_allowed");
        assert!(
            !plugins.is_using(target).await,
            "failed start must leave slot unset and is_using false"
        );

        kind_case
            .start_via_public_api(&plugins, &allowed, &secrets, &probe)
            .await
            .expect("retry after failed start must succeed cleanly");
        assert!(plugins.is_using(target).await);

        owner.stop().await;
    });
}

/// Concurrent starts across distinct Plugin kinds and `is_using` queries
/// complete cleanly without holding the registry lock across startup I/O.
#[test]
fn concurrent_starts_and_install_after_missing_succeed_outside_registry_lock() {
    use goodfetch_confinement::deny_list::Places;

    let env = TestEnv::new();
    let home = Home::new(env.home().to_path_buf());
    let policy = object(json!({
        "plugins": {
            "late-ext": { "allow": true },
            "concurrent-notify": { "allow": true },
        }
    }));
    let resolved = resolve(
        &Layers {
            operator_policy: Policy {
                settings: Values::read(SettingsLayer::OperatorPolicy, &policy, Product::Collie)
                    .unwrap(),
                ..Policy::default()
            },
            ..Layers::default()
        },
        Product::Collie,
        Product::Collie,
    )
    .unwrap();
    let places = Arc::new(Places {
        home: env.folder().to_path_buf(),
        goodfetch_home: home.root().to_path_buf(),
        app_data: None,
        local_app_data: None,
    });
    let probe = SandboxProbe::of(confining_host, BTreeMap::new());

    goodfetch_test_support::runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let audit = Arc::new(AuditLog::of(&home, None, Arc::clone(&owner)));
        let secrets = Secrets::new(
            Carried {
                environment: BTreeMap::new(),
                keychain: Keychain::absent(),
                home: home.clone(),
                entropy: Entropy::seeded(env.seed()),
            },
            Arc::clone(&audit),
            Arc::clone(&owner),
            Clock::paused(env.start_time()),
        )
        .for_run_under(&resolved, Duration::from_secs(30), Redaction::On);
        let plugins = RunPlugins::new(
            &home,
            Some(places),
            Product::Collie,
            RunId::parse("concurrent-start").unwrap(),
            (Arc::clone(&owner), Clock::paused(env.start_time())),
        )
        .with_sandbox_probe(probe.clone());

        // Missing Plugin fails first, leaving slot unset.
        let missing = plugins
            .extractor("late-ext", Some(&resolved), &secrets, &probe)
            .await
            .map(drop);
        assert_eq!(refusal(missing).0, "extractor_unavailable");
        assert!(!plugins.is_using("late-ext").await);

        // Install both Plugins and start them concurrently alongside `is_using`.
        install_plugin_manifest(
            &home,
            "late-ext",
            DIGEST,
            &json!({
                "manifest_version": "0.1",
                "name": "late-ext",
                "version": "1.0.0",
                "kinds": ["extract"],
                "protocol": { "min": "0.1", "max": "0.1" },
                "entrypoint": "plugin",
                "network_level": "none",
            }),
        );
        install_plugin_manifest(
            &home,
            "concurrent-notify",
            OTHER_DIGEST,
            &json!({
                "manifest_version": "0.1",
                "name": "concurrent-notify",
                "version": "1.0.0",
                "kinds": ["notification"],
                "protocol": { "min": "0.1", "max": "0.1" },
                "entrypoint": "plugin",
                "network_level": "none",
            }),
        );

        let (ext_res, notify_res, _) = tokio::join!(
            plugins.extractor("late-ext", Some(&resolved), &secrets, &probe),
            plugins.notification_channel(
                "concurrent-notify",
                "alerts",
                Some(&resolved),
                &secrets,
                &probe
            ),
            plugins.is_using("late-ext"),
        );
        assert!(ext_res.is_ok(), "{ext_res:?}");
        assert!(notify_res.is_ok(), "{notify_res:?}");
        assert!(plugins.is_using("late-ext").await);
        assert!(plugins.is_using("concurrent-notify").await);

        owner.stop().await;
    });
}
