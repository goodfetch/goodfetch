//! What every start from a Client is checked for (ADRs 0036, 0078 and
//! 0102): a Schedule's reserved tags are refused, a `detached` start on an
//! engine that ends with its Connection fails with `detach_unsupported`,
//! and a detached Run on the Daemon outlives the Connection that started
//! it. A `run.start`'s own `timeout` bounds its Run, on a fresh clock when
//! it resumes, and its Plan file and Response recording are inputs a start
//! naming the Run again gives unchanged.

use std::collections::BTreeMap;

use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, PROTOCOL_VERSION, Product, Reach, Stability,
    schema_of,
};
use goodfetch_protocol::run::{RunId, RunKind, Tags};
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use serde_json::{Value, json};

use super::daemon::{cli_hello, daemon, opened, sdk_hello, the_pick};
use super::run::{call, index_row};
use super::{attached_on, engine_with, hello};
use crate::call_error::CallError;
use crate::composition::{CallContext, Contribution, Handler};
use crate::runs::{EndedBy, Start, Started};

/// Starts the Run its params' `run_id` names, detached when they say so,
/// which `run.finish` ends.
const START: Operation = Operation {
    name: "test.start",
    description: "Starts a Run, detached when the params say so.",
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

fn starting() -> Contribution {
    Contribution::new("test-start").with_handler(Handler::new(
        &START,
        |params: Value, context: CallContext| async move {
            let detached = params["detached"] == json!(true);
            let started = context
                .runs()
                .start(Start {
                    run_id: Some(RunId::parse(params["run_id"].as_str().unwrap()).unwrap()),
                    tags: Tags::default(),
                    kind: RunKind::Collie,
                    needs: Product::Collie,
                    inputs: BTreeMap::new(),
                    ended_by: EndedBy::Finish,
                    initialize: None,
                    policy_version: None,
                    weakened: Vec::new(),
                    binding: None,
                    clean_up_digest: None,
                    checkpoint_interval: None,
                    timeout: None,
                    settings: None,
                    detached,
                })
                .await
                .unwrap();
            match started {
                Started::New(run) => Ok::<Value, CallError>(json!({
                    "run_id": run.identity.id().to_string(),
                    "started_as": "new",
                })),
                Started::Interrupted(run_id) => {
                    let resumed = context
                        .runs()
                        .resume(crate::runs::Resume {
                            run_id,
                            checkpoint: None,
                            checkpoint_interval: None,
                            timeout: None,
                            settings: None,
                            retry_failed: false,
                            redeclared: true,
                            detached,
                            accept_plugin_change: Vec::new(),
                            accepted_by: None,
                        })
                        .await
                        .unwrap();
                    let crate::runs::Resumed::New { run, .. } = resumed else {
                        panic!("expected resumed Run");
                    };
                    Ok(json!({
                        "run_id": run.identity.id().to_string(),
                        "started_as": "resumed",
                    }))
                }
                Started::Ended(_) => panic!("the Run already ended"),
            }
        },
    ))
}

/// Sends `method` with `params` on an Attached engine, the first call of
/// its Connection, and answers the reply.
fn attached_call(env: &TestEnv, method: &str, params: Value) -> Value {
    attached_on(
        &engine_with(Product::Collie, None),
        env,
        |mut client| async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await;
            call(&mut client, 1, method, params).await
        },
    )
}

