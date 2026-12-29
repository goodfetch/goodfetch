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
                    initialize_sealed: None,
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
                            redeclared: crate::runs::ReopenRedeclared::ALL,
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
/// Covers: `story:3-173`
#[rstest]
/// Covers: `operation:run.start`
#[case::schedule("run.start", "goodfetch.schedule:nightly")]
/// Covers: `operation:run.start`
#[case::occurrence("run.start", "goodfetch.occurrence:2026-11-23T04:00:00Z")]
/// Covers: `operation:run.start`
#[case::trigger("run.start", "goodfetch.trigger:time")]
/// Covers: `operation:run.start`
#[case::creator("run.start", "goodfetch.creator:ada")]
/// Covers: `operation:run.start`
#[case::role("run.start", "goodfetch.role:watch")]
/// Covers: `operation:recipe.start`
#[case::recipe_start("recipe.start", "goodfetch.schedule:nightly")]
/// Covers: `operation:catalog_run.start`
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
/// Covers: `story:3-173`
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
/// Covers: `story:3-174`, `error:detach_unsupported`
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
/// Covers: `operation:run.start`, `setting:timeout.run`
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
/// Covers: `operation:run.start`, `setting:timeout.run`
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
/// Covers: `operation:run.start`, `error:setting_invalid`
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

/// Covers: `operation:run.start`
#[rstest]
#[case::same(json!({}), json!(null), json!("resumed"))]
/// Covers: `error:run_conflict`
#[case::other_plan(json!({ "plan": "other.plan.json" }), json!(["plan"]), json!(null))]
/// Covers: `error:run_conflict`
#[case::no_plan(json!({ "plan": null }), json!(["plan"]), json!(null))]
/// Covers: `error:run_conflict`
#[case::other_mode(
    json!({ "recording": { "mode": "record", "path": "SITE_WARC" } }),
    json!(["recording"]),
    json!(null)
)]
/// Covers: `error:run_conflict`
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
/// Covers: `story:3-174`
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
/// Covers: `story:3-174`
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
/// Covers: `story:3-120`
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
/// Covers: `story:6-61`, `error:recording_invalid`, `operation:run.start`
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
/// Covers: `story:6-52`, `operation:run.start`, `operation:run.finish`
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

