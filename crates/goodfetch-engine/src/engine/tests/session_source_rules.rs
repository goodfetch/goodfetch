//! Session source rules where a Run starts, and Audit entries for widening a
//! source's `domains` (ADR 0056; ticket #1075).
#![expect(
    clippy::disallowed_methods,
    reason = "tests write Operator policy files and inspect the test home's Audit log"
)]
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::home::OPERATOR_POLICY_FILE;
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use serde_json::{Value, json};

use super::consent_walls::audit_entries;
use super::daemon::{TOKEN, connect, daemon, the_pick};
use super::run::call;
use super::{Client, attached_on, engine, per_major};
use crate::accounts::AccountsStore;

fn write_operator_policy(env: &TestEnv, toml_text: &str) {
    std::fs::create_dir_all(per_major(env)).unwrap();
    std::fs::write(per_major(env).join(OPERATOR_POLICY_FILE), toml_text).unwrap();
}

async fn hello(client: &mut Client, surface: &str, with_token: bool) {
    let mut params = json!({
        "protocol_version": "0.1",
        "surface": surface,
        "needs": "collie",
        "product_version": "1.4.0",
    });
    if with_token {
        params["token"] = json!(TOKEN);
    }
    client
        .send(&[json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "hello",
            "params": params,
        })])
        .await;
    let reply = client.next().await.unwrap();
    assert!(reply.get("result").is_some(), "hello failed: {reply}");
}

