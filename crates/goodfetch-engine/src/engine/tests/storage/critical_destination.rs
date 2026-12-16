//! Critical engine-storage refusal before writing (#4922; ADRs 0116 and 0122):
//! - Separate filesystems via controlled `DiskView`: critical pressure on an
//!   engine destination blocks new output (`run.checkpoint`, `run.trace`,
//!   `keep_file`) with zero temporary files, `file_write_failed`, `side: engine`,
//!   `reason: storage_full`, `os_code: None`, and `path` naming the critical
//!   destination folder — without stopping a Run whose essential filesystem
//!   remains healthy.
//! - Unaffected destinations succeed; completed authorized copies remain
//!   retrievable while the engine disk is critical; missing/revoked sources are
//!   refused; program-path errors stay program-sided even when Attached writes.
//! - `E1` `CountedWork` stays within register limits across >=3 engine outputs
//!   and 3 disabled control calls.

use std::io::Cursor;
use std::path::Path;

use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
};
use goodfetch_protocol::download::DownloadId;
use goodfetch_protocol::run::RunId;
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};

use super::super::disk_view::DiskView;
use super::super::run::{call, run_folder};
use super::super::{attached_on, engine_with};
use super::{LEVELS, MB, configure, opened, viewed};
use crate::call_error::CallError;
use crate::composition::{CallContext, Contribution, Handler};
use crate::metrics::Metrics;
use crate::run_files::FileKind;
use crate::run_files_operations::keep_error;
use goodfetch_counted_work::Row;

const KEEP_NOW: Operation = Operation {
    name: "test.keep_now",
    description: "Calls `run.files.keep_file` immediately for storage-refusal verification.",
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

async fn keep_now(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let run = context.runs().live(run_id.clone()).await.unwrap();
    let kept = run
        .files
        .keep_file(
            FileKind::Download,
            "output.bin".to_owned(),
            Cursor::new(b"engine-payload".to_vec()),
        )
        .await
        .map_err(|error| keep_error(&run_id, run.identity.folder(), error))?;
    Ok(json!({
        "download_id": DownloadId::of(&run_id, kept.position),
        "sha256": kept.sha256,
        "size": kept.size,
    }))
}

const KEEP_EXPORT_NOW: Operation = Operation {
    name: "test.keep_export_now",
    description: "Calls `runs.keep_export` immediately for storage-refusal verification.",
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

async fn keep_export_now(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let run = context.runs().live(run_id.clone()).await.unwrap();
    let kept = context
        .runs()
        .keep_export(run_id.clone(), 1, Cursor::new(b"export-payload".to_vec()))
        .await
        .map_err(|error| keep_error(&run_id, run.identity.folder(), error))?;
    Ok(json!({
        "sha256": kept.sha256,
        "size": kept.size,
    }))
}

fn keep_contribution() -> Contribution {
    Contribution::new("test-keep-now")
        .with_handler(Handler::new(&KEEP_NOW, keep_now))
        .with_handler(Handler::new(&KEEP_EXPORT_NOW, keep_export_now))
}

fn dir_entries(path: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(path) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| {
            e.ok()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
        })
        .collect();
    names.sort();
    names
}

/// Separate filesystems: critical pressure on an external Checkpoint destination
/// refuses `run.checkpoint` with zero temp files, `side: "engine"`,
/// `reason: "storage_full"`, `os_code: None`, and `path` naming that critical
/// destination folder — without stopping the healthy Run, while an unaffected
/// destination succeeds.
#[test]
fn critical_destination_refuses_checkpoint_with_destination_path_without_stopping_healthy_run() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let critical_dir = env.folder().join("critical-dest");
    let healthy_dir = env.folder().join("healthy-dest");
    std::fs::create_dir_all(&critical_dir).unwrap();
    std::fs::create_dir_all(&healthy_dir).unwrap();

    let view = DiskView::default();
    let _home = view.mount(env.home(), 100 * MB, 50 * MB);
    let _critical = view.mount(&critical_dir, 100 * MB, MB / 2);
    let _healthy = view.mount(&healthy_dir, 100 * MB, 50 * MB);

    let critical_cp = critical_dir.join("cp.sqlite");
    let healthy_cp = healthy_dir.join("cp.sqlite");
    let critical_cp_str = critical_cp.display().to_string();
    let healthy_cp_str = healthy_cp.display().to_string();

    let (refused, succeeded, finished) =
        attached_on(&viewed(&view), &env, |mut client| async move {
            opened(&mut client).await;
            call(&mut client, 1, "run.start", json!({ "run_id": "split-fs" })).await;
            let refused = call(
                &mut client,
                2,
                "run.checkpoint",
                json!({ "run_id": "split-fs", "location": critical_cp_str }),
            )
            .await;
            let succeeded = call(
                &mut client,
                3,
                "run.checkpoint",
                json!({ "run_id": "split-fs", "location": healthy_cp_str }),
            )
            .await;
            let finished = call(
                &mut client,
                4,
                "run.finish",
                json!({ "run_id": "split-fs" }),
            )
            .await;
            (refused, succeeded, finished)
        });

    let data = &refused["error"]["data"];
    assert_eq!(
        (
            &data["code"],
            &data["retryable"],
            &data["side"],
            &data["reason"],
            &data["os_code"],
            &data["path"],
            data.get("replaced"),
        ),
        (
            &json!("file_write_failed"),
            &json!(false),
            &json!("engine"),
            &json!("storage_full"),
            &Value::Null,
            &json!(critical_dir.display().to_string()),
            None,
        ),
        "refused={refused}"
    );
    assert!(
        dir_entries(&critical_dir).is_empty(),
        "critical destination must receive zero files or partials: {:?}",
        dir_entries(&critical_dir)
    );
    assert!(
        succeeded.get("result").is_some() && healthy_cp.exists(),
        "unaffected destination must succeed: {succeeded}"
    );
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "healthy Run must not be stopped by external destination refusal: {finished}"
    );
}