/// Dummy Foxhound `crawl.start` handler registered on a test Foxhound engine
/// to verify that `check_collie_recipe_operation` intercepts calls targeted at
/// a Collie-named Recipe run before dispatch, while non-Recipe runs reach it.
const TEST_CRAWL_START: Operation = Operation {
    name: "crawl.start",
    description: "Test stub for crawl.start.",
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

fn collie_recipe_manifest(name: &str) -> Value {
    json!({
        "version": "0.1",
        "name": name,
        "product": "collie",
        "entry": { "program": "index.js" },
        "runtime": { "language": "node", "version": "24" },
    })
}

/// On a Collie-named Recipe run, a Foxhound-only operation (`crawl.start`),
/// Plugin kind (`fetch.backend`) and Hook stage (`sample_crawled_page`) answer
/// `not_in_product` naming the Recipe and telling the author to name Foxhound
/// in the manifest, on both Collie and Foxhound engines; `install` is omitted
/// behind the gateway and on Foxhound's engine (ADR 0096).
#[rstest]
#[case::collie_local(Product::Collie, false, true)]
#[case::collie_gateway(Product::Collie, true, false)]
#[case::foxhound_local(Product::Foxhound, false, false)]
#[case::foxhound_gateway(Product::Foxhound, true, false)]
fn collie_recipe_run_refuses_foxhound_op_plugin_and_hook_with_recipe_wording(
    #[case] engine_product: Product,
    #[case] behind_gateway: bool,
    #[case] expect_install: bool,
) {
    let env = TestEnv::new();
    let extra = (engine_product == Product::Foxhound).then(|| {
        Contribution::new("test-foxhound-crawl").with_handler(Handler::new(
            &TEST_CRAWL_START,
            |_params: Value, _context: CallContext| async move {
                Ok::<Value, CallError>(json!({ "ok": true }))
            },
        ))
    });
    let (crawl_refused, plugin_refused, hook_refused, after_finish) = attached_on(
        &engine_with(engine_product, extra),
        &env,
        |mut client| async move {
            let mut hi = hello(engine_product.as_str(), "0.1");
            if behind_gateway {
                hi["params"]["surface"] = json!("cloud");
            }
            client.send(&[hi]).await;
            client.next().await;

            // Start a Collie-named Recipe run.
            let started = call(
                &mut client,
                1,
                "run.start",
                json!({
                    "run_id": "recipe-run",
                    "recipe": collie_recipe_manifest("prices"),
                }),
            )
            .await;
            assert_eq!(started["result"]["needs"], json!("collie"), "{started}");

            // Foxhound-only operation targeting that live Recipe run.
            let crawl_refused = call(
                &mut client,
                2,
                "crawl.start",
                json!({ "run_id": "recipe-run" }),
            )
            .await;

            // Finish the Recipe run and confirm non-Recipe crawl.start works on Foxhound.
            let finished = call(
                &mut client,
                3,
                "run.finish",
                json!({ "run_id": "recipe-run" }),
            )
            .await;
            assert!(finished.get("result").is_some(), "{finished}");
            let after_finish = call(&mut client, 4, "crawl.start", json!({})).await;

            // Foxhound Plugin kind (`fetch.backend`) on a Collie-named Recipe start.
            let plugin_refused = call(
                &mut client,
                5,
                "run.start",
                json!({
                    "recipe": collie_recipe_manifest("prices"),
                    "settings": { "fetch.backend": "custom" },
                }),
            )
            .await;

            // Foxhound Hook stage (`sample_crawled_page`) on a Collie-named Recipe start.
            let hook_refused = call(
                &mut client,
                6,
                "run.start",
                json!({
                    "recipe": collie_recipe_manifest("prices"),
                    "settings": {
                        "hooks": [{
                            "name": "sample",
                            "stage": "sample_crawled_page",
                            "plugin": "sampler",
                        }],
                    },
                }),
            )
            .await;

            (crawl_refused, plugin_refused, hook_refused, after_finish)
        },
    );

    for (label, reply, expected_requested) in [
        ("crawl.start", &crawl_refused, "crawl.start"),
        ("fetch.backend", &plugin_refused, "fetch.backend"),
        ("sample_crawled_page", &hook_refused, "sample_crawled_page"),
    ] {
        let data = &reply["error"]["data"];
        assert_eq!(data["code"], json!("not_in_product"), "{label}: {reply}");
        assert_eq!(data["product"], json!("collie"), "{label}: {reply}");
        assert_eq!(data["needs"], json!("foxhound"), "{label}: {reply}");
        assert_eq!(
            data["requested"],
            json!(expected_requested),
            "{label}: {reply}"
        );
        assert_eq!(data["recipe"], json!("prices"), "{label}: {reply}");
        assert!(
            data["fix"]
                .as_str()
                .is_some_and(|fix| fix.contains("product = \"foxhound\"")),
            "{label}: {reply}"
        );
        assert_eq!(
            data.get("install").is_some(),
            expect_install,
            "{label}: {reply}"
        );
    }

    if engine_product == Product::Foxhound {
        assert_eq!(after_finish["result"]["ok"], json!(true), "{after_finish}");
    }
}

/// A Foxhound-named Recipe on a local Collie engine keeps ADR 0087's `fix`
/// (with `install` and without `recipe` in details), and a non-plugin
/// Foxhound setting (`crawl.max_requests`) on a Collie-named Recipe on a
/// Foxhound engine keeps ADR 0083's `setting_not_applicable` (ADR 0096).
#[test]
fn foxhound_recipe_on_collie_keeps_adr_0087_and_crawl_setting_on_foxhound_keeps_not_applicable() {
    let env = TestEnv::new();
    let foxhound_manifest = json!({
        "version": "0.1",
        "name": "catalog-crawl",
        "product": "foxhound",
        "entry": { "program": "index.js" },
        "runtime": { "language": "node", "version": "24" },
    });

    let collie_refused = attached_call(&env, "run.start", json!({ "recipe": foxhound_manifest }));
    let data = &collie_refused["error"]["data"];
    assert_eq!(data["code"], json!("not_in_product"), "{collie_refused}");
    assert_eq!(
        data["requested"],
        json!("catalog-crawl"),
        "{collie_refused}"
    );
    assert!(data.get("recipe").is_none(), "{collie_refused}");
    assert!(data.get("install").is_some(), "{collie_refused}");

    let foxhound_refused = attached_on(
        &engine_with(Product::Foxhound, None),
        &env,
        |mut client| async move {
            client.send(&[hello("foxhound", "0.1")]).await;
            client.next().await;
            call(
                &mut client,
                1,
                "run.start",
                json!({
                    "recipe": collie_recipe_manifest("prices"),
                    "settings": { "crawl.max_requests": 10 },
                }),
            )
            .await
        },
    );
    assert_eq!(
        foxhound_refused["error"]["data"]["code"],
        json!("setting_not_applicable"),
        "{foxhound_refused}"
    );
}

const TEST_DATASET_QUERY: Operation = Operation {
    name: "dataset.query",
    description: "Test stub for dataset.query.",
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
    arrived_in: PROTOCOL_VERSION,
};

const TEST_RECORD_SEARCH: Operation = Operation {
    name: "record.search",
    description: "Test stub for record.search.",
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
    arrived_in: PROTOCOL_VERSION,
};

fn foxhound_ops_contribution() -> Contribution {
    Contribution::new("test-foxhound-ops")
        .with_handler(Handler::new(
            &TEST_CRAWL_START,
            |_params: Value, _context: CallContext| async move {
                Ok::<Value, CallError>(json!({ "ok": true }))
            },
        ))
        .with_handler(Handler::new(
            &TEST_DATASET_QUERY,
            |_params: Value, _context: CallContext| async move {
                Ok::<Value, CallError>(json!({ "rows": [] }))
            },
        ))
        .with_handler(Handler::new(
            &TEST_RECORD_SEARCH,
            |_params: Value, _context: CallContext| async move {
                Ok::<Value, CallError>(json!({ "hits": [] }))
            },
        ))
}

fn assert_recipe_not_in_product(label: &str, reply: &Value, expected_op: &str) {
    let data = &reply["error"]["data"];
    assert_eq!(data["code"], json!("not_in_product"), "{label}: {reply}");
    assert_eq!(data["recipe"], json!("prices"), "{label}: {reply}");
    assert_eq!(data["requested"], json!(expected_op), "{label}: {reply}");
}

fn start_and_pause_collie_recipe_run(env: &TestEnv, extra: Contribution) {
    let (started, query_before_pause, search_before_pause, paused) = attached_on(
        &engine_with(Product::Foxhound, Some(extra)),
        env,
        |mut client| async move {
            client.send(&[hello("foxhound", "0.1")]).await;
            client.next().await;

            let started = call(
                &mut client,
                1,
                "run.start",
                json!({
                    "run_id": "r-resume",
                    "recipe": collie_recipe_manifest("prices"),
                }),
            )
            .await;
            let query_before_pause = call(
                &mut client,
                2,
                "dataset.query",
                json!({ "sql": "SELECT 1", "runs": ["r-resume"] }),
            )
            .await;
            let search_before_pause = call(
                &mut client,
                3,
                "record.search",
                json!({ "text": "x", "runs": ["other-run", "r-resume"] }),
            )
            .await;
            let paused = call(&mut client, 4, "run.pause", json!({ "run_id": "r-resume" })).await;
            (started, query_before_pause, search_before_pause, paused)
        },
    );
    assert_eq!(started["result"]["needs"], json!("collie"), "{started}");
    assert!(paused.get("result").is_some(), "{paused}");
    assert_recipe_not_in_product("dataset.query", &query_before_pause, "dataset.query");
    assert_recipe_not_in_product("record.search", &search_before_pause, "record.search");
}

fn run_collie_recipe_resume_phase(env: &TestEnv, extra: Contribution) -> [Value; 7] {
    attached_on(
        &engine_with(Product::Foxhound, Some(extra)),
        env,
        |mut client| async move {
            client.send(&[hello("foxhound", "0.1")]).await;
            client.next().await;

            let replies = [
                call(&mut client, 1, "run.start", json!({ "run_id": "r-resume" })).await,
                call(
                    &mut client,
                    2,
                    "run.resume",
                    json!({ "run_id": "r-resume", "settings": { "crawl.max_requests": 10 } }),
                )
                .await,
                call(
                    &mut client,
                    3,
                    "run.resume",
                    json!({ "run_id": "r-resume", "settings": { "fetch.backend": "custom" } }),
                )
                .await,
                call(
                    &mut client,
                    4,
                    "run.resume",
                    json!({ "run_id": "r-resume" }),
                )
                .await,
                call(
                    &mut client,
                    5,
                    "crawl.start",
                    json!({ "run_id": "r-resume" }),
                )
                .await,
                call(
                    &mut client,
                    6,
                    "dataset.query",
                    json!({ "sql": "SELECT 1", "runs": ["r-resume"] }),
                )
                .await,
                call(
                    &mut client,
                    7,
                    "record.search",
                    json!({ "text": "x", "runs": ["r-resume"] }),
                )
                .await,
            ];
            let _ = call(
                &mut client,
                8,
                "run.finish",
                json!({ "run_id": "r-resume" }),
            )
            .await;
            replies
        },
    )
}

fn assert_resumed_collie_recipe_run(env: &TestEnv, extra: Contribution) {
    let [
        start_omit_recipe,
        resume_crawl_setting,
        resume_plugin_setting,
        resumed,
        crawl_after_resume,
        query_after_resume,
        search_after_resume,
    ] = run_collie_recipe_resume_phase(env, extra);

    assert_eq!(
        start_omit_recipe["error"]["data"]["code"],
        json!("run_conflict"),
        "{start_omit_recipe}"
    );
    assert_eq!(
        start_omit_recipe["error"]["data"]["differences"],
        json!(["recipe"]),
        "{start_omit_recipe}"
    );
    assert_eq!(
        resume_crawl_setting["error"]["data"]["code"],
        json!("setting_not_applicable"),
        "{resume_crawl_setting}"
    );
    assert_eq!(
        resume_plugin_setting["error"]["data"]["code"],
        json!("not_in_product"),
        "{resume_plugin_setting}"
    );
    assert_eq!(
        resume_plugin_setting["error"]["data"]["recipe"],
        json!("prices"),
        "{resume_plugin_setting}"
    );
    assert!(resumed.get("result").is_some(), "{resumed}");
    assert_recipe_not_in_product("crawl.start", &crawl_after_resume, "crawl.start");
    assert_recipe_not_in_product("dataset.query", &query_after_resume, "dataset.query");
    assert_recipe_not_in_product("record.search", &search_after_resume, "record.search");
}

/// A Collie-named Recipe run persists its `(name, product)` in run state,
/// refuses a `run.start` resume that omits `recipe`, restores Recipe identity
/// and `collie_recipes` on `run.resume`, and refuses Foxhound settings,
/// plugins, and multi-run operations (`dataset.query`, `record.search` via
/// `"runs"`) with recipe-worded `not_in_product` (ADR 0096).
#[test]
fn collie_recipe_run_persists_across_resume_and_intercepts_runs_array_ops() {
    let env = TestEnv::new();
    let extra = foxhound_ops_contribution();

    // Phase 1: start and pause a Collie-named Recipe run on a Foxhound engine.
    start_and_pause_collie_recipe_run(&env, extra.clone());

    // Phase 2: fresh engine instance; verify start-without-recipe conflicts,
    // resume refuses Foxhound settings & plugins, and resumed run still
    // intercepts crawl.start / dataset.query / record.search.
    assert_resumed_collie_recipe_run(&env, extra);
}

/// `run.start` validates an inline `recipe` manifest's format version, name,
/// entry path, runtime, and Product invariants before starting a Run
/// (ADRs 0030 and 0096).
#[test]
fn run_start_validates_inline_recipe_manifest() {
    let env = TestEnv::new();
    let cases = [
        (
            "bad_name",
            json!({ "version": "0.1", "name": "../../bad\n", "product": "collie", "entry": { "steps": "s.json" } }),
            "recipe_invalid",
            Some("name"),
        ),
        (
            "collie_crawl",
            json!({ "version": "0.1", "name": "prices", "product": "collie", "entry": { "crawl": "shop.crawl.json" } }),
            "recipe_invalid",
            Some("entry.crawl"),
        ),
        (
            "traversal",
            json!({ "version": "0.1", "name": "prices", "product": "collie", "entry": { "steps": "../../../etc/passwd" } }),
            "recipe_invalid",
            Some("entry.steps"),
        ),
        (
            "missing_runtime",
            json!({ "version": "0.1", "name": "prices", "product": "collie", "entry": { "program": "index.js" } }),
            "recipe_invalid",
            Some("runtime"),
        ),
        (
            "future_version",
            json!({ "version": "99.0", "name": "prices", "product": "collie", "entry": { "steps": "s.json" } }),
            "format_version_unsupported",
            None,
        ),
    ];
    let recipes: Vec<Value> = cases
        .iter()
        .map(|(_, recipe, _, _)| recipe.clone())
        .collect();
    let replies = attached_on(
        &engine_with(Product::Foxhound, None),
        &env,
        |mut client| async move {
            client.send(&[hello("foxhound", "0.1")]).await;
            client.next().await;
            let mut replies = Vec::with_capacity(recipes.len());
            for (index, recipe) in recipes.into_iter().enumerate() {
                let id = i64::try_from(index + 1).unwrap();
                replies.push(call(&mut client, id, "run.start", json!({ "recipe": recipe })).await);
            }
            replies
        },
    );

    for ((label, _, expected_code, expected_field), reply) in cases.iter().zip(&replies) {
        assert_eq!(
            reply["error"]["data"]["code"],
            json!(expected_code),
            "{label}: {reply}"
        );
        if let Some(field) = expected_field {
            assert_eq!(
                reply["error"]["data"]["field"],
                json!(field),
                "{label}: {reply}"
            );
        }
    }
}

/// Resuming a Collie-named Recipe run from a local Checkpoint file in the
/// per-install layout reads `recorded_recipe` without the install VFS and
/// refuses Foxhound crawl, plugin, and hook settings before succeeding
/// without them (ADR 0096).
#[test]
fn collie_recipe_resume_from_local_checkpoint_in_per_install_layout() {
    let origin = TestEnv::new();
    let dest = TestEnv::new();
    let extra = foxhound_ops_contribution();

    start_and_pause_collie_recipe_run(&origin, extra.clone());
    let checkpoint = origin
        .home()
        .join("1")
        .join("runs")
        .join("r-resume")
        .join("checkpoint.sqlite");
    assert!(
        checkpoint.is_file(),
        "expected local checkpoint at {checkpoint:?}"
    );

    let checkpoint_str = checkpoint.to_str().unwrap().to_owned();
    let [
        crawl_setting,
        plugin_setting,
        hook_setting,
        resumed,
        crawl_after_resume,
    ] = super::layout::per_install_on(
        &engine_with(Product::Foxhound, Some(extra)),
        &dest,
        |mut talk| async move {
            let replies = [
                talk.reply(
                    1,
                    "run.resume",
                    json!({
                        "run_id": "r-resume",
                        "checkpoint": checkpoint_str,
                        "settings": { "crawl.max_requests": 10 },
                    }),
                )
                .await,
                talk.reply(
                    2,
                    "run.resume",
                    json!({
                        "run_id": "r-resume",
                        "checkpoint": checkpoint_str,
                        "settings": { "fetch.backend": "custom" },
                    }),
                )
                .await,
                talk.reply(
                    3,
                    "run.resume",
                    json!({
                        "run_id": "r-resume",
                        "checkpoint": checkpoint_str,
                        "settings": {
                            "hooks": [{
                                "name": "sample",
                                "stage": "sample_crawled_page",
                                "plugin": "sampler",
                            }],
                        },
                    }),
                )
                .await,
                talk.reply(
                    4,
                    "run.resume",
                    json!({
                        "run_id": "r-resume",
                        "checkpoint": checkpoint_str,
                    }),
                )
                .await,
                talk.reply(5, "crawl.start", json!({ "run_id": "r-resume" }))
                    .await,
            ];
            let _ = talk
                .reply(6, "run.finish", json!({ "run_id": "r-resume" }))
                .await;
            replies
        },
    );

    assert_eq!(
        crawl_setting["error"]["data"]["code"],
        json!("setting_not_applicable"),
        "{crawl_setting}"
    );
    assert_recipe_not_in_product("fetch.backend", &plugin_setting, "fetch.backend");
    assert_recipe_not_in_product("sample_crawled_page", &hook_setting, "sample_crawled_page");
    assert!(resumed.get("result").is_some(), "{resumed}");
    assert_recipe_not_in_product("crawl.start", &crawl_after_resume, "crawl.start");
}

struct StubS3Server {
    port: u16,
    requests: std::sync::Arc<crate::sync::AtomicUsize>,
    stop: std::sync::Arc<crate::sync::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl StubS3Server {
    #[expect(
        clippy::disallowed_types,
        reason = "unit test runs a loopback HTTP S3 stub outside the Simulation"
    )]
    #[expect(
        clippy::disallowed_methods,
        reason = "unit test runs a loopback HTTP S3 stub on a background thread"
    )]
    fn start(payload: Vec<u8>) -> Self {
        use std::io::{Read as _, Write as _};
        use std::net::{Ipv4Addr, TcpListener};
        use std::sync::Arc;
        use std::time::Duration;

        use crate::sync::{AtomicBool, AtomicUsize, Ordering};

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let requests_bg = Arc::clone(&requests);
        let stop_bg = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut raw = Vec::new();
                let mut buf = [0_u8; 4096];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            raw.extend_from_slice(&buf[..n]);
                            if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                requests_bg.fetch_add(1, Ordering::AcqRel);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&payload);
            }
        });
        Self {
            port,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn request_count(&self) -> usize {
        self.requests.load(crate::sync::Ordering::Acquire)
    }
}

