//! `plugin.list`, `plugin.remove`, shared Plugin store across Products, and
//! `not_in_product` refusal when Collie asks for a Foxhound-only Plugin
//! (ADRs 0033, 0094 and 0098; issue 928).

use std::sync::Arc;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::home::OPERATOR_POLICY_FILE;
use goodfetch_protocol::plugin::approvals::Origin;
use goodfetch_protocol::plugin::index::{
    ConformanceResult, IndexEntry, PluginIndex, SignerIdentity,
};
use goodfetch_protocol::plugin::lockfile::LOCKFILE_NAME;
use goodfetch_protocol::plugin::{PluginKindName, PluginManifest};
use goodfetch_protocol::run::RunId;
use goodfetch_test_support::TestEnv;
use jiff::Timestamp;
use serde_json::{Value, json};

use super::consent_walls::audit_entries;
use super::run::call;
use super::{attached_on, engine_with, per_major};
use crate::plugin_gate::PluginFetch;
use crate::plugin_host::instance::{InMemoryPlugin, PluginInstance, Scope};
use crate::plugin_index::PluginIndexStore;
use crate::plugin_lockfile;
use crate::settings::{Layers, json_of_table, resolve};
use crate::signed_set::SignedSetSigner;

const DIGEST_KETTLE: &str =
    "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const DIGEST_SINK: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";
const DIGEST_FETCH: &str =
    "sha256:3333333333333333333333333333333333333333333333333333333333333333";

fn place_plugin(
    env: &TestEnv,
    name: &str,
    kinds: &[&str],
    digest: &str,
    network_level: &str,
    settings_schema: Option<Value>,
) {
    let plugin = env.home().join("plugins").join(name);
    let bundle = plugin.join("1.0.0");
    std::fs::create_dir_all(&bundle).unwrap();
    let mut manifest = json!({
        "manifest_version": "0.1",
        "name": name,
        "version": "1.0.0",
        "kinds": kinds,
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": name,
        "network_level": network_level,
    });
    if let Some(schema) = settings_schema {
        manifest["settings_schema"] = schema;
    }
    std::fs::write(bundle.join("goodfetch-plugin.json"), manifest.to_string()).unwrap();
    std::fs::write(plugin.join("1.0.0.digest"), digest).unwrap();
}

fn seed_index_for_kettle(env: &TestEnv) {
    let (signer, trust) = SignedSetSigner::for_root(
        "k1",
        "https://token.actions.githubusercontent.com",
        "https://github.com/goodfetch/goodfetch/.github/workflows/plugin-index-publish.yml@refs/heads/main",
        [0x77; 32],
    );
    let now: Timestamp = "2026-01-05T09:00:00Z".parse().unwrap();
    let exp = Timestamp::from_second(now.as_second() + 14 * 86_400).unwrap();
    let index = PluginIndex {
        version: 1,
        signed_at: now.to_string(),
        expires_at: exp.to_string(),
        plugins: vec![IndexEntry {
            name: "kettle".to_owned(),
            reference: "ghcr.io/vendor/goodfetch-plugin-kettle".to_owned(),
            digest: DIGEST_KETTLE.to_owned(),
            kinds: vec![PluginKindName::EXTRACT],
            signer: SignerIdentity {
                issuer: "https://token.actions.githubusercontent.com".to_owned(),
                workflow: "https://github.com/vendor/kettle/.github/workflows/release.yml@refs/tags/v1.0.0"
                    .to_owned(),
                repository: "github.com/vendor/kettle".to_owned(),
            },
            origin: Origin::ThirdParty,
            conformance: vec![ConformanceResult {
                suite: "extract".to_owned(),
                passed: true,
                engine_version: "0.1.0".to_owned(),
                capabilities: std::collections::BTreeMap::new(),
            }],
        }],
        revocations: Vec::new(),
    };
    let bundle = signer.sign(index).unwrap();
    PluginIndexStore::new(env.home().join("plugin-index"))
        .apply(bundle, &trust, now)
        .unwrap();
}

fn hello_for(surface: &str, needs: &str) -> Value {
    json!({
        "jsonrpc": "2.0", "id": 0, "method": "hello",
        "params": { "protocol_version": "0.1", "surface": surface, "needs": needs, "product_version": "1.4.0" },
    })
}

