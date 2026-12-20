//! Run-ending saved-file publication boundary tests (#4923, ADRs 0105, 0116,
//! 0140): clean and failed recording Run endings (Attached `finish`/`stop`/
//! `abort` + Daemon `recording.report_write_failure`), Plan JSON bytes with an
//! intervening writer, and `E1` counted-work verification over >=3 Run endings
//! plus an ordinary-Run control.

#[cfg(unix)]
use std::path::{Path, PathBuf};

use goodfetch_counted_work::Row;
use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
};
use goodfetch_protocol::run::{EndingError, RunId};
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};

use super::super::run::call;
use super::super::{attached_on, engine_with, hello};
#[cfg(unix)]
use super::hidden_in;
use crate::call_error::CallError;
use crate::composition::{CallContext, Contribution, Handler};
use crate::engine::Engine;
use crate::metrics::Metrics;
#[cfg(unix)]
use crate::run_files::{SaveError, Saving};
use crate::runs::Ending;

const FAIL_RUN: Operation = Operation {
    name: "test.fail_run",
    description: "Ends a live Run with a specific EndingError for testing.",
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
    arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
};

fn ending_engine(metrics: Option<Metrics>) -> Engine {
    let contribution = Contribution::new("test-run-ending").with_handler(Handler::new(
        &FAIL_RUN,
        |params: Value, context: CallContext| async move {
            let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
            let code = params["code"].as_str().unwrap().to_owned();
            let message = params["message"].as_str().unwrap().to_owned();
            let run = context.runs().live(run_id).await.unwrap();
            run.end
                .end(Ending::Failed(EndingError {
                    code,
                    message,
                    details: serde_json::Map::new(),
                }))
                .await;
            Ok::<Value, CallError>(json!({ "failed": true }))
        },
    ));
    let engine = engine_with(Product::Collie, Some(contribution));
    match metrics {
        Some(metrics) => engine.with_metrics(metrics),
        None => engine,
    }
}

#[cfg(unix)]
struct RestoreMode {
    dir: PathBuf,
}

#[cfg(unix)]
impl Drop for RestoreMode {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
    }
}

#[cfg(unix)]
fn is_root(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(dir).unwrap().uid() == 0
}

/// On an Attached recording Run whose ending write fails (pre-replacement
/// directory target across `run.finish`, `run.stop`, and `run.abort` [D3]),
/// the ending call raises `path_not_writable`, `run.report` retains a
/// `RunWarning` carrying `path` and `details`, and `recording.save_as`
/// recovers the recording to a writable path without re-running the Run.
#[rstest::rstest]
#[case::finish("run.finish", "rec-finish")]
#[case::stop("run.stop", "rec-stop")]
#[case::abort("run.abort", "rec-abort")]
fn attached_clean_recording_ending_raises_error_retains_warning_and_recovers(
    #[case] ending_op: &str,
    #[case] run_id: &str,
) {
    let env = TestEnv::new();
    let dir_target = env.folder().join("blocked-dir");
    std::fs::create_dir(&dir_target).unwrap();
    let recovered = env.folder().join("recovered.warc");
    let engine = ending_engine(None);

    let (ending_err, report, saved) = attached_on(&engine, &env, |mut client| {
        let dir_str = dir_target.display().to_string();
        let rec_str = recovered.display().to_string();
        let ending_op = ending_op.to_owned();
        let run_id = run_id.to_owned();
        async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await;

            call(
                &mut client,
                1,
                "run.start",
                json!({
                    "run_id": run_id,
                    "recording": { "mode": "record", "path": dir_str },
                }),
            )
            .await;
            let ending_err = call(&mut client, 2, &ending_op, json!({ "run_id": run_id })).await;
            let report = call(&mut client, 3, "run.report", json!({ "run_id": run_id })).await;
            let saved = call(
                &mut client,
                4,
                "recording.save_as",
                json!({ "run_id": run_id, "path": rec_str }),
            )
            .await;
            (ending_err, report, saved)
        }
    });

    let dir_str = dir_target.display().to_string();
    assert_eq!(
        ending_err["error"]["data"]["code"],
        json!("path_not_writable"),
        "{ending_op}: {ending_err}"
    );
    assert_eq!(
        ending_err["error"]["data"]["reason"],
        json!("is_a_directory")
    );
    let warnings = report["result"]["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{ending_op}: {report}");
    assert_eq!(warnings[0]["code"], json!("path_not_writable"));
    assert_eq!(warnings[0]["path"], json!(dir_str));
    assert_eq!(warnings[0]["details"]["reason"], json!("is_a_directory"));
    assert!(warnings[0]["details"].get("replaced").is_none());
    assert_eq!(saved["result"]["written"], json!(true), "{saved}");
    assert!(
        std::fs::read(&recovered)
            .unwrap()
            .starts_with(b"WARC/1.1\r\n")
    );
}