impl Drop for StubS3Server {
    #[expect(
        clippy::disallowed_types,
        reason = "unit test wakes its loopback HTTP S3 stub on drop"
    )]
    fn drop(&mut self) {
        self.stop.store(true, crate::sync::Ordering::Release);
        let _ = std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn leftover_staged_checkpoints(env: &TestEnv, run_id: &str) -> Vec<String> {
    let dir = env.home().join("1").join("runs").join(run_id);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.starts_with(".resume-checkpoint-").then_some(name)
        })
        .collect()
}

fn real_time_dependencies(env: &TestEnv) -> crate::engine::Dependencies {
    let mut deps = super::dependencies(env);
    deps.clock = crate::clock::Clock::system();
    deps
}

fn run_foxhound_remote_resume_phase(
    env: &TestEnv,
    extra: Contribution,
    object_url: &'static str,
    endpoint: String,
) -> [Value; 5] {
    super::attached_on_runtime(
        &goodfetch_test_support::real_time_runtime(),
        &engine_with(Product::Foxhound, Some(extra)),
        || real_time_dependencies(env),
        |mut client| async move {
            let mut hi = hello("foxhound", "0.1");
            hi["params"]["settings"] = json!({
                "egress.private_ranges": ["127.0.0.1/32"],
            });
            client.send(&[hi]).await;
            client.next().await;

            let replies = [
                call(
                    &mut client,
                    1,
                    "run.resume",
                    json!({
                        "run_id": "r-resume",
                        "checkpoint": object_url,
                        "settings": {
                            "checkpoint.object_storage.s3.endpoint": endpoint,
                            "crawl.max_requests": 10,
                        },
                    }),
                )
                .await,
                call(
                    &mut client,
                    2,
                    "run.resume",
                    json!({
                        "run_id": "r-resume",
                        "checkpoint": object_url,
                        "settings": {
                            "checkpoint.object_storage.s3.endpoint": endpoint,
                            "fetch.backend": "custom",
                        },
                    }),
                )
                .await,
                call(
                    &mut client,
                    3,
                    "run.resume",
                    json!({
                        "run_id": "r-resume",
                        "checkpoint": object_url,
                        "settings": {
                            "checkpoint.object_storage.s3.endpoint": endpoint,
                            "hooks": [{
                                "name": "sample",
                                "stage": "sample_crawled_page",
                                "plugin": "sampler",
                            }],
                        },
                    }),
                )
                .await,
                call(
                    &mut client,
                    4,
                    "run.resume",
                    json!({
                        "run_id": "r-resume",
                        "checkpoint": object_url,
                        "settings": {
                            "checkpoint.object_storage.s3.endpoint": endpoint,
                        },
                    }),
                )
                .await,
                call(
                    &mut client,
                    5,
                    "crawl.start",
                    json!({ "run_id": "r-resume" }),
                )
                .await,
            ];
            let _ = call(
                &mut client,
                6,
                "run.finish",
                json!({ "run_id": "r-resume" }),
            )
            .await;
            replies
        },
    )
}