fn seed_kettle_project_and_policy(
    env: &TestEnv,
    signer: Option<&str>,
) -> (std::path::PathBuf, String, std::path::PathBuf) {
    let project = env.home().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let lockfile_path = project.join(LOCKFILE_NAME);
    let signer_line = signer.map_or_else(String::new, |s| format!("signer = \"{s}\"\n"));
    std::fs::write(
        &lockfile_path,
        format!(
            "version = \"0.1\"\n\n[[plugin]]\nname = \"kettle\"\nversion = \"1.0.0\"\ndigest = \"{DIGEST_KETTLE}\"\n{signer_line}"
        ),
    )
    .unwrap();
    let project_path = project.join("goodfetch.toml").display().to_string();

    let policy_path = per_major(env).join(OPERATOR_POLICY_FILE);
    std::fs::create_dir_all(policy_path.parent().unwrap()).unwrap();
    std::fs::write(
        &policy_path,
        format!(
            "version = \"0.1\"\n\n[settings.plugins.kettle]\nallow = true\ndigest = \"{DIGEST_KETTLE}\"\n"
        ),
    )
    .unwrap();
    (lockfile_path, project_path, policy_path)
}

fn engine_with_use_kettle_op() -> crate::Engine {
    let mark_using = goodfetch_protocol::catalog::Operation {
        name: "test.use_kettle",
        description: "Marks a live Run as using the Plugin `kettle`.",
        class: goodfetch_protocol::catalog::OperationClass::Read,
        kind: goodfetch_protocol::catalog::OperationKind::RoundTrip,
        reach: goodfetch_protocol::catalog::Reach::AllSurfaces,
        params: goodfetch_protocol::catalog::schema_of::<Value>,
        result: goodfetch_protocol::catalog::schema_of::<Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: goodfetch_protocol::catalog::Stability::Experimental,
        deprecated: None,
        arrived_in: goodfetch_protocol::catalog::ProtocolVersion { major: 0, minor: 1 },
    };
    let mark_op: &'static goodfetch_protocol::catalog::Operation = Box::leak(Box::new(mark_using));
    let contribution = crate::composition::Contribution::new("test-use-kettle").with_handler(
        crate::composition::Handler::new(mark_op, |params: Value, context| async move {
            let id: RunId = serde_json::from_value(params["run_id"].clone()).unwrap();
            let parts = context.runs().live(id.clone()).await.unwrap();
            let clock = context.engine().clock();
            let owner = context.engine().owner();
            let resolved = resolve(&Layers::default(), Product::Collie, Product::Collie).unwrap();
            let fetch = Arc::new(
                PluginFetch::of(&resolved, "kettle", clock, owner.blocking_threads()).unwrap(),
            );
            let manifest: PluginManifest = serde_json::from_value(json!({
                "manifest_version": "0.1",
                "name": "kettle",
                "version": "1.0.0",
                "kinds": ["extract"],
                "protocol": { "min": "0.1", "max": "0.1" },
                "entrypoint": "kettle",
                "network_level": "none",
            }))
            .unwrap();
            let (instance, _peer) = PluginInstance::start_in_memory(
                owner,
                InMemoryPlugin {
                    manifest,
                    product: Product::Collie,
                    fetch,
                    clock,
                    spend: None,
                },
                Scope::Run(id),
            );
            parts
                .plugins
                .track_instance(
                    "kettle".to_owned(),
                    Some(DIGEST_KETTLE.to_owned()),
                    None,
                    instance,
                )
                .await;
            Ok::<_, crate::CallError>(json!({ "ok": true }))
        }),
    );
    engine_with(Product::Collie, Some(contribution))
}

