//! A setting a resume changes applies from the resume on and is recorded
//! in the Run trace with its layer (ADR 0102), through the engine's public
//! interface over the in-memory network (spec #213's Seam 3): the run file
//! keeps the digest of each setting the Run runs with that differs from
//! the catalog default, and a resume writes one line of
//! `trace/settings.jsonl` per key whose value differs from it, with its
//! layer and the resume's run epoch and never its value.

use std::time::Duration;

use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
};
use goodfetch_protocol::home::RUN_TRACE_SETTINGS;
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::{RunOrigin, TIMEOUT_WAIT};
use goodfetch_test_support::TestEnv;
use serde_json::{Map, Value, json};

use super::run::{call, index_row, run_folder};
use super::{Client, attached_on, engine_with, hello};
use crate::call_error::CallError;
use crate::composition::{CallContext, Contribution, Handler};
use crate::run::{ReopenOptions, Reopened, prepare_resume};
use crate::runs::Resumed;

const RUN: &str = "resumed";

/// The replies to a start of [`RUN`] under `began`, then a pause and a
/// resume under each of `resumes`, then its finish, and the lines of its
/// Run trace's settings log.
fn resumed(began: &Value, resumes: &[Value]) -> (Vec<Value>, Vec<Value>) {
    let env = TestEnv::new();
    let engine = engine_with(Product::Collie, None);
    let start = json!({ "run_id": RUN, "settings": began });
    let resumes: Vec<Value> = resumes
        .iter()
        .map(|settings| json!({ "run_id": RUN, "settings": settings }))
        .collect();
    let replies = attached_on(&engine, &env, |mut client: Client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await;
        let mut replies = vec![call(&mut client, 1, "run.start", start).await];
        let mut id = 2;
        for resume in resumes {
            replies.push(call(&mut client, id, "run.pause", json!({ "run_id": RUN })).await);
            replies.push(call(&mut client, id + 1, "run.resume", resume).await);
            id += 2;
        }
        replies.push(call(&mut client, id, "run.finish", json!({ "run_id": RUN })).await);
        replies
    });
    let log = run_folder(&env, RUN).join(RUN_TRACE_SETTINGS);
    let lines = std::fs::read_to_string(&log)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("a settings line is JSON"))
        .collect();
    (replies, lines)
}

/// The errors among `replies`: none when every call succeeded.
fn errors(replies: &[Value]) -> Vec<&Value> {
    replies
        .iter()
        .map(|reply| &reply["error"])
        .filter(|error| !error.is_null())
        .collect()
}

/// A key the resume sets to another value is recorded at the run layer,
/// with the run epoch the resume began.
///
/// Covers: `story:3-175`, `operation:run.resume`
#[test]
fn a_setting_a_resume_changes_is_a_line_of_the_runs_trace_with_its_layer() {
    let began = json!({ "timeout": { "wait": 4_000 } });

    let (replies, lines) = resumed(&began, &[json!({ "timeout": { "wait": 5_000 } })]);

    assert_eq!(
        (errors(&replies), lines),
        (
            Vec::<&Value>::new(),
            vec![json!({ "key": "timeout.wait", "layer": "run", "epoch": 2 })]
        )
    );
}

/// A key the resume leaves out falls back to the layers below the run's
/// own, the catalog default here, and is recorded at that layer.
///
/// Covers: `story:3-175`, `operation:run.resume`
#[test]
fn a_setting_a_resume_leaves_out_is_a_line_at_the_layer_it_falls_back_to() {
    let began = json!({ "egress": { "offline": true } });

    let (replies, lines) = resumed(&began, &[json!({})]);

    assert_eq!(
        (errors(&replies), lines),
        (
            Vec::<&Value>::new(),
            vec![json!({ "key": "egress.offline", "layer": "default", "epoch": 2 })]
        )
    );
}