/// Resuming a Collie-named Recipe run from a remote object-storage Checkpoint
/// (`s3://`) stages the Checkpoint once via preliminary Collie-safe download
/// settings, refuses Foxhound crawl, plugin, and hook settings with the
/// Recipe's wording on both Foxhound and Collie engines, cleans up the staged
/// file on both refusal and success, and succeeds without Foxhound settings
/// without double-downloading (ADR 0096).
#[test]
fn collie_recipe_resume_from_remote_object_checkpoint() {
    let origin = TestEnv::new();
    let foxhound_dest = TestEnv::new();
    let collie_dest = TestEnv::new();
    let extra = foxhound_ops_contribution();

    start_and_pause_collie_recipe_run(&origin, extra.clone());
    let checkpoint_bytes = std::fs::read(
        origin
            .home()
            .join("1")
            .join("runs")
            .join("r-resume")
            .join("checkpoint.sqlite"),
    )
    .unwrap();
    let s3 = StubS3Server::start(checkpoint_bytes);
    let endpoint = s3.endpoint();
    let object_url = "s3://checkpoints/runs/r-resume/cp.sqlite";

    let [
        crawl_setting,
        plugin_setting,
        hook_setting,
        resumed,
        crawl_after_resume,
    ] = run_foxhound_remote_resume_phase(&foxhound_dest, extra, object_url, endpoint.clone());

    assert_eq!(
        crawl_setting["error"]["data"]["code"],
        json!("setting_not_applicable"),
        "{crawl_setting}"
    );
    assert_recipe_not_in_product("fetch.backend", &plugin_setting, "fetch.backend");
    assert_recipe_not_in_product("sample_crawled_page", &hook_setting, "sample_crawled_page");
    assert!(resumed.get("result").is_some(), "{resumed}");
    assert_recipe_not_in_product("crawl.start", &crawl_after_resume, "crawl.start");
    assert_eq!(
        s3.request_count(),
        4,
        "expected one GET per run.resume call (no double download)"
    );
    assert!(
        leftover_staged_checkpoints(&foxhound_dest, "r-resume").is_empty(),
        "expected no leftover staged checkpoint files on Foxhound"
    );

    // On a Collie engine, preliminary download settings filter non-Collie keys
    // so Recipe refusal wording is preserved when resuming from object storage.
    let collie_refused = super::attached_on_runtime(
        &goodfetch_test_support::real_time_runtime(),
        &engine_with(Product::Collie, None),
        || real_time_dependencies(&collie_dest),
        |mut client| async move {
            let mut hi = hello("collie", "0.1");
            hi["params"]["settings"] = json!({
                "egress.private_ranges": ["127.0.0.1/32"],
            });
            client.send(&[hi]).await;
            client.next().await;

            call(
                &mut client,
                1,
                "run.resume",
                json!({
                    "run_id": "r-resume",
                    "checkpoint": object_url,
                    "settings": {
                        "checkpoint.object_storage.s3.endpoint": endpoint,
                        "fetch.backend": "custom",
                    },
                }),
            )
            .await
        },
    );
    assert_recipe_not_in_product(
        "collie remote fetch.backend",
        &collie_refused,
        "fetch.backend",
    );
    assert!(
        collie_refused["error"]["data"].get("install").is_some(),
        "local Collie engine should include install command: {collie_refused}"
    );
    assert_eq!(
        s3.request_count(),
        5,
        "expected one GET for the Collie engine resume call"
    );
    assert!(
        leftover_staged_checkpoints(&collie_dest, "r-resume").is_empty(),
        "expected no leftover staged checkpoint files on Collie"
    );
}