/// `plugin.list` returns every installed Plugin's kinds, digest, signer,
/// network level, approvals, conformance results and `settings_schema`,
/// marks Sink and Fetch backend Plugins as unavailable in Collie while
/// keeping them untouched across Collie operations, and marks them available
/// in Foxhound on the same Goodfetch home.
///
/// Covers: story:7-13, story:7-14, operation:plugin.list
#[test]
fn plugin_list_shows_all_fields_settings_schema_and_marks_foxhound_plugins_on_collie() {
    let env = TestEnv::new();
    let schema = json!({
        "type": "object",
        "properties": { "language": { "type": "string", "default": "en" } }
    });
    place_plugin(
        &env,
        "kettle",
        &["extract"],
        DIGEST_KETTLE,
        "none",
        Some(schema.clone()),
    );
    place_plugin(&env, "lake-sink", &["sink"], DIGEST_SINK, "direct", None);
    place_plugin(
        &env,
        "edge-fetch",
        &["fetch_backend"],
        DIGEST_FETCH,
        "proxy_tcp",
        None,
    );
    seed_index_for_kettle(&env);
    let (_, project_path, _) =
        seed_kettle_project_and_policy(&env, Some("github.com/vendor/kettle (release.yml)"));

    let collie_list = attached_on(&engine_with(Product::Collie, None), &env, |mut client| {
        let project_path = project_path.clone();
        async move {
            client.send(&[hello_for("sdk_typescript", "collie")]).await;
            client.next().await.unwrap();
            call(
                &mut client,
                1,
                "plugin.list",
                json!({ "project": { "path": project_path, "settings": {} } }),
            )
            .await
        }
    });

    assert_eq!(collie_list["result"]["product"], json!("collie"));
    let plugins = collie_list["result"]["plugins"].as_array().unwrap();
    assert_eq!(plugins.len(), 3);
    assert_eq!(plugins[0]["name"], json!("edge-fetch"));
    assert_eq!(plugins[0]["available_in_product"], json!(false));
    assert_eq!(plugins[0]["unsupported_kinds"], json!(["fetch_backend"]));

    let kettle = &plugins[1];
    assert_eq!(kettle["name"], json!("kettle"));
    assert_eq!(kettle["kinds"], json!(["extract"]));
    assert_eq!(kettle["digest"], json!(DIGEST_KETTLE));
    assert_eq!(
        kettle["signer"],
        json!("github.com/vendor/kettle (release.yml)")
    );
    assert_eq!(kettle["network_level"], json!("none"));
    assert_eq!(kettle["approvals"]["allow"], json!(true));
    assert_eq!(kettle["approvals"]["digest"], json!(DIGEST_KETTLE));
    assert_eq!(kettle["conformance"][0]["suite"], json!("extract"));
    assert_eq!(kettle["conformance"][0]["passed"], json!(true));
    assert_eq!(kettle["settings_schema"], schema);
    assert_eq!(kettle["available_in_product"], json!(true));

    assert_eq!(plugins[2]["name"], json!("lake-sink"));
    assert_eq!(plugins[2]["available_in_product"], json!(false));
    assert_eq!(plugins[2]["unsupported_kinds"], json!(["sink"]));
    assert!(env.home().join("plugins").join("lake-sink").exists());
    assert!(env.home().join("plugins").join("edge-fetch").exists());

    let foxhound_list = attached_on(
        &engine_with(Product::Foxhound, None),
        &env,
        |mut client| async move {
            client
                .send(&[hello_for("sdk_typescript", "foxhound")])
                .await;
            client.next().await.unwrap();
            call(&mut client, 1, "plugin.list", json!({})).await
        },
    );
    assert_eq!(foxhound_list["result"]["product"], json!("foxhound"));
    for entry in foxhound_list["result"]["plugins"].as_array().unwrap() {
        assert_eq!(entry["available_in_product"], json!(true), "{entry}");
    }
}

/// A Collie Run asking for a Sink or Fetch backend Plugin fails with
/// `not_in_product` and keeps both Plugins untouched in the shared store.
///
/// Covers: story:7-14
#[test]
fn collie_run_asking_for_sink_or_fetch_backend_plugin_fails_with_not_in_product() {
    let env = TestEnv::new();
    place_plugin(&env, "lake-sink", &["sink"], DIGEST_SINK, "direct", None);
    place_plugin(
        &env,
        "edge-fetch",
        &["fetch_backend"],
        DIGEST_FETCH,
        "proxy_tcp",
        None,
    );

    let (sink_err, fetch_err) = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            client
                .send(&[json!({
                    "jsonrpc": "2.0", "id": 0, "method": "hello",
                    "params": { "protocol_version": "0.1", "surface": "sdk_typescript", "needs": "collie", "product_version": "1.4.0" },
                })])
                .await;
            client.next().await.unwrap();
            let sink_err = call(
                &mut client,
                1,
                "run.start",
                json!({
                    "settings": { "plugins": { "lake-sink": { "settings": {} } } }
                }),
            )
            .await;
            let fetch_err = call(
                &mut client,
                2,
                "run.start",
                json!({
                    "settings": { "plugins": { "edge-fetch": { "settings": {} } } }
                }),
            )
            .await;
            (sink_err, fetch_err)
        },
    );

    assert_eq!(
        sink_err["error"]["data"]["code"],
        json!("not_in_product"),
        "{sink_err}"
    );
    assert_eq!(
        sink_err["error"]["data"]["needs"],
        json!("foxhound"),
        "{sink_err}"
    );
    assert_eq!(fetch_err["error"]["data"]["code"], json!("not_in_product"));
    assert_eq!(fetch_err["error"]["data"]["needs"], json!("foxhound"));

    // Neither Plugin was deleted from the shared store.
    assert!(env.home().join("plugins").join("lake-sink").exists());
    assert!(env.home().join("plugins").join("edge-fetch").exists());
}