/// Each resume compares with what the one before it applied, not with
/// what the Run began with, and its lines carry its own run epoch.
///
/// Covers: `story:3-175`, `operation:run.resume`
#[test]
fn each_resume_compares_with_the_settings_the_one_before_it_applied() {
    let began = json!({ "timeout": { "wait": 4_000 } });
    let raised = json!({ "timeout": { "wait": 5_000 } });

    let (replies, lines) = resumed(
        &began,
        &[
            raised.clone(),
            raised,
            json!({ "timeout": { "wait": 6_000 } }),
        ],
    );

    assert_eq!(
        (errors(&replies), lines),
        (
            Vec::<&Value>::new(),
            vec![
                json!({ "key": "timeout.wait", "layer": "run", "epoch": 2 }),
                json!({ "key": "timeout.wait", "layer": "run", "epoch": 4 }),
            ]
        )
    );
}

/// A resume that gives every setting the Run began with writes nothing to
/// the Run trace's settings log.
///
/// Covers: `story:3-175`, `operation:run.resume`
#[test]
fn a_resume_that_changes_no_setting_writes_no_settings_line() {
    let began = json!({ "timeout": { "wait": 4_000 } });

    let (replies, lines) = resumed(&began, std::slice::from_ref(&began));

    assert_eq!(
        (replies[2]["result"]["started_as"].clone(), lines),
        (json!("resumed"), Vec::<Value>::new())
    );
}

/// A minimal valid WARC 1.1 response record for `strict_replay` tests.
fn minimal_warc(body: &str) -> Vec<u8> {
    let http = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    format!(
        "WARC/1.1\r\n\
         WARC-Type: response\r\n\
         WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000001>\r\n\
         WARC-Target-URI: https://example.test/reopen\r\n\
         WARC-Date: 2026-11-20T10:00:00Z\r\n\
         Content-Type: application/http; msgtype=response\r\n\
         Content-Length: {}\r\n\r\n\
         {http}\r\n\r\n",
        http.len()
    )
    .into_bytes()
}

/// Resuming a paused Run applies the `timeout.run` resolved from the reopening
/// Connection on a fresh clock (#5144).
///
/// Covers: `story:3-52`, `operation:run.resume`, `setting:timeout.run`
#[test]
fn a_resumed_run_applies_checked_run_timeout_from_its_reopening_connection() {
    let env = TestEnv::new();
    let engine = engine_with(Product::Collie, None);
    attached_on(&engine, &env, |mut client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await;
        let started = call(&mut client, 1, "run.start", json!({ "run_id": "timed" })).await;
        assert!(started["error"].is_null(), "start failed: {started}");
        let paused = call(&mut client, 2, "run.pause", json!({ "run_id": "timed" })).await;
        assert!(paused["error"].is_null(), "pause failed: {paused}");
    });

    let listed = &env;
    let mut timed = hello("collie", "0.1");
    timed["params"]["settings"] = json!({ "timeout": { "run": 60_000 } });
    let (resumed, before, report) = attached_on(&engine, &env, |mut client| async move {
        client.send(&[timed]).await;
        client.next().await;
        let resumed = call(&mut client, 1, "run.resume", json!({ "run_id": "timed" })).await;
        tokio::time::sleep(Duration::from_secs(59)).await;
        let before = index_row(listed, "timed");
        tokio::time::sleep(Duration::from_secs(2)).await;
        let report = call(&mut client, 2, "run.finish", json!({ "run_id": "timed" })).await;
        (resumed, before, report)
    });

    assert_eq!(
        (
            &resumed["result"]["started_as"],
            &before["lifecycle"],
            &report["result"]["lifecycle"],
            &report["result"]["completeness"],
            &report["result"]["stop_reason"],
        ),
        (
            &json!("resumed"),
            &json!("running"),
            &json!("stopped"),
            &json!("incomplete"),
            &json!({ "kind": "timeout" }),
        )
    );
}