fn run_foxhound_others_part_phase(
    env: &TestEnv,
    extra: Contribution,
    object_url: &'static str,
    endpoint: String,
) -> [Value; 3] {
    super::attached_on_runtime(
        &goodfetch_test_support::real_time_runtime(),
        &engine_with(Product::Foxhound, Some(extra)),
        || real_time_dependencies(env),
        |mut client| async move {
            let mut hi = hello("foxhound", "0.1");
            hi["params"]["settings"] = json!({
                "egress.private_ranges": ["127.0.0.1/32"],
            });
            client.send(&[hi]).await;
            client.next().await;

            [
                call(
                    &mut client,
                    1,
                    "run.resume",
                    json!({
                        "run_id": "r-resume",
                        "checkpoint": object_url,
                        "settings": {
                            "checkpoint.object_storage.s3.endpoint": endpoint,
                            "no.such.setting": true,
                        },
                    }),
                )
                .await,
                call(
                    &mut client,
                    2,
                    "run.resume",
                    json!({
                        "run_id": "r-resume",
                        "checkpoint": object_url,
                        "settings": {
                            "checkpoint.object_storage.s3.endpoint": endpoint,
                            "hooks": "not-a-list",
                        },
                    }),
                )
                .await,
                call(
                    &mut client,
                    3,
                    "run.resume",
                    json!({
                        "run_id": "r-resume",
                        "checkpoint": object_url,
                        "settings": {
                            "checkpoint.object_storage.s3.endpoint": endpoint,
                            "hooks": [{
                                "name": "sample",
                                "stage": "sample_crawled_page",
                                "plugin": "sampler",
                            }],
                        },
                    }),
                )
                .await,
            ]
        },
    )
}