/// A Schedule's reserved tags are the Daemon's scheduler's alone, so a
/// start from a Client that carries one, whichever start, is refused before
/// any Run begins; a Recipe's tag and any other tag are not.
///
/// Covers: story:3-173
#[rstest]
/// Covers: operation:run.start
#[case::schedule("run.start", "goodfetch.schedule:nightly")]
/// Covers: operation:run.start
#[case::occurrence("run.start", "goodfetch.occurrence:2026-11-23T04:00:00Z")]
/// Covers: operation:run.start
#[case::trigger("run.start", "goodfetch.trigger:time")]
/// Covers: operation:run.start
#[case::creator("run.start", "goodfetch.creator:ada")]
/// Covers: operation:run.start
#[case::role("run.start", "goodfetch.role:watch")]
/// Covers: operation:recipe.start
#[case::recipe_start("recipe.start", "goodfetch.schedule:nightly")]
/// Covers: operation:catalog_run.start
#[case::catalog_run_start("catalog_run.start", "goodfetch.role:target")]
fn a_start_from_a_client_with_a_schedules_reserved_tag_is_invalid_params_and_starts_no_run(
    #[case] method: &str,
    #[case] tag: &str,
) {
    let env = TestEnv::new();
    let mut params = json!({ "run_id": "tagged", "tags": ["nightly", tag] });
    match method {
        "recipe.start" => params["recipe"] = json!("prices"),
        "catalog_run.start" => {
            params["target"] = json!({ "kind": "plan_replay", "plan": "plan.json" });
        }
        _ => {}
    }

    let refused = attached_call(&env, method, params);

    assert_eq!(
        (
            &refused["error"]["data"]["code"],
            env.home().join("1").exists(),
        ),
        (&json!("invalid_params"), false),
        "{refused}"
    );
}

/// A Recipe's tag, which its starter sets, and a tag that only looks
/// reserved start the Run.
///
/// Covers: story:3-173
#[rstest]
#[case::recipe("goodfetch.recipe:nightly-prices")]
#[case::no_key("goodfetch.schedule")]
#[case::other_prefix("schedule:nightly")]
fn a_start_with_a_tag_the_scheduler_does_not_reserve_starts(#[case] tag: &str) {
    let env = TestEnv::new();

    let started = attached_call(
        &env,
        "run.start",
        json!({ "run_id": "tagged", "tags": [tag] }),
    );

    assert_eq!(
        (
            &started["result"]["started_as"],
            index_row(&env, "tagged")["tags"].clone()
        ),
        (&json!("new"), json!([tag])),
        "{started}"
    );
}

/// An Attached engine, and the linked engine that serves its Connection
/// in-process the same way, ends with its Connection, so a `detached`
/// start fails with `detach_unsupported` whose `fix` names `engine:
/// daemon`, before any Run begins.
///
/// Covers: story:3-174, error:detach_unsupported
#[rstest]
#[case::recipe_start(json!({ "recipe": "prices", "detached": true }), "recipe.start")]
#[case::catalog_run_start(
    json!({ "target": { "kind": "plan_replay", "plan": "plan.json" }, "detached": true }),
    "catalog_run.start"
)]
fn a_detached_start_on_an_attached_engine_is_detach_unsupported_naming_the_daemon(
    #[case] params: Value,
    #[case] method: &str,
) {
    let env = TestEnv::new();

    let refused = attached_call(&env, method, params);

    assert_eq!(
        (
            &refused["error"]["data"]["code"],
            &refused["error"]["data"]["key"],
            refused["error"]["data"]["fix"]
                .as_str()
                .is_some_and(|fix| fix.contains("`engine: daemon`")),
            env.home().join("1").exists(),
        ),
        (&json!("detach_unsupported"), &json!("engine"), true, false),
        "{refused}"
    );
}

