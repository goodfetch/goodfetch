//! A handler's failure kept in run state holds no value the Run resolved
//! (spec #564): the details a handler's error carries, here holding the
//! Run's key-encryption key, which `run_state.key_reference` names, are
//! kept with `%run_state.key_reference%` in its place.

use std::ffi::OsString;

use goodfetch_engine::Dependencies;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_test_support::{Canaries, Output, SecretKind, TestEnv};
use serde_json::{Value, json};

use super::{Client, Reply, answer_all, crawl, default_dependencies, run_file, seeds};

/// The variable the Run's key-encryption key is read from.
const KEY_VARIABLE: &str = "GF_TEST_RUN_KEY";

/// `env`'s dependencies, whose environment holds `key`, which the user
/// configuration names by reference, with no retry.
fn keyed(env: &TestEnv, key: &str) -> Dependencies {
    let folder = env.home().join("1");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("configuration.toml"),
        format!(
            "version = \"0.1\"\n\n[settings]\nrun_state.key_reference = \"env:{KEY_VARIABLE}\"\ncrawl.retry.max = 0\n"
        ),
    )
    .unwrap();
    Dependencies {
        environment: [(OsString::from(KEY_VARIABLE), OsString::from(key))].into(),
        ..default_dependencies(env, RunStateOptions::default())
    }
}

/// Covers: `story:4-56`, `error:handler_failed`
#[test]
fn a_handlers_failure_is_kept_without_a_value_the_run_resolved() {
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let key = canaries.plant(SecretKind::RunDataKey).value().to_owned();
    let details = json!({ "page_said": format!("the key is {key}") });

    crawl(
        || keyed(&env, &key),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({ "run_id": "reflected", "seeds": seeds(1), "labels": { "page": {} } }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let mut handler =
                |_: &serde_json::Value| Reply::FailsWith("handler_failed", false, details.clone());
            client
                .call("run.finish", json!({ "run_id": "reflected" }), &mut handler)
                .await
        },
    );

    let kept: String = run_file(&env, "reflected")
        .query_row("SELECT details FROM attempt_errors", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        (
            kept,
            canaries
                .leaks(&[Output::Path(&env.home().join("1").join("runs"))])
                .unwrap()
        ),
        (
            json!({ "page_said": "the key is %run_state.key_reference%" }).to_string(),
            Vec::new()
        )
    );
}

fn plugin_settings(value: &str) -> Value {
    json!({ "plugins": { "kettle": {
        "settings": { "items": [{ "value": format!("prefix-{value}") }] }
    } } })
}

fn start_with(settings: &Value) -> Value {
    json!({ "run_id": "masked", "seeds": seeds(1), "labels": { "page": {} }, "settings": settings })
}

/// Keep the key's Mask active even after the second Run gives up its writer.
async fn start_under_mask(client: &mut Client, settings: &Value) {
    let holder = client
        .call(
            "crawl.start",
            json!({
                "run_id": "holder", "seeds": seeds(1), "labels": { "page": {} },
                "settings": { "crawl": { "keep_alive": true } }
            }),
            &mut answer_all,
        )
        .await;
    assert_eq!(holder["result"]["started_as"], "new");
    let started = client
        .call("crawl.start", start_with(settings), &mut |_| Reply::Silent)
        .await;
    assert_eq!(started["result"]["started_as"], "new");
}

/// Covers: `story:3-172`, `setting:plugins`, `error:setting_not_applicable`
#[rstest::rstest]
#[case::start("crawl.start")]
#[case::resume("run.resume")]
#[case::retry("run.retry_failed")]
fn a_fixed_setting_distinguishes_a_mask_replacement_from_the_same_literal(
    #[case] method: &str,
    #[values(true, false)] began_masked: bool,
) {
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let key = canaries.plant(SecretKind::RunDataKey).value().to_owned();
    let masked = plugin_settings(&key);
    let literal = plugin_settings("%run_state.key_reference%");
    let (began, changed) = if began_masked {
        (&masked, &literal)
    } else {
        (&literal, &masked)
    };
    let refused = crawl(
        || keyed(&env, &key),
        async |client| {
            start_under_mask(client, began).await;
            let finished = client
                .call("run.finish", json!({ "run_id": "masked" }), &mut |_| {
                    Reply::Fails("handler_failed", false)
                })
                .await;
            assert_eq!(finished["result"]["lifecycle"], "finished");
            let params = if method == "crawl.start" {
                start_with(changed)
            } else {
                json!({ "run_id": "masked", "settings": changed })
            };
            client.call(method, params, &mut answer_all).await
        },
    );
    assert_eq!(refused["error"]["data"]["code"], "setting_not_applicable");
    assert_eq!(refused["error"]["data"]["key"], "plugins");
}

/// Covers: `operation:run.resume`, `setting:plugins`, `error:run_in_use`
#[rstest::rstest]
#[case::live(None, "run_in_use")]
#[case::finished(Some("run.finish"), "ended")]
fn an_omitted_masked_key_is_not_needed_when_resume_leaves_a_run_alone(
    #[case] end: Option<&str>,
    #[case] expected: &str,
) {
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let key = canaries.plant(SecretKind::RunDataKey).value().to_owned();
    let id = json!({ "run_id": "masked" });
    let answer = crawl(
        || keyed(&env, &key),
        async |client| {
            start_under_mask(client, &plugin_settings(&key)).await;
            if let Some(method) = end {
                let report = client.call(method, id.clone(), &mut answer_all).await;
                assert_eq!(report["result"]["lifecycle"], "finished");
            }
            client.call("run.resume", id, &mut answer_all).await
        },
    );
    let outcome = answer["error"]["data"]["code"]
        .as_str()
        .or_else(|| answer["result"]["started_as"].as_str());
    assert_eq!(outcome, Some(expected));
}

/// A kept Mask replacement cannot be reused as a Plugin setting, even
/// inside an array. An explicit value still compares under the live Mask.
///
/// Covers: `story:3-172`, `setting:plugins`, `operation:run.resume`, `error:setting_not_applicable`
#[test]
fn a_resume_requires_a_fixed_key_whose_nested_value_was_masked() {
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let key = canaries.plant(SecretKind::RunDataKey).value().to_owned();
    let settings = plugin_settings(&key);
    let id = json!({ "run_id": "masked" });

    let (omitted, supplied) = crawl(
        || keyed(&env, &key),
        async |client| {
            start_under_mask(client, &settings).await;
            let paused = client.call("run.pause", id.clone(), &mut answer_all).await;
            assert_eq!(paused["result"]["stop_reason"]["kind"], "pause");
            let omitted = client.call("run.resume", id, &mut answer_all).await;
            let supplied = client
                .call(
                    "run.resume",
                    json!({ "run_id": "masked", "settings": settings }),
                    &mut answer_all,
                )
                .await;
            (omitted, supplied)
        },
    );
    let kept: String = run_file(&env, "masked")
        .query_row("SELECT fixed_settings FROM run", [], |row| row.get(0))
        .unwrap();
    let fixed: Value = serde_json::from_str(&kept).unwrap();
    assert_eq!(
        fixed["plugins"]["kettle"]["settings"]["items"][0]["value"],
        "prefix-%run_state.key_reference%"
    );
    assert_eq!(omitted["error"]["data"]["code"], "setting_not_applicable");
    assert_eq!(omitted["error"]["data"]["key"], "plugins");
    assert_eq!(supplied["result"]["started_as"], "resumed", "{supplied}");
}