/// On Unix, a post-installation directory-open `EACCES` (`0o300`) during a
/// clean Attached recording Run's ending (`run.finish` or `run.abort` [D3])
/// raises `file_write_failed` with `replaced: true, durability: "uncertain"`
/// and retains a matching `RunWarning` while keeping the installed WARC bytes.
#[cfg(unix)]
#[rstest::rstest]
#[case::finish("run.finish", "post-clean", "clean.warc")]
#[case::abort("run.abort", "post-abort", "abort.warc")]
fn attached_clean_post_install_recording_ending_reports_replaced_uncertain(
    #[case] ending_op: &str,
    #[case] run_id: &str,
    #[case] file_name: &str,
) {
    use std::os::unix::fs::PermissionsExt as _;

    let env = TestEnv::new();
    if is_root(env.folder()) {
        return;
    }
    let write_only = env.folder().join("write-only");
    std::fs::create_dir(&write_only).unwrap();
    let target = write_only.join(file_name);
    std::fs::write(&target, b"prior-bytes").unwrap();
    std::fs::set_permissions(&write_only, std::fs::Permissions::from_mode(0o300)).unwrap();
    let _guard = RestoreMode {
        dir: write_only.clone(),
    };

    let engine = ending_engine(None);
    let (err, rep) = attached_on(&engine, &env, |mut client| {
        let target_s = target.display().to_string();
        let ending_op = ending_op.to_owned();
        let run_id = run_id.to_owned();
        async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await;

            call(
                &mut client,
                1,
                "run.start",
                json!({ "run_id": run_id, "recording": { "mode": "record", "path": target_s } }),
            )
            .await;
            let err = call(&mut client, 2, &ending_op, json!({ "run_id": run_id })).await;
            let rep = call(&mut client, 3, "run.report", json!({ "run_id": run_id })).await;
            (err, rep)
        }
    });

    assert_eq!(
        err["error"]["data"]["code"],
        json!("file_write_failed"),
        "{ending_op}: {err}"
    );
    assert_eq!(err["error"]["data"]["replaced"], json!(true));
    assert_eq!(err["error"]["data"]["durability"], json!("uncertain"));
    assert_eq!(err["error"]["data"]["os_code"], json!("EACCES"));
    let warning = &rep["result"]["warnings"][0];
    assert_eq!(warning["code"], json!("file_write_failed"));
    assert_eq!(warning["path"], json!(target.display().to_string()));
    assert_eq!(warning["details"]["replaced"], json!(true));
    assert_eq!(warning["details"]["durability"], json!("uncertain"));
    assert!(std::fs::read(&target).unwrap().starts_with(b"WARC/1.1\r\n"));
}