/// `RunFiles::keep_file` probes `governor.storage_at` afresh so a filesystem
/// turning critical between governor sample ticks is refused immediately with
/// zero temp files, `side: "engine"`, `reason: "storage_full"`, `os_code: None`.
#[test]
fn keep_file_refuses_immediately_when_filesystem_turns_critical_between_ticks() {
    let env = TestEnv::new();
    // Very long sample interval so no governor tick runs between `set_free` and `keep_now`.
    let folder = env.home().join("1");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("configuration.toml"),
        format!("version = \"0.1\"\n\n[settings]\ngovernor.sample_interval = 60000\n{LEVELS}"),
    )
    .unwrap();

    let view = DiskView::default();
    let home_disk = view.mount(env.home(), 100 * MB, 50 * MB);
    let flipped = view.clone();

    let refused = attached_on(
        &engine_with(Product::Collie, Some(keep_contribution())).with_governor(view.system()),
        &env,
        |mut client| async move {
            opened(&mut client).await;
            call(
                &mut client,
                1,
                "run.start",
                json!({ "run_id": "keep-crit" }),
            )
            .await;
            // Flip filesystem to critical WITHOUT waiting for a governor tick.
            flipped.set_free(home_disk, MB / 2);
            call(
                &mut client,
                2,
                "test.keep_now",
                json!({ "run_id": "keep-crit" }),
            )
            .await
        },
    );

    let data = &refused["error"]["data"];
    assert_eq!(
        (
            &data["code"],
            &data["retryable"],
            &data["side"],
            &data["reason"],
            &data["os_code"],
        ),
        (
            &json!("file_write_failed"),
            &json!(false),
            &json!("engine"),
            &json!("storage_full"),
            &Value::Null,
        ),
        "refused={refused}"
    );
    let files_dir = run_folder(&env, "keep-crit").join("files");
    assert!(
        dir_entries(&files_dir).is_empty(),
        "zero temp or kept files may be written on critical refusal: {:?}",
        dir_entries(&files_dir)
    );
}