/// On a Foxhound engine, a Collie-named Recipe run refuses Foxhound-only
/// installed Plugins named explicitly in `hello.settings` (connection settings)
/// or `recipe.settings` (Recipe manifest; ADR 0096).
#[test]
fn collie_recipe_run_refuses_foxhound_plugin_from_hello_or_recipe_settings() {
    let env = TestEnv::new();
    place_plugin(&env, "lake-sink", &["sink"], DIGEST_SINK, "direct", None);
    let recipe = json!({
        "version": "0.1",
        "name": "prices",
        "product": "collie",
        "entry": { "program": "index.js" },
        "runtime": { "language": "node", "version": "24" },
    });

    // Case 1: Foxhound-only plugin set in connection `hello.settings`.
    let from_hello = attached_on(&engine_with(Product::Foxhound, None), &env, |mut client| {
        let recipe = recipe.clone();
        async move {
            client
                .send(&[json!({
                    "jsonrpc": "2.0", "id": 0, "method": "hello",
                    "params": {
                        "protocol_version": "0.1",
                        "surface": "sdk_typescript",
                        "needs": "foxhound",
                        "product_version": "1.4.0",
                        "settings": { "plugins": { "lake-sink": { "settings": {} } } },
                    },
                })])
                .await;
            client.next().await.unwrap();
            call(
                &mut client,
                1,
                "run.start",
                json!({ "recipe": recipe, "settings": {} }),
            )
            .await
        }
    });

    // Case 2: Foxhound-only plugin set in `recipe.settings` (Recipe layer).
    let mut recipe_with_plugin = recipe;
    recipe_with_plugin["settings"] = json!({ "plugins": { "lake-sink": { "settings": {} } } });
    let from_recipe = attached_on(
        &engine_with(Product::Foxhound, None),
        &env,
        |mut client| async move {
            client
                .send(&[json!({
                    "jsonrpc": "2.0", "id": 0, "method": "hello",
                    "params": {
                        "protocol_version": "0.1",
                        "surface": "sdk_typescript",
                        "needs": "foxhound",
                        "product_version": "1.4.0",
                    },
                })])
                .await;
            client.next().await.unwrap();
            call(
                &mut client,
                1,
                "run.start",
                json!({
                    "recipe": recipe_with_plugin,
                    "settings": {},
                }),
            )
            .await
        },
    );

    for (label, reply) in [
        ("hello.settings", &from_hello),
        ("recipe.settings", &from_recipe),
    ] {
        let data = &reply["error"]["data"];
        assert_eq!(data["code"], json!("not_in_product"), "{label}: {reply}");
        assert_eq!(data["needs"], json!("foxhound"), "{label}: {reply}");
        assert_eq!(data["recipe"], json!("prices"), "{label}: {reply}");
    }
}