/// A start's own `timeout` is the Run's `timeout.run`, over the one its
/// Connection's settings give: past it the Run checkpoints and stops,
/// incomplete, and a start that resumes it counts its own on a fresh clock
/// (ADRs 0080 and 0102).
///
/// Covers: operation:run.start, setting:timeout.run
#[test]
fn a_starts_own_timeout_stops_the_run_with_a_checkpoint_and_a_resume_counts_it_afresh() {
    let env = TestEnv::new();
    let listed = &env;
    let mut short = hello("collie", "0.1");
    short["params"]["settings"] = json!({ "timeout": { "run": 1_000 } });
    let start = json!({ "run_id": "timed", "timeout": 60_000 });

    let (lifecycles, ended, resumed, again) = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            client.send(&[short]).await;
            client.next().await;
            let mut lifecycles = Vec::new();
            call(&mut client, 1, "run.start", start.clone()).await;
            tokio::time::sleep(std::time::Duration::from_secs(59)).await;
            lifecycles.push(index_row(listed, "timed")["lifecycle"].clone());
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let ended = call(&mut client, 2, "run.finish", json!({ "run_id": "timed" })).await;
            let resumed = call(&mut client, 3, "run.start", start).await;
            tokio::time::sleep(std::time::Duration::from_secs(59)).await;
            lifecycles.push(index_row(listed, "timed")["lifecycle"].clone());
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let again = call(&mut client, 4, "run.finish", json!({ "run_id": "timed" })).await;
            (lifecycles, ended, resumed, again)
        },
    );

    let ending = |report: &Value| {
        json!({
            "lifecycle": report["result"]["lifecycle"],
            "completeness": report["result"]["completeness"],
            "stop_reason": report["result"]["stop_reason"],
            "checkpoint": report["result"]["checkpoint"]["run_id"],
        })
    };
    let stopped = json!({
        "lifecycle": "stopped",
        "completeness": "incomplete",
        "stop_reason": { "kind": "timeout" },
        "checkpoint": "timed",
    });
    assert_eq!(
        (
            lifecycles,
            ending(&ended),
            resumed["result"]["started_as"].clone(),
            ending(&again),
        ),
        (
            vec![json!("running"), json!("running")],
            stopped.clone(),
            json!("resumed"),
            stopped,
        ),
        "{ended} {resumed} {again}"
    );
}

/// A start's `timeout` of `null` gives the Run none, whatever its
/// Connection's `timeout.run` says.
///
/// Covers: operation:run.start, setting:timeout.run
#[test]
fn a_starts_null_timeout_runs_past_the_timeout_its_settings_give() {
    let env = TestEnv::new();
    let listed = &env;
    let mut short = hello("collie", "0.1");
    short["params"]["settings"] = json!({ "timeout": { "run": 1_000 } });

    let lifecycle = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            client.send(&[short]).await;
            client.next().await;
            let start = json!({ "run_id": "unbounded", "timeout": null });
            call(&mut client, 1, "run.start", start).await;
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            index_row(listed, "unbounded")["lifecycle"].clone()
        },
    );

    assert_eq!(lifecycle, json!("running"));
}

/// A start's `timeout` of 0 would end the Run at once: it fails with
/// `setting_invalid`, whose `limit` comes from the argument and whose
/// `fix` gives the null form, and no Run begins.
///
/// Covers: operation:run.start, error:setting_invalid
#[test]
fn a_starts_zero_timeout_is_setting_invalid_from_the_argument_and_starts_no_run() {
    let env = TestEnv::new();

    let refused = attached_call(
        &env,
        "run.start",
        json!({ "run_id": "never", "timeout": 0 }),
    );

    let data = &refused["error"]["data"];
    assert_eq!(
        (
            &data["code"],
            &data["key"],
            &data["limit"]["origin"],
            data["fix"]
                .as_str()
                .is_some_and(|fix| fix.contains("`timeout: null`")),
            env.home().join("1").join("runs").join("never").exists(),
        ),
        (
            &json!("setting_invalid"),
            &json!("timeout.run"),
            &json!("argument"),
            true,
            false
        ),
        "{refused}"
    );
}

/// A Run's Plan file and its Response recording are inputs of the Run: a
/// start that names it again with either changed or left out fails with
/// `run_conflict` naming it, and one that gives both unchanged resumes it
/// (ADR 0102).
///
/// Minimal valid WARC 1.1 file with one `warcinfo` record.
const MINIMAL_WARC: &[u8] = b"WARC/1.1\r\nWARC-Type: warcinfo\r\nWARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000001>\r\nWARC-Date: 2026-01-05T09:00:00Z\r\nContent-Type: application/warc-fields\r\nContent-Length: 23\r\n\r\nsoftware: goodfetch/0.1\r\n\r\n";