/// `Runs::keep_export` probes `governor.storage_at` afresh so a filesystem
/// turning critical between governor sample ticks is refused immediately with
/// zero temp files, `side: "engine"`, `reason: "storage_full"`, `os_code: None`.
#[test]
fn keep_export_refuses_immediately_when_filesystem_turns_critical_between_ticks() {
    let env = TestEnv::new();
    let folder = env.home().join("1");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("configuration.toml"),
        format!("version = \"0.1\"\n\n[settings]\ngovernor.sample_interval = 60000\n{LEVELS}"),
    )
    .unwrap();

    let view = DiskView::default();
    let home_disk = view.mount(env.home(), 100 * MB, 50 * MB);
    let flipped = view.clone();

    let refused = attached_on(
        &engine_with(Product::Collie, Some(keep_contribution())).with_governor(view.system()),
        &env,
        |mut client| async move {
            opened(&mut client).await;
            call(
                &mut client,
                1,
                "run.start",
                json!({ "run_id": "keep-export-crit" }),
            )
            .await;
            flipped.set_free(home_disk, MB / 2);
            call(
                &mut client,
                2,
                "test.keep_export_now",
                json!({ "run_id": "keep-export-crit" }),
            )
            .await
        },
    );

    let data = &refused["error"]["data"];
    assert_eq!(
        (
            &data["code"],
            &data["retryable"],
            &data["side"],
            &data["reason"],
            &data["os_code"],
        ),
        (
            &json!("file_write_failed"),
            &json!(false),
            &json!("engine"),
            &json!("storage_full"),
            &Value::Null,
        ),
        "refused={refused}"
    );
    let exports_dir = run_folder(&env, "keep-export-crit").join("exports");
    assert!(
        dir_entries(&exports_dir).is_empty(),
        "zero temp or export files may be written on critical refusal: {:?}",
        dir_entries(&exports_dir)
    );
}

/// While the engine's filesystem is critical:
/// - New `run.trace` / `run.checkpoint` writes to the engine filesystem are
///   refused with `side: "engine"`, `reason: "storage_full"`, `os_code: None`.
/// - Retrieving an already-completed authorized Checkpoint via `checkpoint.save_as`
///   to a healthy program destination still succeeds.
/// - A missing/revoked source location is refused.
/// - A bad program destination path stays program-sided (`path_not_writable`)
///   even when the Attached engine writes it.
#[test]
fn critical_engine_disk_allows_completed_copy_retrieval_refuses_revoked_and_keeps_program_side() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let program_dir = env.folder().join("program-dest");
    let bad_program_dir = program_dir.join("is-a-folder");
    std::fs::create_dir_all(&bad_program_dir).unwrap();

    let view = DiskView::default();
    let home_disk = view.mount(env.home(), 100 * MB, 50 * MB);
    let _program_disk = view.mount(&program_dir, 100 * MB, 50 * MB);
    let flipped = view.clone();

    let saved_out = program_dir.join("copied.sqlite");
    let saved_out_str = saved_out.display().to_string();
    let bad_out_str = bad_program_dir.display().to_string();
    let trace_dir = run_folder(&env, "copy-crit").join("trace");

    let (trace_refused, copy_ok, revoked_refused, program_bad) =
        attached_on(&viewed(&view), &env, |mut client| async move {
            opened(&mut client).await;
            call(
                &mut client,
                1,
                "run.start",
                json!({ "run_id": "copy-crit" }),
            )
            .await;
            // Create a completed checkpoint and populate a trace file while healthy.
            let cp = call(
                &mut client,
                2,
                "run.checkpoint",
                json!({ "run_id": "copy-crit" }),
            )
            .await;
            let cp_location = cp["result"]["location"].as_str().unwrap().to_owned();
            std::fs::create_dir_all(&trace_dir).unwrap();
            std::fs::write(trace_dir.join("entry.txt"), b"trace-data").unwrap();

            // Flip engine home filesystem to critical without stopping the Run.
            flipped.set_free(home_disk, MB / 2);

            let trace_refused = call(
                &mut client,
                3,
                "run.trace",
                json!({ "run_id": "copy-crit" }),
            )
            .await;
            let copy_ok = call(
                &mut client,
                4,
                "checkpoint.save_as",
                json!({
                    "run_id": "copy-crit",
                    "location": cp_location,
                    "path": saved_out_str,
                }),
            )
            .await;
            let revoked_refused = call(
                &mut client,
                5,
                "checkpoint.save_as",
                json!({
                    "run_id": "copy-crit",
                    "location": "/nonexistent/revoked.sqlite",
                    "path": saved_out_str,
                }),
            )
            .await;
            let program_bad = call(
                &mut client,
                6,
                "checkpoint.save_as",
                json!({
                    "run_id": "copy-crit",
                    "location": cp_location,
                    "path": bad_out_str,
                }),
            )
            .await;
            (trace_refused, copy_ok, revoked_refused, program_bad)
        });

    assert_eq!(
        (
            &trace_refused["error"]["data"]["code"],
            &trace_refused["error"]["data"]["side"],
            &trace_refused["error"]["data"]["reason"],
            &trace_refused["error"]["data"]["os_code"],
        ),
        (
            &json!("file_write_failed"),
            &json!("engine"),
            &json!("storage_full"),
            &Value::Null,
        ),
        "trace_refused={trace_refused}"
    );
    assert!(
        dir_entries(&run_folder(&env, "copy-crit").join("trace-copies")).is_empty(),
        "no trace copy temp files may be created when engine disk is critical"
    );
    assert!(
        copy_ok.get("result").is_some() && saved_out.exists(),
        "retrieving already-completed copy must succeed: {copy_ok}"
    );
    assert!(
        revoked_refused.get("error").is_some(),
        "revoked/missing source must be refused: {revoked_refused}"
    );
    assert_eq!(
        (
            &program_bad["error"]["data"]["code"],
            &program_bad["error"]["data"]["reason"],
        ),
        (&json!("path_not_writable"), &json!("is_a_directory")),
        "program path error must stay program-sided: {program_bad}"
    );
}