fn run_collie_others_part_phase(
    env: &TestEnv,
    object_url: &'static str,
    endpoint: String,
) -> [Value; 2] {
    super::attached_on_runtime(
        &goodfetch_test_support::real_time_runtime(),
        &engine_with(Product::Collie, None),
        || real_time_dependencies(env),
        |mut client| async move {
            let mut hi = hello("collie", "0.1");
            hi["params"]["settings"] = json!({
                "egress.private_ranges": ["127.0.0.1/32"],
            });
            client.send(&[hi]).await;
            client.next().await;

            [
                call(
                    &mut client,
                    1,
                    "run.resume",
                    json!({
                        "run_id": "r-resume",
                        "checkpoint": object_url,
                        "settings": {
                            "checkpoint.object_storage.s3.endpoint": endpoint,
                            "mcp.profile": "crawl",
                        },
                    }),
                )
                .await,
                call(
                    &mut client,
                    2,
                    "run.resume",
                    json!({
                        "run_id": "r-resume",
                        "checkpoint": object_url,
                        "settings": {
                            "checkpoint.object_storage.s3.endpoint": endpoint,
                            "notifications.channels": {
                                "ops": {
                                    "type": "webhook",
                                    "url": "env:WEBHOOK_URL",
                                    "webhook": { "secret": "env:HOOK_SECRET" },
                                    "events": ["sink_failed"],
                                },
                            },
                        },
                    }),
                )
                .await,
            ]
        },
    )
}

/// Resuming from a remote `s3://` Checkpoint preserves `not_in_product` error
/// parity with local resume for Collie keys carrying Foxhound `others_part`
/// values (`mcp.profile: "crawl"`, `notifications.channels` with
/// `sink_failed`, and `hooks` with `sample_crawled_page` even under
/// `[lock] hooks = []`), while still rejecting unknown keys and malformed
/// Collie values before contacting object storage (ADR 0096).
#[test]
fn remote_object_checkpoint_resume_preserves_not_in_product_for_others_part_settings() {
    let origin = TestEnv::new();
    let foxhound_dest = TestEnv::new();
    let collie_dest = TestEnv::new();
    let extra = foxhound_ops_contribution();

    start_and_pause_collie_recipe_run(&origin, extra.clone());
    let checkpoint_bytes = std::fs::read(
        origin
            .home()
            .join("1")
            .join("runs")
            .join("r-resume")
            .join("checkpoint.sqlite"),
    )
    .unwrap();
    let s3 = StubS3Server::start(checkpoint_bytes);
    let endpoint = s3.endpoint();
    let object_url = "s3://checkpoints/runs/r-resume/cp.sqlite";

    // Lock `hooks = []` in operator-policy.toml on the Foxhound destination.
    let policy_dir = foxhound_dest.home().join("1");
    std::fs::create_dir_all(&policy_dir).unwrap();
    std::fs::write(
        policy_dir.join("operator-policy.toml"),
        "version = \"0.1\"\n\n[lock]\nhooks = []\n",
    )
    .unwrap();

    // Pre-staging validation still rejects unknown keys and malformed Collie
    // values immediately before downloading from S3.
    let [unknown_key, malformed_hooks, locked_foxhound_hook] =
        run_foxhound_others_part_phase(&foxhound_dest, extra, object_url, endpoint.clone());

    assert_eq!(
        unknown_key["error"]["data"]["code"],
        json!("setting_unknown"),
        "{unknown_key}"
    );
    assert_eq!(
        malformed_hooks["error"]["data"]["code"],
        json!("setting_invalid"),
        "{malformed_hooks}"
    );
    assert_recipe_not_in_product(
        "locked hooks with Foxhound stage",
        &locked_foxhound_hook,
        "sample_crawled_page",
    );
    assert_eq!(
        s3.request_count(),
        1,
        "unknown/malformed keys must fail before S3 GET; only the valid Foxhound hook resume downloads"
    );
    assert!(
        leftover_staged_checkpoints(&foxhound_dest, "r-resume").is_empty(),
        "expected no leftover staged checkpoint files on Foxhound"
    );

    // On a Collie engine, `mcp.profile: "crawl"` and `notifications.channels`
    // with `sink_failed` must return `not_in_product` (not `setting_locked`
    // or `setting_not_applicable`).
    let [mcp_profile, notifications_channel] =
        run_collie_others_part_phase(&collie_dest, object_url, endpoint);

    assert_recipe_not_in_product("collie remote mcp.profile", &mcp_profile, "crawl");
    assert_recipe_not_in_product(
        "collie remote notifications.channels",
        &notifications_channel,
        "sink_failed",
    );
    assert_eq!(
        s3.request_count(),
        3,
        "expected one GET each for the two Collie engine resume calls"
    );
    assert!(
        leftover_staged_checkpoints(&collie_dest, "r-resume").is_empty(),
        "expected no leftover staged checkpoint files on Collie"
    );
}