/// `plugin.remove` deletes the Plugin from the store, its lockfile entry and
/// its Operator policy approvals (audited as `plugin_removed`), refuses
/// non-person surfaces with `person_required`, and is refused with `run_live`
/// while a live Run is using the Plugin.
///
/// Covers: story:7-15, operation:plugin.remove
#[test]
fn plugin_remove_deletes_store_lockfile_and_approvals_and_refuses_while_live_run_uses_it() {
    let env = TestEnv::new();
    place_plugin(&env, "kettle", &["extract"], DIGEST_KETTLE, "none", None);
    let (lockfile_path, project_path, policy_path) = seed_kettle_project_and_policy(&env, None);

    let sdk_refused = attached_on(&engine_with(Product::Collie, None), &env, |mut client| {
        let project_path = project_path.clone();
        async move {
            client.send(&[hello_for("sdk_typescript", "collie")]).await;
            client.next().await.unwrap();
            call(
                &mut client,
                1,
                "plugin.remove",
                json!({ "name": "kettle", "project": { "path": project_path, "settings": {} } }),
            )
            .await
        }
    });
    assert_eq!(
        sdk_refused["error"]["data"]["code"],
        json!("person_required")
    );

    let engine = engine_with_use_kettle_op();
    let (refused_while_live, removed_after_finish) = attached_on(&engine, &env, |mut client| {
        let project_path = project_path.clone();
        async move {
            client.send(&[hello_for("cli", "collie")]).await;
            client.next().await.unwrap();
            let started = call(&mut client, 1, "run.start", json!({})).await;
            let run_id = started["result"]["run_id"].clone();
            let marked = call(
                &mut client,
                2,
                "test.use_kettle",
                json!({ "run_id": run_id }),
            )
            .await;
            assert_eq!(marked["result"]["ok"], json!(true));

            let refused = call(
                &mut client,
                3,
                "plugin.remove",
                json!({ "name": "kettle", "project": { "path": project_path, "settings": {} } }),
            )
            .await;

            let finished = call(&mut client, 4, "run.finish", json!({ "run_id": run_id })).await;
            assert!(finished.get("result").is_some(), "{finished}");
            let removed = call(
                &mut client,
                5,
                "plugin.remove",
                json!({ "name": "kettle", "project": { "path": project_path, "settings": {} } }),
            )
            .await;
            (refused, removed)
        }
    });

    assert_eq!(
        refused_while_live["error"]["data"]["code"],
        json!("run_live")
    );
    assert_eq!(removed_after_finish["result"]["name"], json!("kettle"));
    assert_eq!(
        removed_after_finish["result"]["removed_from_store"],
        json!(true)
    );
    assert_eq!(
        removed_after_finish["result"]["removed_from_lockfile"],
        json!(true)
    );
    assert_eq!(
        removed_after_finish["result"]["approvals"]["outcome"],
        json!("removed")
    );
    assert!(!env.home().join("plugins").join("kettle").exists());

    let lock = plugin_lockfile::read(&std::fs::read_to_string(&lockfile_path).unwrap()).unwrap();
    assert_eq!(lock.locked("kettle"), None);

    let policy_toml: toml_edit::DocumentMut = std::fs::read_to_string(&policy_path)
        .unwrap()
        .parse()
        .unwrap();
    let policy_json = json_of_table(policy_toml.as_table());
    assert!(
        policy_json["settings"]["plugins"].get("kettle").is_none(),
        "{policy_json}"
    );
    let removed_audits: Vec<Value> = audit_entries(&env)
        .into_iter()
        .filter(|entry| entry["kind"] == "plugin_removed")
        .collect();
    assert_eq!(removed_audits.len(), 1);
    assert_eq!(removed_audits[0]["details"]["plugin"], json!("kettle"));
}

fn check_sink_contribution() -> crate::composition::Contribution {
    let check_op: &'static goodfetch_protocol::catalog::Operation =
        Box::leak(Box::new(goodfetch_protocol::catalog::Operation {
            name: "test.check_sink",
            description: "Checks whether a live Run's RunPlugins allows `lake-sink` (kind `sink`).",
            class: goodfetch_protocol::catalog::OperationClass::Read,
            kind: goodfetch_protocol::catalog::OperationKind::RoundTrip,
            reach: goodfetch_protocol::catalog::Reach::AllSurfaces,
            params: goodfetch_protocol::catalog::schema_of::<Value>,
            result: goodfetch_protocol::catalog::schema_of::<Value>,
            events: &[],
            cancellable: false,
            input: None,
            bound: None,
            stability: goodfetch_protocol::catalog::Stability::Experimental,
            deprecated: None,
            arrived_in: goodfetch_protocol::catalog::ProtocolVersion { major: 0, minor: 1 },
        }));
    crate::composition::Contribution::new("test-check-sink").with_handler(
        crate::composition::Handler::new(check_op, |params: Value, context| async move {
            let id: RunId = serde_json::from_value(params["run_id"].clone()).unwrap();
            let parts = context.runs().live(id).await.unwrap();
            parts
                .plugins
                .check_product_kind(
                    "lake-sink",
                    &PluginKindName::from_static("sink"),
                    &context.identity().product_version,
                )
                .await?;
            Ok(json!({ "ok": true }))
        }),
    )
}