/// Quality register check on `E1` across 3 engine output requests (critical
/// refusal + unaffected outputs) and 3 disabled control calls (`engine.info`).
#[test]
fn engine_storage_refusal_preserves_e1_counted_work_limits() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let critical_dir = env.folder().join("e1-crit");
    let healthy_dir = env.folder().join("e1-ok");
    std::fs::create_dir_all(&critical_dir).unwrap();
    std::fs::create_dir_all(&healthy_dir).unwrap();

    let view = DiskView::default();
    let _home = view.mount(env.home(), 100 * MB, 50 * MB);
    let _critical = view.mount(&critical_dir, 100 * MB, MB / 2);
    let _healthy = view.mount(&healthy_dir, 100 * MB, 50 * MB);

    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let engine = viewed(&view).with_metrics(metrics);
    let destinations = [
        critical_dir.join("cp-0.sqlite").display().to_string(),
        critical_dir.join("cp-1.sqlite").display().to_string(),
        critical_dir.join("cp-2.sqlite").display().to_string(),
    ];

    let (output_deltas, control_deltas) = attached_on(&engine, &env, |mut client| {
        let work = work.clone();
        async move {
            opened(&mut client).await;
            call(&mut client, 1, "run.start", json!({ "run_id": "e1-disk" })).await;

            let mut output_deltas = Vec::new();
            for (idx, loc) in destinations.into_iter().enumerate() {
                let before = (
                    work.read(Row::MessageEncodes),
                    work.read(Row::MessageDecodes),
                    work.read(Row::MessageDeepCopies),
                    work.read(Row::MessageStoreReads),
                );
                let _reply = call(
                    &mut client,
                    10 + i64::try_from(idx).unwrap(),
                    "run.checkpoint",
                    json!({ "run_id": "e1-disk", "location": loc }),
                )
                .await;
                output_deltas.push((
                    work.read(Row::MessageEncodes) - before.0,
                    work.read(Row::MessageDecodes) - before.1,
                    work.read(Row::MessageDeepCopies) - before.2,
                    work.read(Row::MessageStoreReads) - before.3,
                ));
            }

            let mut control_deltas = Vec::new();
            for idx in 0..3 {
                let before = (
                    work.read(Row::MessageEncodes),
                    work.read(Row::MessageDecodes),
                    work.read(Row::MessageDeepCopies),
                    work.read(Row::MessageStoreReads),
                );
                let reply = call(
                    &mut client,
                    20 + i64::from(idx),
                    "engine.info",
                    Value::Object(serde_json::Map::default()),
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
            (output_deltas, control_deltas)
        }
    });

    for (encodes, decodes, deep_copies, store_reads) in output_deltas.iter().chain(&control_deltas)
    {
        assert!(*encodes <= 1, "E1.encodes exceeded 1: {output_deltas:?}");
        assert!(*decodes <= 1, "E1.decodes exceeded 1: {output_deltas:?}");
        assert_eq!(
            *deep_copies, 0,
            "E1.deep_copies exceeded 0: {output_deltas:?}"
        );
        assert_eq!(
            *store_reads, 0,
            "E1.store_reads exceeded 0: {output_deltas:?}"
        );
    }
}
