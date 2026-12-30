//! The settings fixed for a Run's life (ADRs 0102 and 0120), one case per
//! key of the settings schema's list, through the engine's public
//! interface over the in-memory network (spec #213's Seam 3): a start
//! under the Run's ID or a resume that changes one is refused with
//! `setting_not_applicable`, whose `fix` names a new Run.

use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_protocol::entries::MODULES;
use goodfetch_test_support::{CrashVfs, IoFault, TestEnv};
use serde_json::{Value, json};

use super::progress::first_showing;
use super::{Reply, answer_all, crawl, default_dependencies, dependencies, run_file, seeds};

/// The cases below are the settings schema's list, so a key marked fixed
/// for a Run's life has a case once it is marked.
///
/// Covers: `story:3-172`
#[test]
fn the_cases_are_every_key_the_settings_schema_fixes_for_a_runs_life() {
    let mut fixed: Vec<&str> = MODULES
        .into_iter()
        .flat_map(|entries| entries.settings.iter())
        .filter(|setting| setting.fixed_for_run)
        .map(|setting| setting.name)
        .collect();
    fixed.sort_unstable();

    assert_eq!(
        fixed,
        [
            "crawl.continuous.enabled",
            "crawl.keep_url_fragment",
            "crawl.scope.exclude",
            "crawl.scope.include",
            "crawl.scope.strategy",
            "crawl.yield.eligibility",
            "crawl.yield.min_documents",
            "crawl.yield.normalize_url",
            "crawl.yield.output",
            "plugins",
            "warc.compression",
            "warc.enabled",
            "warc.folder",
        ]
    );
}

/// What a refusal says, or the start's `started_as` or the resume's
/// `resumed`.
fn outcome(answer: &Value) -> Value {
    answer.get("error").map_or_else(
        || answer["result"]["started_as"].clone(),
        |error| {
            json!([
                error["data"]["code"],
                error["data"]["key"],
                error["data"]["fix"]
            ])
        },
    )
}

/// A start under a Run's ID that changes a key fixed for its life is
/// refused, whatever the Run's state, whether the Run began with the key's
/// default and the start sets it, or began with another value and the
/// start leaves it out.
///
/// Covers: `story:3-172`, `error:setting_not_applicable`, `operation:crawl.start`, `setting:crawl.continuous.enabled`, `setting:crawl.scope.strategy`, `setting:crawl.scope.include`, `setting:crawl.scope.exclude`, `setting:crawl.keep_url_fragment`, `setting:crawl.yield.eligibility`, `setting:crawl.yield.min_documents`, `setting:crawl.yield.normalize_url`, `setting:crawl.yield.output`, `setting:plugins`, `setting:warc.enabled`, `setting:warc.compression`
#[rstest::rstest]
#[case::continuous("crawl.continuous.enabled", json!({ "crawl": { "continuous": { "enabled": true } } }))]
#[case::strategy("crawl.scope.strategy", json!({ "crawl": { "scope": { "strategy": "same_domain" } } }))]
#[case::include("crawl.scope.include", json!({ "crawl": { "scope": { "include": ["https://shop.test/page/**"] } } }))]
#[case::exclude("crawl.scope.exclude", json!({ "crawl": { "scope": { "exclude": ["https://shop.test/private/**"] } } }))]
#[case::keep_url_fragment(
    "crawl.keep_url_fragment",
    // Fragments are kept only on a tier that serves them (ADR 0120).
    json!({ "crawl": { "keep_url_fragment": true }, "fetch": { "tier": "auto" } })
)]
#[case::yield_eligibility("crawl.yield.eligibility", json!({ "crawl": { "yield": { "eligibility": "non_empty" } } }))]
#[case::yield_min_documents("crawl.yield.min_documents", json!({ "crawl": { "yield": { "min_documents": 1 } } }))]
#[case::yield_normalize_url("crawl.yield.normalize_url", json!({ "crawl": { "yield": { "normalize_url": "strip_query" } } }))]
#[case::yield_output("crawl.yield.output", json!({ "crawl": { "yield": { "output": "documents" } } }))]
#[case::plugins("plugins", json!({ "plugins": { "kettle": { "settings": { "depth": 1 } } } }))]
#[case::warc_enabled("warc.enabled", json!({ "warc": { "enabled": true } }))]
#[case::warc_compression("warc.compression", json!({ "warc": { "compression": "none" } }))]
fn a_start_under_a_runs_id_that_changes_a_key_fixed_for_its_life_is_refused(
    #[case] key: &str,
    #[case] changed: Value,
    #[values(false, true)] began_changed: bool,
) {
    let env = TestEnv::new();
    let start = |settings: &Value| json!({ "run_id": "fixed", "seeds": seeds(1), "labels": { "page": {} }, "settings": settings });
    let (began, then) = if began_changed {
        (changed, json!({}))
    } else {
        (json!({}), changed)
    };

    let answers = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let mut answers = Vec::new();
            for settings in [&began, &then] {
                let answer = client
                    .call("crawl.start", start(settings), &mut |_| Reply::Silent)
                    .await;
                answers.push(outcome(&answer));
            }
            answers
        },
    );

    assert_eq!(
        answers,
        [
            json!("new"),
            json!(["setting_not_applicable", key, "a new Run"]),
        ]
    );
}