/// Covers: operation:run.start, error:run_conflict
#[rstest]
#[case::same(json!({}), json!(null), json!("resumed"))]
#[case::other_plan(json!({ "plan": "other.plan.json" }), json!(["plan"]), json!(null))]
#[case::no_plan(json!({ "plan": null }), json!(["plan"]), json!(null))]
#[case::other_mode(
    json!({ "recording": { "mode": "record", "path": "SITE_WARC" } }),
    json!(["recording"]),
    json!(null)
)]
#[case::other_path(
    json!({ "recording": { "mode": "replay", "path": "OTHER_WARC" } }),
    json!(["recording"]),
    json!(null)
)]
fn a_start_naming_a_run_again_gives_its_plan_and_recording_unchanged(
    #[case] changed: Value,
    #[case] differences: Value,
    #[case] started_as: Value,
) {
    let env = TestEnv::new();
    let site_warc = env.folder().join("site.warc");
    let other_warc = env.folder().join("other.warc");
    std::fs::write(&site_warc, MINIMAL_WARC).unwrap();
    std::fs::write(&other_warc, MINIMAL_WARC).unwrap();
    let site_path = site_warc.to_string_lossy().into_owned();
    let other_path = other_warc.to_string_lossy().into_owned();
    let began = json!({
        "run_id": "planned",
        "plan": "prices.plan.json",
        "recording": { "mode": "replay", "path": site_path },
    });
    let mut again = began.clone();
    for (key, value) in changed.as_object().unwrap() {
        if value.is_null() {
            again.as_object_mut().unwrap().remove(key);
        } else {
            let mut value = value.clone();
            if let Some(path) = value.get("path").and_then(Value::as_str) {
                let resolved = match path {
                    "SITE_WARC" => site_path.as_str(),
                    "OTHER_WARC" => other_path.as_str(),
                    other => other,
                };
                value["path"] = json!(resolved);
            }
            again[key] = value;
        }
    }

    let resumed = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await;
            call(&mut client, 1, "run.start", began).await;
            call(&mut client, 2, "run.stop", json!({ "run_id": "planned" })).await;
            call(&mut client, 3, "run.start", again).await
        },
    );

    assert_eq!(
        (
            resumed["error"]["data"]["differences"].clone(),
            resumed["result"]["started_as"].clone(),
        ),
        (differences, started_as),
        "{resumed}"
    );
}

/// A detached Run belongs to no Connection, so the end of the SDK
/// program's Connection that started it leaves it running on the Daemon,
/// while the Run it started attached stops with it (ADRs 0078 and 0102).
///
/// Covers: story:3-174
#[test]
fn a_detached_run_on_the_daemon_outlives_the_connection_that_started_it() {
    let env = TestEnv::new();

    let (_, (live, kept)) = daemon(
        &engine_with(Product::Collie, Some(starting())),
        &env,
        the_pick(),
        |dialer| async move {
            let mut program = opened(&dialer, sdk_hello()).await;
            let detached = json!({ "run_id": "kept", "detached": true });
            call(&mut program, 1, "test.start", detached).await;
            call(&mut program, 2, "test.start", json!({ "run_id": "left" })).await;
            program.close().await;
            while program.next().await.is_some() {}
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            let mut next = opened(&dialer, cli_hello()).await;
            let status = call(&mut next, 1, "daemon.status", json!({})).await;
            let kept = call(&mut next, 2, "run.finish", json!({ "run_id": "kept" })).await;
            next.close().await;
            (
                status["result"]["live_runs"].clone(),
                kept["result"]["lifecycle"].clone(),
            )
        },
    );

    assert_eq!(
        (live, kept, index_row(&env, "left")["lifecycle"].clone()),
        (json!(1), json!("finished"), json!("stopped"))
    );
}