/// On Unix, a failed Attached recording Run that hits post-installation
/// directory-open `EACCES` (`0o300`) raises its own Run error and retains a
/// separate `RunWarning` marking `replaced: true, durability: "uncertain"`.
#[cfg(unix)]
#[test]
fn attached_failed_run_post_install_recording_error_keeps_run_error_and_replaced_warning() {
    use std::os::unix::fs::PermissionsExt as _;

    let env = TestEnv::new();
    if is_root(env.folder()) {
        return;
    }
    let write_only = env.folder().join("write-only");
    std::fs::create_dir(&write_only).unwrap();
    let failed_post_warc = write_only.join("failed-post.warc");
    std::fs::write(&failed_post_warc, b"prior-failed-post").unwrap();
    std::fs::set_permissions(&write_only, std::fs::Permissions::from_mode(0o300)).unwrap();
    let _guard = RestoreMode {
        dir: write_only.clone(),
    };

    let engine = ending_engine(None);
    let (failed_post_err, failed_post_rep) = attached_on(&engine, &env, |mut client| {
        let failed_post_s = failed_post_warc.display().to_string();
        async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await;

            call(
                &mut client,
                1,
                "run.start",
                json!({ "run_id": "failed-post", "recording": { "mode": "record", "path": failed_post_s } }),
            )
            .await;
            call(
                &mut client,
                2,
                "test.fail_run",
                json!({ "run_id": "failed-post", "code": "limit_reached", "message": "budget spent" }),
            )
            .await;
            let err = call(
                &mut client,
                3,
                "run.finish",
                json!({ "run_id": "failed-post" }),
            )
            .await;
            let rep = call(
                &mut client,
                4,
                "run.report",
                json!({ "run_id": "failed-post" }),
            )
            .await;
            (err, rep)
        }
    });

    assert_eq!(
        failed_post_err["error"]["data"]["code"],
        json!("limit_reached")
    );
    assert_eq!(
        failed_post_rep["result"]["error"]["code"],
        json!("limit_reached")
    );
    let post_w = &failed_post_rep["result"]["warnings"][0];
    assert_eq!(post_w["code"], json!("file_write_failed"));
    assert_eq!(
        post_w["path"],
        json!(failed_post_warc.display().to_string())
    );
    assert_eq!(post_w["details"]["replaced"], json!(true));
    assert_eq!(post_w["details"]["durability"], json!("uncertain"));
    assert!(
        std::fs::read(&failed_post_warc)
            .unwrap()
            .starts_with(b"WARC/1.1\r\n")
    );
}

/// A failed Attached recording Run whose pre-replacement write fails raises
/// its own Run error and retains a separate `RunWarning` without `replaced`.
#[test]
fn attached_failed_run_pre_replacement_recording_error_keeps_run_error_and_unchanged_warning() {
    let env = TestEnv::new();
    let failed_pre_dir = env.folder().join("failed-pre-dir");
    std::fs::create_dir(&failed_pre_dir).unwrap();

    let engine = ending_engine(None);
    let (failed_pre_err, failed_pre_rep) = attached_on(&engine, &env, |mut client| {
        let failed_pre_s = failed_pre_dir.display().to_string();
        async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await;

            call(
                &mut client,
                1,
                "run.start",
                json!({ "run_id": "failed-pre", "recording": { "mode": "record", "path": failed_pre_s } }),
            )
            .await;
            call(
                &mut client,
                2,
                "test.fail_run",
                json!({ "run_id": "failed-pre", "code": "limit_reached", "message": "budget spent" }),
            )
            .await;
            let err = call(
                &mut client,
                3,
                "run.finish",
                json!({ "run_id": "failed-pre" }),
            )
            .await;
            let rep = call(
                &mut client,
                4,
                "run.report",
                json!({ "run_id": "failed-pre" }),
            )
            .await;
            (err, rep)
        }
    });

    assert_eq!(
        failed_pre_err["error"]["data"]["code"],
        json!("limit_reached")
    );
    assert_eq!(
        failed_pre_rep["result"]["error"]["code"],
        json!("limit_reached")
    );
    let pre_w = &failed_pre_rep["result"]["warnings"][0];
    assert_eq!(pre_w["code"], json!("path_not_writable"));
    assert_eq!(pre_w["path"], json!(failed_pre_dir.display().to_string()));
    assert!(pre_w["details"].get("replaced").is_none());
}