/// A resume of a paused crawl that changes a key fixed for its life is
/// refused, and one that gives none of them resumes it: a key a resume
/// leaves out is no change.
///
/// Covers: `story:3-172`, `error:setting_not_applicable`, `operation:run.resume`, `setting:crawl.continuous.enabled`, `setting:crawl.scope.strategy`, `setting:crawl.scope.include`, `setting:crawl.scope.exclude`, `setting:crawl.keep_url_fragment`, `setting:crawl.yield.eligibility`, `setting:crawl.yield.min_documents`, `setting:crawl.yield.normalize_url`, `setting:crawl.yield.output`, `setting:plugins`, `setting:warc.enabled`, `setting:warc.compression`
#[rstest::rstest]
#[case::continuous("crawl.continuous.enabled", json!({ "crawl": { "continuous": { "enabled": true } } }))]
#[case::strategy("crawl.scope.strategy", json!({ "crawl": { "scope": { "strategy": "same_domain" } } }))]
#[case::include("crawl.scope.include", json!({ "crawl": { "scope": { "include": ["https://shop.test/page/**"] } } }))]
#[case::exclude("crawl.scope.exclude", json!({ "crawl": { "scope": { "exclude": ["https://shop.test/admin/**"] } } }))]
#[case::keep_url_fragment(
    "crawl.keep_url_fragment",
    json!({ "crawl": { "keep_url_fragment": true }, "fetch": { "tier": "auto" } })
)]
#[case::yield_eligibility("crawl.yield.eligibility", json!({ "crawl": { "yield": { "eligibility": "non_empty" } } }))]
#[case::yield_min_documents("crawl.yield.min_documents", json!({ "crawl": { "yield": { "min_documents": 1 } } }))]
#[case::yield_normalize_url("crawl.yield.normalize_url", json!({ "crawl": { "yield": { "normalize_url": "strip_query" } } }))]
#[case::yield_output("crawl.yield.output", json!({ "crawl": { "yield": { "output": "documents" } } }))]
#[case::plugins("plugins", json!({ "plugins": { "kettle": { "settings": { "depth": 1 } } } }))]
#[case::warc_enabled("warc.enabled", json!({ "warc": { "enabled": true } }))]
#[case::warc_compression("warc.compression", json!({ "warc": { "compression": "none" } }))]
fn a_resume_that_changes_a_key_fixed_for_the_runs_life_is_refused(
    #[case] key: &str,
    #[case] changed: Value,
) {
    let env = TestEnv::new();
    let resume = |settings: Value| json!({ "run_id": "paused", "settings": settings });

    let answers = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "paused",
                        "seeds": seeds(1),
                        "labels": { "page": {} },
                        "settings": { "crawl": { "scope": { "exclude": ["https://shop.test/private/**"] } } },
                    }),
                    &mut answer_all,
                )
                .await;
            client
                .call("run.pause", json!({ "run_id": "paused" }), &mut answer_all)
                .await;
            let mut answers = Vec::new();
            for settings in [changed, json!({})] {
                let answer = client
                    .call("run.resume", resume(settings), &mut answer_all)
                    .await;
                answers.push(outcome(&answer));
            }
            answers
        },
    );

    assert_eq!(
        answers,
        [
            json!(["setting_not_applicable", key, "a new Run"]),
            json!("resumed"),
        ]
    );
}