/// A detached start that resumes an interrupted Run on the Daemon leaves
/// the resumed Run belonging to no Connection, so closing the SDK
/// Connection that resumed it leaves it running (ADRs 0078 and 0102).
///
/// Covers: story:3-174
#[test]
fn a_detached_start_resuming_an_interrupted_run_on_the_daemon_outlives_its_connection() {
    let env = TestEnv::new();

    let (_, (started_as, live, finished)) = daemon(
        &engine_with(Product::Collie, Some(starting())),
        &env,
        the_pick(),
        |dialer| async move {
            let mut first = opened(&dialer, sdk_hello()).await;
            call(
                &mut first,
                1,
                "test.start",
                json!({ "run_id": "resumed-detached", "detached": true }),
            )
            .await;
            call(
                &mut first,
                2,
                "run.pause",
                json!({ "run_id": "resumed-detached" }),
            )
            .await;
            first.close().await;
            while first.next().await.is_some() {}

            let mut second = opened(&dialer, sdk_hello()).await;
            let resumed = call(
                &mut second,
                1,
                "test.start",
                json!({ "run_id": "resumed-detached", "detached": true }),
            )
            .await;
            second.close().await;
            while second.next().await.is_some() {}
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;

            let mut checker = opened(&dialer, cli_hello()).await;
            let status = call(&mut checker, 1, "daemon.status", json!({})).await;
            let finished = call(
                &mut checker,
                2,
                "run.finish",
                json!({ "run_id": "resumed-detached" }),
            )
            .await;
            checker.close().await;
            (
                resumed["result"]["started_as"].clone(),
                status["result"]["live_runs"].clone(),
                finished["result"]["lifecycle"].clone(),
            )
        },
    );

    assert_eq!(
        (started_as, live, finished),
        (json!("resumed"), json!(1), json!("finished"))
    );
}

/// A Collie engine refuses both `partitions` on `run.start` and the
/// `partitioned_crawl` Limit scope on `usage.set` with `not_in_product`
/// (ADRs 0054, 0087 and 0095).
///
/// Covers: story:3-120
#[test]
fn collie_refuses_partitions_and_partitioned_crawl_limit_scope_with_not_in_product() {
    let env = TestEnv::new();

    let (count_reply, auto_reply, scope_reply) = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await;
            let count_reply = call(
                &mut client,
                1,
                "run.start",
                json!({ "run_id": "p-count", "partitions": 2 }),
            )
            .await;
            let auto_reply = call(
                &mut client,
                2,
                "run.start",
                json!({ "run_id": "p-auto", "partitions": "auto" }),
            )
            .await;
            let scope_reply = call(
                &mut client,
                3,
                "usage.set",
                json!({
                    "scope": "partitioned_crawl",
                    "scope_id": "crawl-1",
                    "usage_kind": "requests",
                    "amount": 100,
                }),
            )
            .await;
            (count_reply, auto_reply, scope_reply)
        },
    );

    assert_eq!(
        (
            count_reply["error"]["data"]["code"].clone(),
            auto_reply["error"]["data"]["code"].clone(),
            scope_reply["error"]["data"]["code"].clone(),
        ),
        (
            json!("not_in_product"),
            json!("not_in_product"),
            json!("not_in_product"),
        ),
        "{count_reply}\n{auto_reply}\n{scope_reply}"
    );
}

/// An unreadable file, a non-WARC file and a WARC version the engine does not
/// read each fail `run.start` with `recording_invalid` (`ProgramError`),
/// naming the recording path and reason, and start no Run.
///
/// Covers: story:6-61, error:recording_invalid, operation:run.start
#[rstest]
#[case::unreadable(None)]
#[case::not_warc(Some(b"not a warc file at all\r\n".as_slice()))]
#[case::unsupported_version(Some(b"WARC/2.0\r\nWARC-Type: warcinfo\r\nContent-Length: 0\r\n\r\n\r\n\r\n".as_slice()))]
fn an_unreadable_non_warc_or_unsupported_version_recording_fails_start(
    #[case] contents: Option<&[u8]>,
) {
    let env = TestEnv::new();
    let file = env.folder().join("bad.warc");
    if let Some(bytes) = contents {
        std::fs::write(&file, bytes).unwrap();
    }
    let path = file.to_string_lossy().into_owned();
    let start_params = json!({
        "run_id": "bad-recording",
        "recording": { "mode": "replay", "path": path },
    });

    let (started, listed) = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await;
            let started = call(&mut client, 1, "run.start", start_params).await;
            let listed = call(&mut client, 2, "run.list", json!({})).await;
            (started, listed)
        },
    );

    assert_eq!(
        started["error"]["data"]["code"],
        json!("recording_invalid"),
        "started: {started}"
    );
    assert_eq!(started["error"]["data"]["retryable"], json!(false));
    assert_eq!(started["error"]["data"]["recording"], json!(path));
    assert!(
        started["error"]["data"]["reason"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty()),
        "reason missing: {started}"
    );
    assert_eq!(
        listed["result"]["runs"],
        json!([]),
        "no Run started: {listed}"
    );
}