/// `recording.report_write_failure` persists a `RunWarning` onto an ended
/// Daemon Run's SQLite `warnings` table and stored `report` JSON idempotently,
/// keeps any prior `report.error` intact, and refuses non-file-write codes.
/// Covers: `operation:recording.report_write_failure`
#[test]
fn daemon_recording_report_write_failure_persists_idempotently_and_validates_code() {
    let env = TestEnv::new();
    let engine = ending_engine(None);

    let (first_ack, second_ack, invalid_err, report) = super::super::layout::per_install_on(
        &engine,
        &env,
        |mut talk| async move {
            talk.ok(1, "run.start", json!({ "run_id": "daemon-warn-4923" }))
                .await;
            talk.ok(
                2,
                "test.fail_run",
                json!({
                    "run_id": "daemon-warn-4923",
                    "code": "limit_reached",
                    "message": "budget spent",
                }),
            )
            .await;
            let _ = talk
                .reply(3, "run.finish", json!({ "run_id": "daemon-warn-4923" }))
                .await;

            let warn_params = json!({
                "run_id": "daemon-warn-4923",
                "code": "file_write_failed",
                "message": "The file replaced `/tmp/out.warc`, but synchronizing its folder failed.",
                "path": "/tmp/out.warc",
                "details": {
                    "reason": "permission_denied",
                    "os_code": "EACCES",
                    "path": "/tmp/out.warc",
                    "side": "program",
                    "replaced": true,
                    "durability": "uncertain",
                },
            });
            let first_ack = talk
                .reply(4, "recording.report_write_failure", warn_params.clone())
                .await;
            let second_ack = talk
                .reply(5, "recording.report_write_failure", warn_params)
                .await;
            let invalid_err = talk
                .reply(
                    6,
                    "recording.report_write_failure",
                    json!({
                        "run_id": "daemon-warn-4923",
                        "code": "limit_reached",
                        "message": "not a file error",
                    }),
                )
                .await;
            let report = talk
                .ok(7, "run.report", json!({ "run_id": "daemon-warn-4923" }))
                .await;
            (first_ack, second_ack, invalid_err, report)
        },
    );

    assert_eq!(first_ack["result"]["run_id"], json!("daemon-warn-4923"));
    assert_eq!(second_ack["result"]["run_id"], json!("daemon-warn-4923"));
    assert_eq!(invalid_err["error"]["code"], json!(-32602));
    assert_eq!(report["error"]["code"], json!("limit_reached"));
    let warnings = report["warnings"].as_array().unwrap();
    assert_eq!(
        warnings.len(),
        1,
        "idempotent write must not duplicate: {report}"
    );
    assert_eq!(warnings[0]["code"], json!("file_write_failed"));
    assert_eq!(warnings[0]["path"], json!("/tmp/out.warc"));
    assert_eq!(warnings[0]["details"]["replaced"], json!(true));
    assert_eq!(warnings[0]["details"]["durability"], json!("uncertain"));
}