/// Resuming a paused Run with `checkpoint.interval` arms periodic checkpoints
/// on the reopened Run epoch (#5144).
///
/// Covers: `story:3-30`, `operation:run.resume`, `setting:checkpoint.interval`
#[test]
fn a_resumed_run_applies_checked_checkpoint_interval() {
    let env = TestEnv::new();
    let engine = engine_with(Product::Collie, None);
    let (waited, events) = attached_on(&engine, &env, |mut client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await;
        client
            .send(&[
                json!({ "jsonrpc": "2.0", "id": 1, "method": "events.subscribe", "params": {} }),
                json!({ "jsonrpc": "2.0", "method": "$/credit", "params": { "id": 1, "credits": 10_000 } }),
            ])
            .await;
        let started = call(
            &mut client,
            2,
            "run.start",
            json!({ "run_id": "periodic-resume" }),
        )
        .await;
        assert!(started["error"].is_null(), "start failed: {started}");
        let paused = call(
            &mut client,
            3,
            "run.pause",
            json!({ "run_id": "periodic-resume" }),
        )
        .await;
        assert!(paused["error"].is_null(), "pause failed: {paused}");
        let resumed = call(
            &mut client,
            4,
            "run.resume",
            json!({
                "run_id": "periodic-resume",
                "settings": { "checkpoint": { "interval": 60_000 } }
            }),
        )
        .await;
        assert_eq!(resumed["result"]["started_as"], json!("resumed"));
        let began = tokio::time::Instant::now();
        let mut checkpoint_events = Vec::new();
        while checkpoint_events.len() < 2 {
            let message = client
                .next()
                .await
                .expect("the engine closed before periodic checkpoints");
            if message["method"] == json!("$/events") {
                for event in message["params"]["events"].as_array().unwrap() {
                    if event["event"] == json!("run.checkpointing")
                        && event["data"]["run_epoch"] == json!(2)
                    {
                        checkpoint_events.push(event["data"].clone());
                    }
                }
            }
        }
        let waited = began.elapsed();
        let finished = call(
            &mut client,
            5,
            "run.finish",
            json!({ "run_id": "periodic-resume" }),
        )
        .await;
        assert!(finished["error"].is_null(), "finish failed: {finished}");
        (waited, checkpoint_events)
    });

    assert_eq!(
        (waited, events),
        (
            Duration::from_mins(2),
            vec![
                json!({ "run_id": "periodic-resume", "run_epoch": 2 }),
                json!({ "run_id": "periodic-resume", "run_epoch": 2 }),
            ]
        )
    );
}

const CHECK_REPLAYING: Operation = Operation {
    name: "test.check_replaying",
    description: "Reports whether a Run has a strict_replay recording attached.",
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
    arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
};

const PREFLIGHT_REOPEN: Operation = Operation {
    name: "test.preflight_reopen",
    description: "Runs prepare_resume and ResumePreflight::reopen via the public seam.",
    ..CHECK_REPLAYING
};

/// Resuming a paused `strict_replay` Run re-attaches its verified archive and
/// refuses resume with `run_conflict` if the archive changed on disk (#5144).
///
/// Covers: `operation:run.resume`
#[test]
fn a_resumed_strict_replay_run_reattaches_verified_archive_and_rejects_drift() {
    let env = TestEnv::new();
    let archive = env.home().join("strict.warc");
    std::fs::write(&archive, minimal_warc("hello")).unwrap();
    let archive_str = archive.to_string_lossy().into_owned();

    let contribution = Contribution::new("test-strict-replay-probe").with_handler(Handler::new(
        &CHECK_REPLAYING,
        |params: Value, context: CallContext| async move {
            let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
            let replaying = context.engine().recordings().is_strict_replaying(&run_id);
            Ok::<Value, CallError>(json!({ "strict_replaying": replaying }))
        },
    ));
    let engine = engine_with(Product::Collie, Some(contribution));

    let (replaying_after_resume, finished_recording) =
        attached_on(&engine, &env, |mut client| async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await;
            let started = call(
                &mut client,
                1,
                "run.start",
                json!({
                    "run_id": "strict-ok",
                    "recording": { "mode": "strict_replay", "path": archive_str }
                }),
            )
            .await;
            assert!(started["error"].is_null(), "start failed: {started}");
            let paused = call(
                &mut client,
                2,
                "run.pause",
                json!({ "run_id": "strict-ok" }),
            )
            .await;
            assert!(paused["error"].is_null(), "pause failed: {paused}");
            let resumed = call(
                &mut client,
                3,
                "run.resume",
                json!({ "run_id": "strict-ok" }),
            )
            .await;
            assert_eq!(resumed["result"]["started_as"], json!("resumed"));
            let probe = call(
                &mut client,
                4,
                "test.check_replaying",
                json!({ "run_id": "strict-ok" }),
            )
            .await;
            let finished = call(
                &mut client,
                5,
                "run.finish",
                json!({ "run_id": "strict-ok" }),
            )
            .await;
            assert!(finished["error"].is_null(), "finish failed: {finished}");
            (
                probe["result"]["strict_replaying"].clone(),
                finished["result"]["recording"].clone(),
            )
        });

    assert_eq!(replaying_after_resume, json!(true));
    assert!(
        !finished_recording.is_null(),
        "expected recording report on finish: {finished_recording}"
    );

    // A second strict_replay Run whose archive changes before resume is refused.
    let archive_str = archive.to_string_lossy().into_owned();
    let refused = attached_on(&engine, &env, |mut client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await;
        let started = call(
            &mut client,
            1,
            "run.start",
            json!({
                "run_id": "strict-drift",
                "recording": { "mode": "strict_replay", "path": archive_str }
            }),
        )
        .await;
        assert!(started["error"].is_null(), "start failed: {started}");
        let paused = call(
            &mut client,
            2,
            "run.pause",
            json!({ "run_id": "strict-drift" }),
        )
        .await;
        assert!(paused["error"].is_null(), "pause failed: {paused}");
        std::fs::write(&archive, minimal_warc("tampered")).unwrap();
        call(
            &mut client,
            3,
            "run.resume",
            json!({ "run_id": "strict-drift" }),
        )
        .await
    });
    assert_eq!(refused["error"]["data"]["code"], json!("run_conflict"));
}