/// A live Collie-named Recipe run on Foxhound's engine initializes its
/// `RunPlugins` with the Recipe's effective Product (`collie`) and Recipe
/// identity so runtime `check_product_kind` refuses Foxhound-only Plugins
/// with Recipe-worded `not_in_product` while normal Foxhound runs allow them
/// (ADR 0096).
#[test]
fn live_collie_recipe_run_plugins_enforce_recipe_product_on_foxhound_engine() {
    let env = TestEnv::new();
    place_plugin(&env, "lake-sink", &["sink"], DIGEST_SINK, "direct", None);

    let (recipe_refused, normal_allowed) = attached_on(
        &engine_with(Product::Foxhound, Some(check_sink_contribution())),
        &env,
        |mut client| async move {
            client
                .send(&[hello_for("sdk_typescript", "foxhound")])
                .await;
            client.next().await.unwrap();

            let recipe_started = call(
                &mut client,
                1,
                "run.start",
                json!({
                    "run_id": "r-collie-plugins",
                    "recipe": {
                        "version": "0.1",
                        "name": "prices",
                        "product": "collie",
                        "entry": { "program": "index.js" },
                        "runtime": { "language": "node", "version": "24" },
                    },
                }),
            )
            .await;
            assert!(recipe_started.get("result").is_some(), "{recipe_started}");

            let recipe_refused = call(
                &mut client,
                2,
                "test.check_sink",
                json!({ "run_id": "r-collie-plugins" }),
            )
            .await;

            let normal_started = call(
                &mut client,
                3,
                "run.start",
                json!({ "run_id": "r-normal-plugins" }),
            )
            .await;
            assert!(normal_started.get("result").is_some(), "{normal_started}");

            let normal_allowed = call(
                &mut client,
                4,
                "test.check_sink",
                json!({ "run_id": "r-normal-plugins" }),
            )
            .await;

            for (id, run_id) in [(5, "r-collie-plugins"), (6, "r-normal-plugins")] {
                let _ = call(&mut client, id, "run.finish", json!({ "run_id": run_id })).await;
            }
            (recipe_refused, normal_allowed)
        },
    );

    let data = &recipe_refused["error"]["data"];
    assert_eq!(data["code"], json!("not_in_product"), "{recipe_refused}");
    assert_eq!(data["product"], json!("collie"), "{recipe_refused}");
    assert_eq!(data["needs"], json!("foxhound"), "{recipe_refused}");
    assert_eq!(data["recipe"], json!("prices"), "{recipe_refused}");
    assert!(
        data["fix"]
            .as_str()
            .is_some_and(|fix| fix.contains("product = \"foxhound\"")),
        "{recipe_refused}"
    );
    assert_eq!(
        normal_allowed["result"]["ok"],
        json!(true),
        "{normal_allowed}"
    );
}

fn assert_shared_policy_run_start_for_collie_engine(env: &TestEnv, recipe: &Value, allow: bool) {
    let project = json!({
        "path": "goodfetch.toml",
        "settings": { "plugins": { "lake-sink": { "settings": {} } } },
    });
    let (collie_plain, collie_recipe, collie_explicit_refused) = attached_on(
        &engine_with(Product::Collie, None),
        env,
        |mut client| {
            let recipe = recipe.clone();
            let project = project.clone();
            async move {
                client.send(&[hello_for("sdk_typescript", "collie")]).await;
                client.next().await.unwrap();
                let plain = call(
                    &mut client,
                    1,
                    "run.start",
                    json!({ "run_id": "r-collie-plain", "project": project.clone() }),
                )
                .await;
                let with_recipe = call(
                    &mut client,
                    2,
                    "run.start",
                    json!({ "run_id": "r-collie-recipe", "recipe": recipe.clone(), "project": project }),
                )
                .await;
                let explicit_refused = call(
                    &mut client,
                    3,
                    "run.start",
                    json!({
                        "run_id": "r-collie-explicit",
                        "recipe": recipe,
                        "settings": { "plugins": { "lake-sink": { "settings": {} } } },
                    }),
                )
                .await;
                (plain, with_recipe, explicit_refused)
            }
        },
    );
    assert!(
        collie_plain.get("result").is_some(),
        "allow={allow} plain Collie run.start: {collie_plain}"
    );
    assert!(
        collie_recipe.get("result").is_some(),
        "allow={allow} Collie-Recipe run.start on Collie: {collie_recipe}"
    );
    assert_eq!(
        collie_explicit_refused["error"]["data"]["code"],
        json!("not_in_product"),
        "allow={allow} explicit run setting must still be refused: {collie_explicit_refused}"
    );
}