const PROBE_PREPARED_RECORDING: Operation = Operation {
    name: "test.probe_prepared_recording",
    description: "Exercises public PreparedRecording and open_replay_bytes_or_path seams.",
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

/// `goodfetch_engine::run` exposes `open_replay_bytes_or_path`,
/// `prepare_recording`, `prepare_recording_with_strict_check`, and
/// `PreparedRecording`:
/// - `open_replay_bytes_or_path` decodes Base64 (preserving path metadata for
///   empty archives) and rejects invalid Base64 with `recording_invalid`;
/// - `prepare_recording_with_strict_check` runs the caller strict check only
///   for `strict_replay` and pins its returned label fingerprint in both
///   `strict_input()` and `recording_input()`;
/// - `PreparedRecording::attach` attaches replay archives and binds live
///   `RunState` onto recorders so non-staged captures persist directly into
///   SQLite (#5145).
#[test]
fn prepared_recording_public_seam_handles_strict_check_base64_and_attach() {
    use bytes::Bytes;
    use goodfetch_protocol::run::{Recording, RecordingMode};

    use crate::response_cache::{CacheRequest, Capture as _, ResponseHead};
    use crate::run::{
        open_replay_bytes_or_path, prepare_recording, prepare_recording_with_strict_check,
    };

    let env = TestEnv::new();
    let warc_file = env.folder().join("prepared.warc");
    std::fs::write(&warc_file, MINIMAL_WARC).unwrap();
    let warc_path = warc_file.to_string_lossy().into_owned();
    let out_warc = env.folder().join("recorded-out.warc");
    let out_path = out_warc.to_string_lossy().into_owned();

    let contribution = Contribution::new("test-prepared-recording").with_handler(Handler::new(
        &PROBE_PREPARED_RECORDING,
        |params: Value, context: CallContext| async move {
            let warc_path = params["warc_path"].as_str().unwrap().to_owned();
            let out_path = params["out_path"].as_str().unwrap().to_owned();
            let settings = crate::settings::resolve(
                &crate::settings::Layers::default(),
                Product::Collie,
                Product::Collie,
            )
            .expect("default settings resolve");

            // 1. open_replay_bytes_or_path: empty Base64 preserves path metadata; bad Base64 fails.
            let empty =
                open_replay_bytes_or_path("/virtual/empty.warc", Some(""), &settings, &context)
                    .await?;
            assert_eq!(empty.report().file, "/virtual/empty.warc");
            let bad = open_replay_bytes_or_path(
                "bad.warc",
                Some("!!!not-base64!!!"),
                &settings,
                &context,
            )
            .await
            .expect_err("invalid Base64 must fail");
            assert_eq!(bad.code(), "recording_invalid");

            // 2. prepare_recording_with_strict_check skips caller check in plain replay mode.
            let replay_rec = Recording {
                mode: RecordingMode::Replay,
                path: warc_path.clone(),
                allow_remote_transfer: false,
            };
            let plain = prepare_recording_with_strict_check(
                Some(&replay_rec),
                None,
                &settings,
                None,
                &context,
                |_| async {
                    Err::<Option<String>, CallError>(CallError::protocol(
                        goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
                        "strict check must not run for plain replay",
                    ))
                },
            )
            .await?;
            assert!(plain.is_replaying());
            assert!(plain.strict_input().is_none());
            assert_eq!(
                plain.recording_input().and_then(|v| v.get("mode")),
                Some(&json!("replay"))
            );

            // 3. prepare_recording_with_strict_check pins label fingerprint for strict_replay.
            let strict_rec = Recording {
                mode: RecordingMode::StrictReplay,
                path: warc_path.clone(),
                allow_remote_transfer: false,
            };
            let strict_prepared = prepare_recording_with_strict_check(
                Some(&strict_rec),
                None,
                &settings,
                None,
                &context,
                |_| async { Ok(Some("abc123label".to_owned())) },
            )
            .await?;
            assert!(strict_prepared.is_replaying());
            assert_eq!(
                strict_prepared
                    .strict_input()
                    .and_then(|s| s.label_restrictions_fingerprint.as_deref()),
                Some("abc123label")
            );
            assert_eq!(
                strict_prepared
                    .recording_input()
                    .and_then(|v| v.get("label_restrictions_fingerprint")),
                Some(&json!("abc123label"))
            );

            // 4. PreparedRecording::attach attaches strict replay archives cleanly.
            let replay_id = RunId::parse("prepared-attach-replay").unwrap();
            strict_prepared.attach(&context, &replay_id, true, None);
            assert!(
                context
                    .engine()
                    .recordings()
                    .is_strict_replaying(&replay_id)
            );
            let _ = context.engine().recordings().take_report_of(&replay_id);

            // 5. Attaching a recorder with live RunState binds state so captures persist directly.
            let record_rec = Recording {
                mode: RecordingMode::Record,
                path: out_path.clone(),
                allow_remote_transfer: false,
            };
            let live_id = RunId::parse("guard-commit-record").unwrap();
            let live_run = context
                .runs()
                .live(live_id.clone())
                .await
                .expect("live Run must exist");
            let commit_prepared =
                prepare_recording(Some(&record_rec), None, &settings, None, &context).await?;
            assert!(!commit_prepared.is_replaying());
            commit_prepared.attach(&context, &live_id, false, Some(live_run.state.clone()));
            let recorder = context
                .engine()
                .recordings()
                .recorder(&live_id)
                .expect("attached recorder stays present");
            let bound_url = url::Url::parse("https://example.test/bound").unwrap();
            let seq = recorder
                .capture(
                    CacheRequest::new("GET", &bound_url, &[], Bytes::new()),
                    ResponseHead {
                        status: 200,
                        headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
                    },
                    Bytes::from_static(b"bound"),
                    false,
                    context.engine().clock().timestamp().into(),
                )
                .await;
            // When RunState is bound and stage_for_attempt is false, capture writes directly
            // to SQLite and returns a positive rowid without STAGED_BIT (high bit clear).
            assert!(
                seq > 0 && (seq & (1_u64 << 63)) == 0,
                "expected persisted seq, got {seq:#x}"
            );

            Ok::<Value, CallError>(json!({ "ok": true }))
        },
    ));

    let (probe, finished) = attached_on(
        &engine_with(Product::Collie, Some(contribution)),
        &env,
        |mut client| async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await;
            let started = call(
                &mut client,
                1,
                "run.start",
                json!({ "run_id": "guard-commit-record" }),
            )
            .await;
            assert!(started["result"].is_object(), "start failed: {started}");
            let probe = call(
                &mut client,
                2,
                "test.probe_prepared_recording",
                json!({ "warc_path": warc_path, "out_path": out_path }),
            )
            .await;
            let finished = call(
                &mut client,
                3,
                "run.finish",
                json!({ "run_id": "guard-commit-record" }),
            )
            .await;
            (probe, finished)
        },
    );

    assert_eq!(probe["result"]["ok"], json!(true), "probe failed: {probe}");
    assert_eq!(
        finished["result"]["recording"]["responses_used"],
        json!(1),
        "finish report: {finished}"
    );
    assert!(
        out_warc.is_file(),
        "expected WARC written at {}",
        out_warc.display()
    );
}