/// `recording.report_write_failure` on an ended Daemon Run masks active
/// engine secrets in `message`, `path`, and `details` (`Scope::Kept`) before
/// writing to SQLite `warnings` and `run.report` JSON (ADRs 0014 and 0148).
#[test]
fn daemon_recording_report_write_failure_masks_active_secrets_before_sqlite_write() {
    let env = TestEnv::new();
    let engine = ending_engine(None);
    let secret = "secret-token-4881-report";
    let run_mask = engine.masks().for_run(crate::mask::Redaction::On);
    run_mask.join(
        "api_key",
        &secrecy::SecretString::from(secret.to_owned()),
        crate::mask::Reach::Value,
    );

    let report = super::super::layout::per_install_on(&engine, &env, |mut talk| {
        let secret = secret.to_owned();
        async move {
            talk.ok(1, "run.start", json!({ "run_id": "daemon-mask-4881" }))
                .await;
            let _ = talk
                .reply(2, "run.finish", json!({ "run_id": "daemon-mask-4881" }))
                .await;
            let ack = talk
                .reply(
                    3,
                    "recording.report_write_failure",
                    json!({
                        "run_id": "daemon-mask-4881",
                        "code": "file_write_failed",
                        "message": format!("could not sync /tmp/{secret}/out.warc"),
                        "path": format!("/tmp/{secret}/out.warc"),
                        "details": {
                            "reason": "permission_denied",
                            "os_code": "EACCES",
                            "path": format!("/tmp/{secret}/out.warc"),
                            "note": format!("holder={secret}"),
                            "side": "program",
                            "replaced": true,
                            "durability": "uncertain",
                        },
                    }),
                )
                .await;
            assert_eq!(ack["result"]["run_id"], json!("daemon-mask-4881"), "{ack}");
            talk.ok(4, "run.report", json!({ "run_id": "daemon-mask-4881" }))
                .await
        }
    });
    drop(run_mask);

    let report_json = report.to_string();
    assert!(
        !report_json.contains(secret),
        "secret leaked into run.report reply: {report_json}"
    );
    let warnings = report["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{report}");
    assert_eq!(
        warnings[0]["message"],
        json!("could not sync /tmp/%api_key%/out.warc")
    );
    assert_eq!(warnings[0]["path"], json!("/tmp/%api_key%/out.warc"));
    assert_eq!(
        warnings[0]["details"]["path"],
        json!("/tmp/%api_key%/out.warc")
    );
    assert_eq!(warnings[0]["details"]["note"], json!("holder=%api_key%"));

    // Inspect the persisted per-install SQLite database bytes directly to prove
    // zero raw secret bytes hit disk (warnings table or stored run.report JSON).
    let install_db = env.home().join("1").join("run-state.sqlite");
    let raw_bytes = std::fs::read(&install_db).unwrap();
    assert!(
        !raw_bytes
            .windows(secret.len())
            .any(|window| window == secret.as_bytes()),
        "raw secret leaked into persisted SQLite database `{}`",
        install_db.display()
    );
    assert!(
        raw_bytes
            .windows(b"%api_key%".len())
            .any(|window| window == b"%api_key%"),
        "masked placeholder missing from persisted SQLite database `{}`",
        install_db.display()
    );
}

/// Exercises the common `Saving` writer with serialized Plan JSON bytes and an
/// intervening writer after post-install directory-open `EACCES`: Writer B's
/// newer Plan JSON bytes stand untouched and zero partial siblings remain.
#[cfg(unix)]
#[test]
fn plan_json_bytes_publication_leaves_intervening_writer_untouched() {
    use std::os::unix::fs::PermissionsExt as _;

    let env = TestEnv::new();
    if is_root(env.folder()) {
        return;
    }
    let dir = env.folder().join("plan-dir");
    std::fs::create_dir(&dir).unwrap();
    let plan_path = dir.join("site.plan.json");
    let prior_plan = serde_json::to_vec(&json!({ "version": 1, "steps": ["open"] })).unwrap();
    let plan_a =
        serde_json::to_vec(&json!({ "version": 2, "steps": ["open", "extract"] })).unwrap();
    let plan_b = serde_json::to_vec(&json!({ "version": 3, "steps": ["open", "submit"] })).unwrap();
    std::fs::write(&plan_path, &prior_plan).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o300)).unwrap();
    let guard = RestoreMode { dir: dir.clone() };

    let mut writer_a = Saving::create(&plan_path).unwrap();
    writer_a.write(&plan_a).unwrap();
    let err_a = writer_a.finish().unwrap_err();
    assert!(
        matches!(
            err_a,
            SaveError::ReplacedDurabilityUncertain {
                reason: "permission_denied",
                os_code: Some("EACCES"),
                ..
            }
        ),
        "{err_a:?}"
    );
    assert_eq!(std::fs::read(&plan_path).unwrap(), plan_a);

    let mut writer_b = Saving::create(&plan_path).unwrap();
    writer_b.write(&plan_b).unwrap();
    let _ = writer_b.finish();
    drop(guard);
    assert_eq!(std::fs::read(&plan_path).unwrap(), plan_b);
    assert_eq!(hidden_in(&dir), Vec::<String>::new());
}