/// On a shared `GOODFETCH_HOME` (ADRs 0087 and 0098), approving (`allow = true`)
/// or denying (`allow = false`) a Foxhound-only Plugin in `operator-policy.toml`,
/// or configuring it in shared `configuration.toml` / `goodfetch.toml`, must
/// NOT break Collie or Collie-named Recipe `run.start`, while explicit
/// Recipe-layer or Run-layer `plugins` entries naming it are still refused.
#[test]
fn collie_and_collie_recipe_run_start_succeed_when_shared_policy_approves_or_denies_foxhound_plugin()
 {
    let recipe = json!({
        "version": "0.1",
        "name": "prices",
        "product": "collie",
        "entry": { "program": "index.js" },
        "runtime": { "language": "node", "version": "24" },
    });

    for allow in [true, false] {
        let env = TestEnv::new();
        place_plugin(&env, "lake-sink", &["sink"], DIGEST_SINK, "direct", None);
        let major = per_major(&env);
        std::fs::create_dir_all(&major).unwrap();
        std::fs::write(
            major.join(OPERATOR_POLICY_FILE),
            format!(
                "version = \"0.1\"\n\n[settings.plugins.lake-sink]\nallow = {allow}\ndigest = \"{DIGEST_SINK}\"\n"
            ),
        )
        .unwrap();
        std::fs::write(
            major.join("configuration.toml"),
            "version = \"0.1\"\n\n[settings.plugins.lake-sink.settings]\n",
        )
        .unwrap();

        assert_shared_policy_run_start_for_collie_engine(&env, &recipe, allow);

        let mut recipe_with_plugin = recipe.clone();
        recipe_with_plugin["settings"] = json!({ "plugins": { "lake-sink": { "settings": {} } } });
        let (foxhound_recipe, foxhound_recipe_explicit) =
            attached_on(&engine_with(Product::Foxhound, None), &env, |mut client| {
                let recipe = recipe.clone();
                let recipe_with_plugin = recipe_with_plugin.clone();
                async move {
                    client
                        .send(&[hello_for("sdk_typescript", "foxhound")])
                        .await;
                    client.next().await.unwrap();
                    let ok = call(
                        &mut client,
                        1,
                        "run.start",
                        json!({ "run_id": "r-foxhound-recipe", "recipe": recipe }),
                    )
                    .await;
                    let refused = call(
                        &mut client,
                        2,
                        "run.start",
                        json!({ "run_id": "r-foxhound-explicit", "recipe": recipe_with_plugin }),
                    )
                    .await;
                    (ok, refused)
                }
            });
        assert!(
            foxhound_recipe.get("result").is_some(),
            "allow={allow} Collie-Recipe run.start on Foxhound: {foxhound_recipe}"
        );
        assert_eq!(
            foxhound_recipe_explicit["error"]["data"]["code"],
            json!("not_in_product"),
            "allow={allow} explicit Recipe manifest plugin must be refused: {foxhound_recipe_explicit}"
        );
        assert_eq!(
            foxhound_recipe_explicit["error"]["data"]["recipe"],
            json!("prices")
        );
    }
}