const PROBE_COLLIE_RECORDING: Operation = Operation {
    name: "test.probe_collie_recording",
    description: "Inspects whether a live Collie Run has a recorder attached and records one response.",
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

/// Two concurrent pipelined Collie `run.start` calls resuming the same paused
/// `mode: "record"` Run result in one `started_as: "resumed"` winner and one
/// `run_in_use` loser without clobbering or evicting the winner's live
/// recorder, so captures succeed and `run.finish` writes the WARC (#5137 B3).
#[test]
fn concurrent_collie_run_start_run_in_use_preserves_live_run_recording() {
    use bytes::Bytes;

    use crate::response_cache::{CacheRequest, Capture as _, ResponseHead};

    let env = TestEnv::new();
    let out_warc = env.folder().join("collie-race-record.warc");
    let out_path = out_warc.to_string_lossy().into_owned();

    let contribution = Contribution::new("test-probe-collie-recording").with_handler(Handler::new(
        &PROBE_COLLIE_RECORDING,
        |params: Value, context: CallContext| async move {
            let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
            let recs = context.engine().recordings();
            let Some(recorder) = recs.recorder(&run_id) else {
                return Ok::<Value, CallError>(json!({ "recording": false }));
            };
            let url = url::Url::parse("https://example.test/after-race").unwrap();
            let seq = recorder
                .capture(
                    CacheRequest::new("GET", &url, &[], Bytes::new()),
                    ResponseHead {
                        status: 200,
                        headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
                    },
                    Bytes::from_static(b"after-race"),
                    false,
                    context.engine().clock().timestamp().into(),
                )
                .await;
            Ok::<Value, CallError>(json!({
                "recording": true,
                "persisted": seq > 0 && (seq & (1_u64 << 63)) == 0,
            }))
        },
    ));

    let (race_replies, probe, finished) = attached_on(
        &engine_with(Product::Collie, Some(contribution)),
        &env,
        |mut client| async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await;

            let start_params = json!({
                "run_id": "collie-race-record",
                "recording": { "mode": "record", "path": out_path },
            });
            let started = call(&mut client, 1, "run.start", start_params.clone()).await;
            assert_eq!(started["result"]["started_as"], json!("new"), "{started}");

            let paused = call(
                &mut client,
                2,
                "run.pause",
                json!({ "run_id": "collie-race-record" }),
            )
            .await;
            assert!(paused["error"].is_null(), "pause failed: {paused}");

            // Pipeline two concurrent `run.start` calls for the paused Run.
            client
                .send(&[
                    json!({
                        "jsonrpc": "2.0",
                        "id": 3,
                        "method": "run.start",
                        "params": start_params,
                    }),
                    json!({
                        "jsonrpc": "2.0",
                        "id": 4,
                        "method": "run.start",
                        "params": start_params,
                    }),
                ])
                .await;
            let mut race_replies = Vec::with_capacity(2);
            while race_replies.len() < 2 {
                let message = client
                    .next()
                    .await
                    .expect("engine closed before replying to pipelined run.start");
                if message["id"] == json!(3) || message["id"] == json!(4) {
                    race_replies.push(message);
                }
            }

            let probe = call(
                &mut client,
                5,
                "test.probe_collie_recording",
                json!({ "run_id": "collie-race-record" }),
            )
            .await;
            let finished = call(
                &mut client,
                6,
                "run.finish",
                json!({ "run_id": "collie-race-record" }),
            )
            .await;
            (race_replies, probe, finished)
        },
    );

    let resumed_count = race_replies
        .iter()
        .filter(|reply| reply["result"]["started_as"] == json!("resumed"))
        .count();
    let in_use_count = race_replies
        .iter()
        .filter(|reply| reply["error"]["data"]["code"] == json!("run_in_use"))
        .count();
    assert_eq!(
        (resumed_count, in_use_count),
        (1, 1),
        "expected one resumed winner and one run_in_use loser: {race_replies:?}"
    );
    assert_eq!(
        probe["result"],
        json!({ "recording": true, "persisted": true }),
        "losing concurrent run.start evicted live Run's recorder: {probe}"
    );
    assert_eq!(
        (
            &finished["result"]["lifecycle"],
            &finished["result"]["recording"]["mode"],
            &finished["result"]["recording"]["responses_used"],
        ),
        (&json!("finished"), &json!("record"), &json!(1)),
        "finish report lost recording: {finished}"
    );
    assert!(
        out_warc.is_file(),
        "expected WARC written at {}",
        out_warc.display()
    );
}