/// The first visit is committed, so only Continuous mode keeps this Run alive.
///
/// Covers: `story:3-172`, `setting:crawl.continuous.enabled`, `setting:crawl.scope.exclude`, `setting:crawl.retry.max`, `operation:run.resume`, `operation:run.progress`, `operation:config.explain`
#[test]
fn a_resume_keeps_the_continuous_crawls_next_visit_without_repeating_its_settings() {
    let env = TestEnv::new();
    let run_id = "continuous";
    let id = json!({ "run_id": run_id });
    let excluded = json!(["https://shop.test/one%20two%20three/**"]);
    let idle = |progress: &Value| progress["idle"] == true;

    crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": run_id,
                        "seeds": seeds(1),
                        "labels": { "page": { "settings": { "revisit": {
                            "policy": { "kind": "every", "interval": 86_400_000 },
                        } } } },
                        "settings": { "crawl": {
                            "continuous": { "enabled": true },
                            "scope": { "exclude": excluded },
                            "retry": { "max": 1 },
                        } },
                    }),
                    &mut answer_all,
                )
                .await;
            assert_eq!(outcome(&started), "new", "{started}");
            let before = first_showing(client, run_id, idle, &mut answer_all).await;
            assert!(before["next_due_at"].is_string(), "{before}");
            let paused = client.call("run.pause", id.clone(), &mut answer_all).await;
            assert_eq!(paused["result"]["stop_reason"]["kind"], "pause");

            let changed = client
                .call(
                    "run.resume",
                    json!({
                        "run_id": run_id,
                        "settings": { "crawl": { "continuous": { "enabled": false } } }
                    }),
                    &mut answer_all,
                )
                .await;
            assert_eq!(
                outcome(&changed),
                json!([
                    "setting_not_applicable",
                    "crawl.continuous.enabled",
                    "a new Run"
                ])
            );

            let resumed = client.call("run.resume", id.clone(), &mut answer_all).await;
            assert_eq!(outcome(&resumed), "resumed", "{resumed}");
            let after = first_showing(client, run_id, idle, &mut answer_all).await;
            assert_eq!(after["lifecycle"], "running", "{after}");
            assert_eq!(after["next_due_at"], before["next_due_at"]);
            let explained = client
                .call(
                    "config.explain",
                    json!({
                        "run_id": run_id,
                        "keys": ["crawl.continuous.enabled", "crawl.scope.exclude", "crawl.retry.max"]
                    }),
                    &mut answer_all,
                )
                .await;
            let value = |key: &str| {
                &explained["result"]["settings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|setting| setting["key"] == key)
                    .unwrap()["value"]
            };
            assert_eq!(value("crawl.continuous.enabled"), &json!(true));
            assert_eq!(value("crawl.scope.exclude"), &excluded);
            assert_eq!(value("crawl.retry.max"), &json!(super::POLICY.retry_max));
            let finished = client.call("run.finish", id, &mut answer_all).await;
            assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
        },
    );
}