/// Whichever Client starts a Run, a Daemon with accounts refuses `state_file`
/// by `path` (accepting `upload`), and refuses Daemon-machine kinds unless
/// Operator policy allows them or a Browser host serves the Run (ADR 0056).
/// Covers: story:12-91, setting:session.source, setting:session.allowed_sources
#[rstest]
#[case::cli("cli")]
#[case::sdk_typescript("sdk_typescript")]
#[case::mcp("mcp")]
fn run_start_enforces_session_source_rules_on_daemon_with_accounts(#[case] surface: &str) {
    let env = TestEnv::new();
    let accounts_path = env.home().join("accounts.sqlite");
    let mut options = the_pick();
    options.accounts = Some(AccountsStore::open(&accounts_path, None).unwrap());

    daemon(
        &engine(Product::Collie),
        &env,
        options,
        |dialer| async move {
            let mut client = connect(&dialer).await;
            hello(&mut client, surface, true).await;

            // state_file with path is refused on a Daemon with accounts.
            let path_refused = call(
                &mut client,
                1,
                "run.start",
                json!({
                    "settings": {
                        "session": {
                            "source": { "kind": "state_file", "path": "/tmp/state.json" }
                        }
                    }
                }),
            )
            .await;
            assert_eq!(
                path_refused["error"]["data"]["code"], "setting_not_applicable",
                "{path_refused}"
            );
            assert!(
                path_refused["error"]["data"]["fix"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("upload"),
                "{path_refused}"
            );

            // state_file with upload is accepted.
            let upload_ok = call(
            &mut client,
            2,
            "run.start",
            json!({
                "settings": {
                    "session": {
                        "source": { "kind": "state_file", "upload": "{\"cookies\":[],\"origins\":[]}" }
                    }
                }
            }),
        )
        .await;
            assert!(upload_ok.get("result").is_some(), "{upload_ok}");
            let run_id = upload_ok["result"]["run_id"].as_str().unwrap().to_owned();
            let _ = call(&mut client, 3, "run.finish", json!({ "run_id": run_id })).await;

            // Machine-bound kind without Browser host or Operator policy is refused.
            let machine_refused = call(
                &mut client,
                4,
                "run.start",
                json!({
                    "settings": {
                        "session": {
                            "source": {
                                "kind": "profile_directory",
                                "path": "/tmp/profile",
                                "browser": "chrome",
                                "domains": ["example.com"]
                            }
                        }
                    }
                }),
            )
            .await;
            assert_eq!(
                machine_refused["error"]["data"]["code"], "setting_locked",
                "{machine_refused}"
            );
            assert!(
                machine_refused["error"]["data"]["fix"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("browser.host"),
                "{machine_refused}"
            );

            // Machine-bound kind served by a Browser host is accepted on non-model Clients.
            if surface != "mcp" {
                let hosted_ok = call(
                    &mut client,
                    5,
                    "run.start",
                    json!({
                        "settings": {
                            "browser": {
                                "host": {
                                    "address": "127.0.0.1:9444",
                                    "token_file": "/run/goodfetch/browser-host.token"
                                }
                            },
                            "session": {
                                "source": {
                                    "kind": "profile_directory",
                                    "path": "/tmp/profile",
                                    "browser": "chrome",
                                    "domains": ["*"]
                                }
                            }
                        }
                    }),
                )
                .await;
                assert!(hosted_ok.get("result").is_some(), "{hosted_ok}");
                let hosted_id = hosted_ok["result"]["run_id"].as_str().unwrap().to_owned();
                let _ = call(&mut client, 6, "run.finish", json!({ "run_id": hosted_id })).await;
            }
        },
    );
}

/// Operator policy `session.allowed_sources` allows a Daemon-machine kind on a
/// Daemon with accounts and locks out unlisted kinds (ADR 0056).
/// Covers: story:12-91, setting:session.allowed_sources, setting:session.source
#[test]
fn operator_policy_allowed_sources_governs_run_start() {
    let env = TestEnv::new();
    write_operator_policy(
        &env,
        "version = \"0.1\"\n\n[settings.session]\nallowed_sources = [\"profile_directory\"]\n",
    );
    let accounts_path = env.home().join("accounts.sqlite");
    let mut options = the_pick();
    options.accounts = Some(AccountsStore::open(&accounts_path, None).unwrap());

    daemon(
        &engine(Product::Collie),
        &env,
        options,
        |dialer| async move {
            let mut client = connect(&dialer).await;
            hello(&mut client, "sdk_typescript", true).await;

            let allowed = call(
                &mut client,
                1,
                "run.start",
                json!({
                    "settings": {
                        "session": {
                            "source": {
                                "kind": "profile_directory",
                                "path": "/tmp/profile",
                                "browser": "chrome",
                                "domains": ["example.com"]
                            }
                        }
                    }
                }),
            )
            .await;
            assert!(allowed.get("result").is_some(), "{allowed}");
            let run_id = allowed["result"]["run_id"].as_str().unwrap().to_owned();
            let _ = call(&mut client, 2, "run.finish", json!({ "run_id": run_id })).await;

            let excluded = call(
                &mut client,
                3,
                "run.start",
                json!({
                    "settings": {
                        "session": {
                            "source": { "kind": "saved_identity", "name": "work" }
                        }
                    }
                }),
            )
            .await;
            assert_eq!(
                excluded["error"]["data"]["code"], "setting_locked",
                "{excluded}"
            );
            assert_eq!(
                excluded["error"]["data"]["limit"]["key"],
                "session.allowed_sources"
            );
        },
    );
}

/// Widening a Session source's `domains` through `config.user_write` on a
/// single-user engine needs no passkey and records
/// `session_source_domains_widened` in the Audit log; narrowing records none
/// (ADR 0056).
/// Covers: story:12-92, setting:session.source
#[test]
fn widening_session_source_domains_records_audit_entry_without_passkey() {
    let env = TestEnv::new();
    attached_on(&engine(Product::Collie), &env, |mut client| async move {
        hello(&mut client, "cli", false).await;

        let initial = call(
            &mut client,
            1,
            "config.user_write",
            json!({
                "changes": [{
                    "key": "session.source",
                    "value": {
                        "kind": "running_browser",
                        "browser": "chrome",
                        "domains": ["example.com"]
                    }
                }]
            }),
        )
        .await;
        assert!(initial.get("result").is_some(), "{initial}");

        let widened = call(
            &mut client,
            2,
            "config.user_write",
            json!({
                "changes": [{
                    "key": "session.source",
                    "value": {
                        "kind": "running_browser",
                        "browser": "chrome",
                        "domains": ["example.com", "shop.test"]
                    }
                }]
            }),
        )
        .await;
        assert!(widened.get("result").is_some(), "{widened}");

        let narrowed = call(
            &mut client,
            3,
            "config.user_write",
            json!({
                "changes": [{
                    "key": "session.source",
                    "value": {
                        "kind": "running_browser",
                        "browser": "chrome",
                        "domains": ["example.com"]
                    }
                }]
            }),
        )
        .await;
        assert!(narrowed.get("result").is_some(), "{narrowed}");
    });

    let entries: Vec<Value> = audit_entries(&env)
        .into_iter()
        .filter(|entry| entry["kind"] == "session_source_domains_widened")
        .collect();
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert_eq!(entries[1]["details"]["source"], "running_browser");
    assert_eq!(entries[1]["details"]["before"], json!(["example.com"]));
    assert_eq!(
        entries[1]["details"]["after"],
        json!(["example.com", "shop.test"])
    );
    assert_eq!(entries[1]["details"]["added"], json!(["shop.test"]));
}

fn evaluate_import_and_recipe_policy(context: &crate::composition::CallContext) -> Value {
    use crate::settings::{Layers, Recipe, Values, check_session_source_policy, resolve};
    use goodfetch_protocol::recipe::{RECIPE_MANIFEST_VERSION, RecipeEntry, RecipeManifest};
    use goodfetch_protocol::settings::SettingsLayer;
    use goodfetch_protocol::settings::session_source::SessionSource;

    let Value::Object(user_map) = json!({
        "browser": {
            "host": { "address": "127.0.0.1:9444", "token": "env:BROWSER_HOST_TOKEN" }
        }
    }) else {
        unreachable!();
    };
    let layers = Layers {
        user_configuration: Values::read(
            SettingsLayer::UserConfiguration,
            &user_map,
            Product::Collie,
        )
        .unwrap(),
        ..Layers::default()
    };
    let resolved = resolve(&layers, Product::Collie, Product::Collie).unwrap();
    let import_policy = crate::run::session_source_policy(&resolved, context, false, true);
    let run_policy = crate::run::session_source_policy(&resolved, context, false, false);

    let mut accounts_import_policy = import_policy.clone();
    accounts_import_policy.daemon_with_accounts = true;
    let profile_source: SessionSource = serde_json::from_value(json!({
        "kind": "profile_directory",
        "browser": "chrome",
        "path": "/tmp/chrome-profile",
        "domains": ["example.com"]
    }))
    .unwrap();
    let profile_refusal =
        check_session_source_policy(&profile_source, SettingsLayer::Run, &accounts_import_policy)
            .expect_err("profile_directory import must be refused on Daemon with accounts")
            .code();

    let Value::Object(run_map) = json!({
        "session": {
            "source": { "kind": "cdp_url", "url": "ws://127.0.0.1:9222/devtools/browser/1" }
        }
    }) else {
        unreachable!();
    };
    let recipe = Recipe::read(
        &RecipeManifest {
            version: RECIPE_MANIFEST_VERSION,
            name: "cdp-recipe".to_owned(),
            product: Product::Collie,
            entry: RecipeEntry::Steps("recipe.steps.json".to_owned()),
            runtime: None,
            settings: serde_json::Map::new(),
            expose: std::collections::BTreeMap::new(),
        },
        Product::Collie,
    )
    .unwrap();
    let recipe_layers = Layers {
        recipe: Some(recipe),
        run: Values::read(SettingsLayer::Run, &run_map, Product::Collie).unwrap(),
        ..Layers::default()
    };
    let recipe_resolved = resolve(&recipe_layers, Product::Collie, Product::Collie).unwrap();
    assert!(recipe_resolved.recipe_run());
    let recipe_refusal = crate::run::check_run_session_source(&recipe_resolved, context)
        .expect_err("Recipe run with cdp_url and no domains must be refused");

    json!({
        "import_browser_host_served": import_policy.browser_host_served,
        "run_browser_host_served": run_policy.browser_host_served,
        "profile_refusal": profile_refusal,
        "recipe_refusal_code": recipe_refusal.code(),
    })
}

/// `session_source_policy(..., for_import = true)` never marks
/// `browser_host_served = true` even when `browser.host` is configured, so
/// `identity.import` with `profile_directory` or `installed_browser` stays
/// refused on a Daemon with accounts (ADR 0056; F-02, F-19).
#[test]
fn import_session_source_policy_ignores_browser_host_on_daemon_with_accounts() {
    use crate::composition::{CallContext, Contribution, Handler};
    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, PROTOCOL_VERSION, Reach, Stability, schema_of,
    };

    const CHECK_OP: Operation = Operation {
        name: "test.check_import_policy",
        description: "Checks session_source_policy for import and recipe runs.",
        class: OperationClass::Effect,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: PROTOCOL_VERSION,
    };

    let contribution = Contribution::new("test-session-source-policy").with_handler(Handler::new(
        &CHECK_OP,
        |_params: Value, context: CallContext| async move {
            Ok::<Value, crate::CallError>(evaluate_import_and_recipe_policy(&context))
        },
    ));

    let env = TestEnv::new();
    attached_on(
        &super::engine_with(Product::Collie, Some(contribution)),
        &env,
        |mut client| async move {
            hello(&mut client, "cli", false).await;
            let answer = call(&mut client, 1, "test.check_import_policy", json!({})).await;
            assert_eq!(
                answer["result"],
                json!({
                    "import_browser_host_served": false,
                    "run_browser_host_served": true,
                    "profile_refusal": "setting_locked",
                    "recipe_refusal_code": "setting_invalid",
                }),
                "{answer}"
            );
        },
    );
}