/// `prepare_resume` returns a self-contained `ResumePreflight` whose checked
/// settings can be inspected via read-only accessors and activated through
/// `reopen` without re-supplying `RunSettings` or a `Resume` struct (#5144).
#[test]
fn prepare_resume_retains_checked_settings_and_reopens_without_repassing_settings() {
    let env = TestEnv::new();
    let contribution = Contribution::new("test-preflight-reopen").with_handler(Handler::new(
        &PREFLIGHT_REOPEN,
        |params: Value, context: CallContext| async move {
            let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
            let requested: Map<String, Value> =
                serde_json::from_value(params["settings"].clone()).unwrap();
            let preflight = prepare_resume(
                &context,
                &run_id,
                &requested,
                None,
                None,
                RunOrigin::Settings,
            )
            .await?;
            let checked_wait = preflight
                .resolved()
                .get::<Duration>(&TIMEOUT_WAIT)
                .as_millis();
            let settings_wait = preflight
                .settings()
                .resolved()
                .get::<Duration>(&TIMEOUT_WAIT)
                .as_millis();
            assert_eq!(checked_wait, settings_wait);
            let Reopened { resumed, settings } =
                preflight.reopen(&context, ReopenOptions::default()).await?;
            let activated = matches!(resumed, Resumed::New { .. });
            let returned_wait = settings
                .resolved()
                .get::<Duration>(&TIMEOUT_WAIT)
                .as_millis();
            Ok::<Value, CallError>(json!({
                "activated": activated,
                "checked_wait_ms": u64::try_from(checked_wait).unwrap(),
                "returned_wait_ms": u64::try_from(returned_wait).unwrap(),
            }))
        },
    ));
    let engine = engine_with(Product::Collie, Some(contribution));

    let (reopened, report) = attached_on(&engine, &env, |mut client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await;
        let started = call(
            &mut client,
            1,
            "run.start",
            json!({ "run_id": "preflight", "settings": { "timeout": { "wait": 4_000 } } }),
        )
        .await;
        assert!(started["error"].is_null(), "start failed: {started}");
        let paused = call(
            &mut client,
            2,
            "run.pause",
            json!({ "run_id": "preflight" }),
        )
        .await;
        assert!(paused["error"].is_null(), "pause failed: {paused}");
        let reopened = call(
            &mut client,
            3,
            "test.preflight_reopen",
            json!({ "run_id": "preflight", "settings": { "timeout": { "wait": 7_500 } } }),
        )
        .await;
        let report = call(
            &mut client,
            4,
            "run.finish",
            json!({ "run_id": "preflight" }),
        )
        .await;
        (reopened, report)
    });

    assert_eq!(
        (
            &reopened["result"]["activated"],
            &reopened["result"]["checked_wait_ms"],
            &reopened["result"]["returned_wait_ms"],
            &report["result"]["lifecycle"],
        ),
        (
            &json!(true),
            &json!(7_500),
            &json!(7_500),
            &json!("finished"),
        )
    );
}