/// Quality register `E1` check across >=3 Run endings (recording + ordinary
/// non-recording control): `E1.encodes <= 1`, `E1.decodes <= 1`,
/// `E1.deep_copies == 0`, `E1.store_reads == 0` per message.
#[test]
fn recording_and_ordinary_run_endings_preserve_e1_counted_work_limits() {
    let env = TestEnv::new();
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let engine = ending_engine(Some(metrics));

    let (recording_deltas, control_deltas) = attached_on(&engine, &env, |mut client| {
        let dir = env.folder().to_path_buf();
        let work = work.clone();
        async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await;

            let mut recording_deltas = Vec::new();
            for idx in 0..3_i64 {
                let run_id = format!("e1-rec-{idx}");
                let target = dir.join(format!("rec-{idx}.warc"));
                call(
                    &mut client,
                    10 + idx * 2,
                    "run.start",
                    json!({
                        "run_id": run_id,
                        "recording": { "mode": "record", "path": target.display().to_string() },
                    }),
                )
                .await;
                let before = (
                    work.read(Row::MessageEncodes),
                    work.read(Row::MessageDecodes),
                    work.read(Row::MessageDeepCopies),
                    work.read(Row::MessageStoreReads),
                );
                let reply = call(
                    &mut client,
                    11 + idx * 2,
                    "run.finish",
                    json!({ "run_id": run_id }),
                )
                .await;
                assert!(reply.get("result").is_some(), "{reply}");
                recording_deltas.push((
                    work.read(Row::MessageEncodes) - before.0,
                    work.read(Row::MessageDecodes) - before.1,
                    work.read(Row::MessageDeepCopies) - before.2,
                    work.read(Row::MessageStoreReads) - before.3,
                ));
            }

            // Disabled/ordinary Run control (no recording attached).
            let mut control_deltas = Vec::new();
            for idx in 0..3_i64 {
                let run_id = format!("e1-ord-{idx}");
                call(
                    &mut client,
                    100 + idx * 2,
                    "run.start",
                    json!({ "run_id": run_id }),
                )
                .await;
                let before = (
                    work.read(Row::MessageEncodes),
                    work.read(Row::MessageDecodes),
                    work.read(Row::MessageDeepCopies),
                    work.read(Row::MessageStoreReads),
                );
                let reply = call(
                    &mut client,
                    101 + idx * 2,
                    "run.finish",
                    json!({ "run_id": run_id }),
                )
                .await;
                assert!(reply.get("result").is_some(), "{reply}");
                control_deltas.push((
                    work.read(Row::MessageEncodes) - before.0,
                    work.read(Row::MessageDecodes) - before.1,
                    work.read(Row::MessageDeepCopies) - before.2,
                    work.read(Row::MessageStoreReads) - before.3,
                ));
            }

            (recording_deltas, control_deltas)
        }
    });

    // Every `run.finish` emits 1 JSON-RPC reply + 1 `run.ended` event (`<= 2` encodes total,
    // 1 per outgoing frame/event); a healthy recording Run must add zero counted work over
    // the ordinary Run disabled control.
    assert_eq!(recording_deltas.len(), 3);
    assert_eq!(control_deltas.len(), 3);
    assert_eq!(
        recording_deltas, control_deltas,
        "recording Run ending added E1 work over ordinary control: rec={recording_deltas:?} ctrl={control_deltas:?}"
    );
    for (encodes, decodes, deep_copies, store_reads) in
        recording_deltas.into_iter().chain(control_deltas)
    {
        assert!(encodes <= 2, "E1 encodes={encodes} > 2 (1 reply + 1 event)");
        assert!(decodes <= 1, "E1 decodes={decodes} > 1");
        assert_eq!(deep_copies, 0, "E1 deep_copies={deep_copies}");
        assert_eq!(store_reads, 0, "E1 store_reads={store_reads}");
    }
}