/// Finishing a Run started in replay mode includes `recording` in its report.
///
/// Covers: story:6-52, operation:run.start, operation:run.finish
#[test]
fn a_replaying_run_includes_its_recording_in_its_report() {
    let env = TestEnv::new();
    let file = env.folder().join("site.warc");
    std::fs::write(&file, MINIMAL_WARC).unwrap();
    let path = file.to_string_lossy().into_owned();
    let start_params = json!({
        "run_id": "replayed-report",
        "recording": { "mode": "replay", "path": path },
    });

    let finished = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await;
            let started = call(&mut client, 1, "run.start", start_params).await;
            assert!(started["result"].is_object(), "started: {started}");
            call(
                &mut client,
                2,
                "run.finish",
                json!({ "run_id": "replayed-report" }),
            )
            .await
        },
    );

    let recording = &finished["result"]["recording"];
    assert_eq!(recording["mode"], json!("replay"), "report: {finished}");
    assert_eq!(recording["file"], json!(path));
    assert_eq!(recording["responses_used"], json!(0));
    assert_eq!(recording["written_by"], json!("goodfetch/0.1"));
}

fn start_recipe_run_contribution() -> Contribution {
    use goodfetch_protocol::catalog::ProtocolVersion;
    use goodfetch_protocol::recipe::{RECIPE_MANIFEST_VERSION, RecipeEntry, RecipeManifest};

    use crate::run::start_error;
    use crate::settings::Opening;

    const START_RECIPE: Operation = Operation {
        name: "test.start_recipe_run",
        description: "Test-only: opens settings with a RecipeManifest and calls Runs::start.",
        class: OperationClass::Read,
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
        arrived_in: ProtocolVersion { major: 0, minor: 1 },
    };

    Contribution::new("test-start-recipe-run").with_handler(Handler::new(
        &START_RECIPE,
        |params: Value, context| async move {
            let run_id = params["run_id"]
                .as_str()
                .map(|id| RunId::parse(id).unwrap());
            let recipe_digest = params["digest"].as_str().unwrap().to_owned();
            let project = params
                .get("project_path")
                .and_then(Value::as_str)
                .map(|path| goodfetch_protocol::settings::ProjectSettings {
                    path: path.to_owned(),
                    settings: serde_json::Map::new(),
                });
            let manifest = RecipeManifest {
                version: RECIPE_MANIFEST_VERSION,
                name: "pinned-recipe".to_owned(),
                product: Product::Collie,
                entry: RecipeEntry::Steps("steps.json".to_owned()),
                runtime: None,
                settings: serde_json::Map::new(),
                expose: BTreeMap::new(),
                plugins: BTreeMap::from([("kettle".to_owned(), recipe_digest)]),
            };
            let (settings, _) = context
                .engine()
                .settings()
                .open(Opening {
                    run: Some(Product::Collie),
                    project,
                    recipe: Some(manifest),
                    ..Opening::default()
                })
                .await
                .unwrap();
            let started = context
                .runs()
                .start(Start {
                    run_id,
                    tags: Tags::default(),
                    kind: RunKind::Collie,
                    needs: Product::Collie,
                    inputs: BTreeMap::new(),
                    ended_by: EndedBy::Finish,
                    initialize: None,
                    policy_version: None,
                    weakened: Vec::new(),
                    binding: None,
                    clean_up_digest: None,
                    checkpoint_interval: None,
                    timeout: None,
                    settings: Some(settings),
                    detached: false,
                })
                .await
                .map_err(start_error)?;
            let run_id = match started {
                Started::New(run) => run.identity.id().to_string(),
                Started::Interrupted(id) => id.to_string(),
                Started::Ended(ended) => ended.run_id.to_string(),
            };
            Ok(json!({ "run_id": run_id }))
        },
    ))
}