/// The Run cannot change its WARC folder or grant itself access to the
/// original folder once the configuration stops supplying it.
///
/// Covers: `story:3-172`, `error:setting_not_applicable`, `error:setting_locked`, `operation:run.resume`, `setting:warc.folder`
#[test]
fn a_resume_that_changes_warc_folder_in_configuration_is_refused() {
    let env = TestEnv::new();
    let config_dir = env.home().join("1");
    std::fs::create_dir_all(&config_dir).unwrap();
    let folder_a = env.folder().join("warc-a");
    let folder_b = env.folder().join("warc-b");
    std::fs::write(
        config_dir.join("configuration.toml"),
        format!(
            "version = \"0.1\"\n\n[settings]\nwarc.folder = {}\n",
            serde_json::to_string(&folder_a.display().to_string()).unwrap()
        ),
    )
    .unwrap();

    crawl(
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "warc-folder-fixed",
                        "seeds": seeds(1),
                        "labels": { "page": {} },
                        "settings": {},
                    }),
                    &mut answer_all,
                )
                .await;
            client
                .call(
                    "run.pause",
                    json!({ "run_id": "warc-folder-fixed" }),
                    &mut answer_all,
                )
                .await;
        },
    );

    std::fs::write(
        config_dir.join("configuration.toml"),
        format!(
            "version = \"0.1\"\n\n[settings]\nwarc.folder = {}\n",
            serde_json::to_string(&folder_b.display().to_string()).unwrap()
        ),
    )
    .unwrap();
    let resume = || {
        crawl(
            || default_dependencies(&env, RunStateOptions::default()),
            async |client| {
                let answer = client
                    .call(
                        "run.resume",
                        json!({ "run_id": "warc-folder-fixed", "settings": {} }),
                        &mut answer_all,
                    )
                    .await;
                outcome(&answer)
            },
        )
    };
    assert_eq!(
        resume(),
        json!(["setting_not_applicable", "warc.folder", "a new Run"])
    );
    std::fs::write(config_dir.join("configuration.toml"), "version = \"0.1\"\n").unwrap();
    let missing = resume();
    assert_eq!(missing[0], "setting_locked", "{missing}");
    assert_eq!(missing[1], "warc.folder");
}

/// Covers: `operation:run.resume`, `error:run_state_unavailable`, `setting:crawl.scope.exclude`
#[test]
fn a_failed_preflight_read_leaves_the_run_and_its_fixed_settings_for_the_next_resume() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("preflight"), env.seed()).unwrap();
    let id = json!({ "run_id": "faulted" });
    let excluded = json!(["https://a.test/private/**"]);
    crawl(
        || {
            dependencies(
                &env,
                RunStateOptions {
                    vfs: Some(vfs.name().to_owned()),
                    ..RunStateOptions::default()
                },
            )
        },
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "faulted", "seeds": seeds(1), "labels": { "page": {} },
                        "settings": { "crawl": { "keep_alive": true, "scope": { "exclude": excluded } } }
                    }),
                    &mut answer_all,
                )
                .await;
            assert_eq!(started["result"]["started_as"], "new");
            let paused = client.call("run.pause", id.clone(), &mut answer_all).await;
            assert_eq!(paused["result"]["stop_reason"]["kind"], "pause", "{paused}");

            // Let SQLite open the file, then fail its first read exactly once.
            vfs.fail_at(vfs.operations() + 1, IoFault::Error);
            let refused = client.call("run.resume", id, &mut answer_all).await;
            assert_eq!(
                refused["error"]["data"]["code"], "run_state_unavailable",
                "{refused}"
            );
            let resumed = client
                .call(
                    "run.resume",
                    json!({ "run_id": "faulted", "settings": { "crawl": { "keep_alive": true } } }),
                    &mut answer_all,
                )
                .await;
            assert_eq!(resumed["result"]["started_as"], "resumed", "{resumed}");
            let progress = client
                .call(
                    "run.progress",
                    json!({ "run_id": "faulted" }),
                    &mut answer_all,
                )
                .await;
            assert_eq!(progress["result"]["epoch"], 2, "{progress}");
            let explained = client
                .call(
                    "config.explain",
                    json!({ "run_id": "faulted", "keys": ["crawl.scope.exclude"] }),
                    &mut answer_all,
                )
                .await;
            assert_eq!(explained["result"]["settings"][0]["value"], excluded);
        },
    );
}