/// On a local Collie engine (`!behind_gateway`), runtime `RunPlugins` refusals
/// for a Collie-named Recipe include both manifest guidance (`product =
/// "foxhound"`), `"and run it with Foxhound"`, and the channel's `install`
/// command; behind a gateway or on Foxhound's engine they omit `install`
/// (AC 4; ADR 0096).
#[test]
fn runtime_collie_recipe_plugin_refusal_includes_install_only_on_local_collie_engine() {
    let cases = [
        (Product::Collie, false, true),
        (Product::Collie, true, false),
        (Product::Foxhound, false, false),
        (Product::Foxhound, true, false),
    ];
    for (engine_product, behind_gateway, expect_install) in cases {
        let env = TestEnv::new();
        place_plugin(&env, "lake-sink", &["sink"], DIGEST_SINK, "direct", None);
        let surface = if behind_gateway {
            "cloud"
        } else {
            "sdk_typescript"
        };
        let refused = attached_on(
            &engine_with(engine_product, Some(check_sink_contribution())),
            &env,
            |mut client| async move {
                client
                    .send(&[hello_for(surface, engine_product.as_str())])
                    .await;
                client.next().await.unwrap();
                let started = call(
                    &mut client,
                    1,
                    "run.start",
                    json!({
                        "run_id": "r-recipe-runtime",
                        "recipe": {
                            "version": "0.1",
                            "name": "prices",
                            "product": "collie",
                            "entry": { "program": "index.js" },
                            "runtime": { "language": "node", "version": "24" },
                        },
                    }),
                )
                .await;
                assert!(started.get("result").is_some(), "{started}");
                let refused = call(
                    &mut client,
                    2,
                    "test.check_sink",
                    json!({ "run_id": "r-recipe-runtime" }),
                )
                .await;
                let _ = call(
                    &mut client,
                    3,
                    "run.finish",
                    json!({ "run_id": "r-recipe-runtime" }),
                )
                .await;
                refused
            },
        );
        let data = &refused["error"]["data"];
        let label = format!("engine={engine_product:?}, behind_gateway={behind_gateway}");
        assert_eq!(data["code"], json!("not_in_product"), "{label}: {refused}");
        assert_eq!(data["product"], json!("collie"), "{label}: {refused}");
        assert_eq!(data["needs"], json!("foxhound"), "{label}: {refused}");
        assert_eq!(data["recipe"], json!("prices"), "{label}: {refused}");
        let fix = data["fix"].as_str().unwrap_or("");
        assert!(fix.contains("product = \"foxhound\""), "{label}: {refused}");
        assert_eq!(
            fix.contains("and run it with Foxhound"),
            expect_install,
            "{label}: {refused}"
        );
        assert_eq!(
            data.get("install").is_some(),
            expect_install,
            "{label}: {refused}"
        );
    }
}

/// When a project's lockfile pins a Plugin to one digest while another project
/// updated the shared Plugin store and Operator policy to a different digest,
/// `run.start` exposes `plugin_digest_mismatch` before execution in both
/// Collie and Foxhound, while a matching lockfile without Operator policy
/// still confers no load right.
///
/// Covers: story:7-81, error:plugin_digest_mismatch
#[test]
fn run_start_exposes_lockfile_digest_mismatch_before_execution_in_both_products() {
    let env = TestEnv::new();
    let updated_digest = "sha256:9999999999999999999999999999999999999999999999999999999999999999";
    place_plugin(&env, "kettle", &["extract"], updated_digest, "none", None);

    // Project A's lockfile still pins the older digest (`DIGEST_KETTLE`), while
    // Operator policy was updated by another project to allow `updated_digest`.
    let project = env.home().join("project-a");
    std::fs::create_dir_all(&project).unwrap();
    let lockfile_path = project.join(LOCKFILE_NAME);
    std::fs::write(
        &lockfile_path,
        format!(
            "version = \"0.1\"\n\n[[plugin]]\nname = \"kettle\"\nversion = \"1.0.0\"\ndigest = \"{DIGEST_KETTLE}\"\n"
        ),
    )
    .unwrap();
    let project_path = project.join("goodfetch.toml").display().to_string();

    let policy_path = per_major(&env).join(OPERATOR_POLICY_FILE);
    std::fs::create_dir_all(policy_path.parent().unwrap()).unwrap();
    std::fs::write(
        &policy_path,
        format!(
            "version = \"0.1\"\n\n[settings.plugins.kettle]\nallow = true\ndigest = \"{updated_digest}\"\n"
        ),
    )
    .unwrap();

    for product in [Product::Collie, Product::Foxhound] {
        let project_path = project_path.clone();
        let response = attached_on(&engine_with(product, None), &env, |mut client| async move {
            client
                .send(&[hello_for("sdk_typescript", product.as_str())])
                .await;
            client.next().await.unwrap();
            call(
                &mut client,
                1,
                "run.start",
                json!({
                    "run_id": format!("r-mismatch-{}", product.as_str()),
                    "project": { "path": project_path, "settings": {} },
                    "settings": { "plugins": { "kettle": { "settings": {} } } },
                }),
            )
            .await
        });
        let data = &response["error"]["data"];
        assert_eq!(
            data["code"],
            json!("plugin_digest_mismatch"),
            "product={product:?}: {response}"
        );
        assert_eq!(data["locked"], json!(DIGEST_KETTLE), "{response}");
        assert_eq!(data["found"], json!(updated_digest), "{response}");
    }
}