fn install_kettle_plugin(home: &std::path::Path, digest: &str) {
    let store = crate::plugin_store::PluginStore::new(home.join("plugins"));
    let staging = store.staging().unwrap();
    std::fs::write(
        staging.path().join("goodfetch-plugin.json"),
        json!({
            "manifest_version": "0.1",
            "name": "kettle",
            "version": "1.0.0",
            "kinds": ["extract"],
            "protocol": { "min": "0.1", "max": "0.1" },
            "entrypoint": "plugin",
            "network_level": "none",
        })
        .to_string(),
    )
    .unwrap();
    store.add("kettle", staging.path(), digest).unwrap();
}

/// Starting a Run from a Recipe whose `plugins` field pins third-party Plugins
/// by digest succeeds when the installed Plugin matches, fails with
/// `plugin_digest_mismatch` when it differs, and enforces Operator policy >
/// Plugin lockfile > Recipe precedence (ADR 0033, issue 935).
///
/// Covers: story:7-108, error:plugin_digest_mismatch, format:recipe-manifest
#[test]
fn a_recipe_run_start_enforces_plugin_digest_pins_and_precedence() {
    const DIGEST_A: &str =
        "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const DIGEST_B: &str =
        "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    let env = TestEnv::new();
    install_kettle_plugin(env.home(), DIGEST_A);
    let project_cfg = env.folder().join("goodfetch.toml");
    let lockfile_path = env.folder().join("goodfetch-plugins.lock");
    let policy_path = env.home().join("1").join("operator-policy.toml");
    std::fs::write(&project_cfg, "version = \"0.1\"\n").unwrap();
    let project_str = project_cfg.to_string_lossy().into_owned();
    let op = "test.start_recipe_run";

    let responses = attached_on(
        &engine_with(Product::Collie, Some(start_recipe_run_contribution())),
        &env,
        |mut client| async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await;
            let req = |run_id, digest| json!({ "run_id": run_id, "digest": digest, "project_path": project_str });
            let r1 = call(&mut client, 1, op, req("recipe-ok", DIGEST_A)).await;
            let r2 = call(&mut client, 2, op, req("recipe-bad", DIGEST_B)).await;
            std::fs::write(
                &lockfile_path,
                format!("version = \"0.1\"\n\n[[plugin]]\nname = \"kettle\"\nversion = \"1.0.0\"\ndigest = \"{DIGEST_B}\"\n"),
            )
            .unwrap();
            let r3 = call(&mut client, 3, op, req("recipe-lock", DIGEST_A)).await;
            std::fs::create_dir_all(policy_path.parent().unwrap()).unwrap();
            std::fs::write(
                &policy_path,
                format!("version = \"0.1\"\n\n[settings.plugins.kettle]\nallow = true\ndigest = \"{DIGEST_A}\"\n"),
            )
            .unwrap();
            let r4 = call(&mut client, 4, op, req("recipe-policy-ok", DIGEST_A)).await;
            let r5 = call(&mut client, 5, op, req("recipe-policy-bad", DIGEST_B)).await;
            [r1, r2, r3, r4, r5]
        },
    );

    let actual: Vec<_> = responses
        .iter()
        .map(|r| {
            (
                r["result"]["run_id"].as_str(),
                r["error"]["data"]["code"].as_str(),
                r["error"]["data"]["locked"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        actual,
        vec![
            (Some("recipe-ok"), None, None),
            (None, Some("plugin_digest_mismatch"), Some(DIGEST_B)),
            (None, Some("plugin_digest_mismatch"), Some(DIGEST_B)),
            (Some("recipe-policy-ok"), None, None),
            (None, Some("plugin_digest_mismatch"), Some(DIGEST_A)),
        ],
        "{responses:?}"
    );
}