/// Covers: `operation:run.resume`, `error:run_state_unavailable`
#[rstest::rstest]
#[case::masked_keys(
    "UPDATE run SET fixed_settings = ?1",
    r#"{"plugins":{},"$masked":"plugins"}"#
)]
#[case::inputs("UPDATE run SET inputs = ?1", "{")]
#[case::recipe("UPDATE run SET inputs = ?1", r#"{"recipe":{}}"#)]
#[case::recording("UPDATE run SET inputs = ?1", r#"{"recording":{}}"#)]
fn a_resume_refuses_malformed_preflight_data(#[case] update: &str, #[case] damaged: &str) {
    let env = TestEnv::new();
    let open = || dependencies(&env, RunStateOptions::default());
    let id = json!({ "run_id": "damaged" });
    crawl(open, async |client| {
        client
            .call(
                "crawl.start",
                json!({
                    "run_id": "damaged", "seeds": seeds(1), "labels": { "page": {} },
                    "settings": { "crawl": { "keep_alive": true } }
                }),
                &mut answer_all,
            )
            .await;
        let paused = client.call("run.pause", id.clone(), &mut answer_all).await;
        assert_eq!(paused["result"]["stop_reason"]["kind"], "pause");
    });
    run_file(&env, "damaged")
        .execute(update, [damaged])
        .unwrap();
    let refused = crawl(open, async |client| {
        client.call("run.resume", id, &mut answer_all).await
    });
    assert_eq!(refused["error"]["data"]["code"], "run_state_unavailable");
    let epoch: i64 = run_file(&env, "damaged")
        .query_row("SELECT epoch FROM run", [], |row| row.get(0))
        .unwrap();
    assert_eq!(epoch, 1);
}

/// Enabling `session.attended.enabled` on a crawl's Session pool is refused with
/// `setting_not_applicable` naming `session.attended.enabled` before the crawl starts
/// (#1696, ADR 0151).
///
/// Covers: `setting:session.attended.enabled`, `error:setting_not_applicable`, `operation:crawl.start`
#[test]
fn crawl_start_refuses_session_attended_on_a_crawls_session_pool() {
    let env = TestEnv::new();
    let refused = crawl(
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "crawl-attended-refused",
                        "seeds": seeds(1),
                        "labels": { "page": {} },
                        "settings": { "session": { "attended": { "enabled": true } } }
                    }),
                    &mut answer_all,
                )
                .await
        },
    );
    assert_eq!(
        (
            &refused["error"]["data"]["code"],
            &refused["error"]["data"]["key"],
        ),
        (
            &json!("setting_not_applicable"),
            &json!("session.attended.enabled")
        ),
        "{refused}"
    );
}

/// Enabling `session.attended.enabled` on `crawl.run_handler` or `crawl.run_hook` is
/// refused with `setting_not_applicable` naming `session.attended.enabled` (ADR 0151).
#[test]
fn crawl_run_handler_and_run_hook_refuse_session_attended() {
    let env = TestEnv::new();
    let (handler_refused, hook_refused) = crawl(
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            let handler = client
                .call(
                    "crawl.run_handler",
                    json!({
                        "url": "https://shop.test/item/1",
                        "label": "page",
                        "labels": { "page": {} },
                        "settings": { "session": { "attended": { "enabled": true } } },
                        "response": {
                            "status": 200,
                            "headers": {},
                            "body": ""
                        }
                    }),
                    &mut answer_all,
                )
                .await;
            let hook = client
                .call(
                    "crawl.run_hook",
                    json!({
                        "hook": "on_page",
                        "url": "https://shop.test/item/1",
                        "label": "page",
                        "labels": { "page": {} },
                        "hooks": [{ "name": "on_page", "stage": "after_response" }],
                        "settings": { "session": { "attended": { "enabled": true } } },
                        "response": {
                            "status": 200,
                            "headers": {},
                            "body": ""
                        }
                    }),
                    &mut answer_all,
                )
                .await;
            (handler, hook)
        },
    );
    assert_eq!(
        (
            &handler_refused["error"]["data"]["code"],
            &handler_refused["error"]["data"]["key"],
        ),
        (
            &json!("setting_not_applicable"),
            &json!("session.attended.enabled")
        ),
        "{handler_refused}"
    );
    assert_eq!(
        (
            &hook_refused["error"]["data"]["code"],
            &hook_refused["error"]["data"]["key"],
        ),
        (
            &json!("setting_not_applicable"),
            &json!("session.attended.enabled")
        ),
        "{hook_refused}"
    );
}
