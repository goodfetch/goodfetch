//! Engine-level tests for the `run_downloads` ledger, `run.downloads` bounded
//! listing, `download.save_as` single-pass integrity verification,
//! `download_failed`, post-replacement directory sync uncertainty, Checkpoint
//! restoration, and `run.discard` erasure (ADRs 0085 and 0116; #3288).

use std::io::Cursor;

use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
};
use goodfetch_protocol::download::DownloadId;
use goodfetch_protocol::run::RunId;
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::super::checkpoint::two_machines_on;
use super::super::events::credit;
use super::super::layout::per_install_on;
use super::super::run::call;
use super::super::{attached_on, engine_with, hello};
use super::{hidden_in, within};
use crate::call_error::CallError;
use crate::composition::{CallContext, Contribution, Handler};
use crate::engine::Engine;
use crate::run_files::{self, FileKind};
use crate::run_files_operations::keep_error;

const BEGIN_DOWNLOAD: Operation = Operation {
    name: "test.begin_download",
    description: "Begins a tracked Download row in `run_downloads`.",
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

const COMPLETE_DOWNLOAD: Operation = Operation {
    name: "test.complete_download",
    description: "Completes an active Download row with `text`.",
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

const FAIL_DOWNLOAD: Operation = Operation {
    name: "test.fail_download",
    description: "Marks an active Download row failed with `reason`.",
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

const COMPLETE_DOWNLOAD_FROM_PATH: Operation = Operation {
    name: "test.complete_download_from_path",
    description: "Completes an active Download row from a staged filesystem path.",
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

const FORGET_SHARED_KV: Operation = Operation {
    name: "test.forget_shared_kv",
    description: "Keeps a KV file with identical bytes to a Download, then unrecords & forgets it.",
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

fn dl_engine() -> Engine {
    let contribution = Contribution::new("test-run-downloads")
        .with_handler(Handler::new(
            &BEGIN_DOWNLOAD,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let run = context.runs().live(run_id.clone()).await.unwrap();
                let position = run
                    .files
                    .begin_download(
                        params["page_id"].as_str().map(str::to_owned),
                        params["url"].as_str().unwrap().to_owned(),
                        params["suggested_filename"].as_str().unwrap().to_owned(),
                    )
                    .await
                    .unwrap();
                Ok::<Value, CallError>(json!({
                    "position": position,
                    "download_id": DownloadId::of(&run_id, position),
                }))
            },
        ))
        .with_handler(Handler::new(
            &COMPLETE_DOWNLOAD,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let position = params["position"].as_u64().unwrap();
                let bytes = params["text"].as_str().unwrap().as_bytes().to_vec();
                let run = context.runs().live(run_id.clone()).await.unwrap();
                let kept = run
                    .files
                    .complete_download_from_reader(position, Cursor::new(bytes))
                    .await
                    .map_err(|error| keep_error(&run_id, run.identity.folder(), error))?;
                Ok::<Value, CallError>(json!({
                    "download_id": DownloadId::of(&run_id, kept.position),
                    "size": kept.size,
                    "sha256": kept.sha256,
                }))
            },
        ))
        .with_handler(Handler::new(
            &FAIL_DOWNLOAD,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let position = params["position"].as_u64().unwrap();
                let reason = params["reason"].as_str().unwrap().to_owned();
                let run = context.runs().live(run_id).await.unwrap();
                run.files
                    .fail_download(position, "download_failed", reason)
                    .await
                    .unwrap();
                Ok::<Value, CallError>(json!({ "failed": true }))
            },
        ))
        .with_handler(Handler::new(
            &COMPLETE_DOWNLOAD_FROM_PATH,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let position = params["position"].as_u64().unwrap();
                let path = std::path::PathBuf::from(params["path"].as_str().unwrap());
                let run = context.runs().live(run_id.clone()).await.unwrap();
                let kept = run
                    .files
                    .complete_download_from_path(position, path)
                    .await
                    .map_err(|error| keep_error(&run_id, run.identity.folder(), error))?;
                Ok::<Value, CallError>(json!({
                    "download_id": DownloadId::of(&run_id, kept.position),
                    "size": kept.size,
                    "sha256": kept.sha256,
                }))
            },
        ))
        .with_handler(Handler::new(
            &FORGET_SHARED_KV,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let bytes = params["text"].as_str().unwrap().as_bytes().to_vec();
                let run = context.runs().live(run_id).await.unwrap();
                let kv = run
                    .files
                    .keep_file(FileKind::KeyValue, "k1".to_owned(), Cursor::new(bytes))
                    .await
                    .unwrap();
                let folder = run.identity.folder().to_owned();
                let sha = kv.sha256.clone();
                let pos = kv.position;
                run.state
                    .write(move |connection| {
                        run_files::unrecord(connection, pos)?;
                        run_files::forget(connection, &folder, &sha)
                    })
                    .await
                    .unwrap();
                let kept_exists = run_files::file(run.identity.folder(), &kv.sha256)
                    .unwrap()
                    .exists();
                Ok::<Value, CallError>(json!({ "kept_exists": kept_exists }))
            },
        ));
    engine_with(Product::Collie, Some(contribution))
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[test]
fn run_downloads_recovers_distinct_same_name_entries_with_bounded_upper_bound_and_checkpoint() {
    let (first, second) = (TestEnv::new(), TestEnv::new());
    let save1 = second.folder().join("saved-1.csv");
    let save2 = second.folder().join("saved-2.csv");
    let save_active = second.folder().join("saved-active.csv");
    let save_failed = second.folder().join("saved-failed.csv");
    let (s1, s2, sa, sf) = (
        save1.display().to_string(),
        save2.display().to_string(),
        save_active.display().to_string(),
        save_failed.display().to_string(),
    );

    let (page1, page2, refresh, restored_list, res1, res2, res_active, res_failed, after_discard) =
        two_machines_on(
            &dl_engine(),
            &first,
            &second,
            |mut here, mut there| async move {
                here.ok(2, "run.start", json!({ "run_id": "dl-ledger" }))
                    .await;
                // Two downloads with identical URL and suggested filename remain distinct.
                let b1 = here
                .ok(
                    3,
                    "test.begin_download",
                    json!({ "run_id": "dl-ledger", "page_id": "p1", "url": "https://site.test/export.csv", "suggested_filename": "export.csv" }),
                )
                .await;
                here.ok(
                4,
                "test.complete_download",
                json!({ "run_id": "dl-ledger", "position": b1["position"], "text": "version-one" }),
            )
            .await;
                let b2 = here
                .ok(
                    5,
                    "test.begin_download",
                    json!({ "run_id": "dl-ledger", "page_id": "p1", "url": "https://site.test/export.csv", "suggested_filename": "export.csv" }),
                )
                .await;
                here.ok(
                6,
                "test.complete_download",
                json!({ "run_id": "dl-ledger", "position": b2["position"], "text": "version-two-longer" }),
            )
            .await;
                // Verify `forget` of a KV file sharing identical bytes does not delete the Download's blob.
                let kv_forget = here
                    .ok(
                        7,
                        "test.forget_shared_kv",
                        json!({ "run_id": "dl-ledger", "text": "version-one" }),
                    )
                    .await;
                assert_eq!(kv_forget["kept_exists"], json!(true));

                // Third download fails in the browser.
                let b3 = here
                .ok(
                    8,
                    "test.begin_download",
                    json!({ "run_id": "dl-ledger", "page_id": "p1", "url": "https://site.test/broken.bin", "suggested_filename": "broken.bin" }),
                )
                .await;
                here.ok(
                9,
                "test.fail_download",
                json!({ "run_id": "dl-ledger", "position": b3["position"], "reason": "network reset" }),
            )
            .await;

                // Page 1 with limit=1 snapshots upper_bound=3.
                let page1 = here
                    .ok(
                        10,
                        "run.downloads",
                        json!({ "run_id": "dl-ledger", "limit": 1 }),
                    )
                    .await;

                // Add a 4th download (still active) AFTER page 1 snapshot.
                let b4 = here
                .ok(
                    11,
                    "test.begin_download",
                    json!({ "run_id": "dl-ledger", "page_id": "p2", "url": "https://site.test/active.bin", "suggested_filename": "active.bin" }),
                )
                .await;

                // Page 2 with the snapshotted upper_bound=3 stays bounded to <= 3.
                let page2 = here
                    .ok(
                        12,
                        "run.downloads",
                        json!({
                            "run_id": "dl-ledger",
                            "after": page1["next"],
                            "upper_bound": page1["upper_bound"],
                            "limit": 10,
                        }),
                    )
                    .await;

                // Refresh (omitting upper_bound) observes the 4th active download with null size/sha256.
                let refresh = here
                    .ok(13, "run.downloads", json!({ "run_id": "dl-ledger" }))
                    .await;

                // Pause (Checkpoint) while download 4 is still active, then resume on machine 2.
                let paused = here
                    .ok(14, "run.pause", json!({ "run_id": "dl-ledger" }))
                    .await;
                there
                .ok(
                    2,
                    "run.resume",
                    json!({ "run_id": "dl-ledger", "checkpoint": paused["checkpoint"]["location"] }),
                )
                .await;

                let restored_list = there
                    .ok(3, "run.downloads", json!({ "run_id": "dl-ledger" }))
                    .await;
                let res1 = there
                    .call(
                        4,
                        "download.save_as",
                        json!({ "download_id": b1["download_id"], "path": s1 }),
                    )
                    .await;
                let res2 = there
                    .call(
                        5,
                        "download.save_as",
                        json!({ "download_id": b2["download_id"], "path": s2 }),
                    )
                    .await;
                let res_failed = there
                    .call(
                        6,
                        "download.save_as",
                        json!({ "download_id": b3["download_id"], "path": sf }),
                    )
                    .await;
                let res_active = there
                    .call(
                        7,
                        "download.save_as",
                        json!({ "download_id": b4["download_id"], "path": sa }),
                    )
                    .await;
                there
                    .ok(8, "run.finish", json!({ "run_id": "dl-ledger" }))
                    .await;
                there
                    .ok(9, "run.discard", json!({ "run_id": "dl-ledger" }))
                    .await;
                let after_discard = there
                    .call(10, "run.downloads", json!({ "run_id": "dl-ledger" }))
                    .await;
                (
                    page1,
                    page2,
                    refresh,
                    restored_list,
                    res1,
                    res2,
                    res_active,
                    res_failed,
                    after_discard,
                )
            },
        );

    assert_eq!(page1["upper_bound"], json!(3));
    assert_eq!(page1["has_more"], json!(true));
    assert_eq!(page1["next"], json!(1));
    assert_eq!(page1["downloads"].as_array().unwrap().len(), 1);
    assert_eq!(page2["upper_bound"], json!(3));
    assert_eq!(page2["has_more"], json!(false));
    assert_eq!(page2["downloads"].as_array().unwrap().len(), 2);

    let live_rows = refresh["downloads"].as_array().unwrap();
    assert_eq!(live_rows.len(), 4);
    assert_eq!(live_rows[3]["state"], json!("active"));
    assert!(live_rows[3].get("size").is_none());
    assert!(live_rows[3].get("sha256").is_none());

    let restored_rows = restored_list["downloads"].as_array().unwrap();
    assert_eq!(restored_rows.len(), 4);
    assert_ne!(
        restored_rows[0]["download_id"],
        restored_rows[1]["download_id"]
    );
    assert_eq!(
        restored_rows[0]["sha256"],
        json!(sha256_hex(b"version-one"))
    );
    assert_eq!(
        restored_rows[1]["sha256"],
        json!(sha256_hex(b"version-two-longer"))
    );
    assert_eq!(restored_rows[2]["state"], json!("failed"));
    assert_eq!(restored_rows[2]["failure"], json!("network reset"));
    assert_eq!(restored_rows[3]["state"], json!("failed"));
    assert_eq!(
        restored_rows[3]["failure"],
        json!("interrupted_by_checkpoint")
    );

    assert_eq!(res1["result"]["written"], json!(true), "{res1}");
    assert_eq!(res2["result"]["written"], json!(true), "{res2}");
    assert_eq!(std::fs::read(&save1).unwrap(), b"version-one");
    assert_eq!(std::fs::read(&save2).unwrap(), b"version-two-longer");
    assert_eq!(
        res_failed["error"]["data"]["code"],
        json!("download_failed"),
        "{res_failed}"
    );
    assert_eq!(res_failed["error"]["data"]["retryable"], json!(false));
    assert!(!save_failed.exists());
    assert_eq!(
        res_active["error"]["data"]["code"],
        json!("download_failed"),
        "{res_active}"
    );
    assert!(!save_active.exists());
    assert_eq!(
        after_discard["error"]["data"]["code"],
        json!("run_not_found"),
        "{after_discard}"
    );
}

#[test]
fn download_save_as_awaits_live_active_download_and_rejects_corrupted_retained_bytes_before_rename()
{
    let env = TestEnv::new();
    let dest = env.folder().join("live-saved.csv");
    std::fs::write(&dest, b"prior-contents").unwrap();
    let dest_str = dest.display().to_string();

    let (waited_save, corrupted_save) = attached_on(&dl_engine(), &env, |mut client| {
        let home = env.home().to_owned();
        async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await;
            call(&mut client, 1, "run.start", json!({ "run_id": "live-dl" })).await;
            let begun = call(
                &mut client,
                2,
                "test.begin_download",
                json!({ "run_id": "live-dl", "url": "https://site.test/a.csv", "suggested_filename": "a.csv" }),
            )
            .await;
            let download_id = begun["result"]["download_id"].as_str().unwrap().to_owned();
            let pos = begun["result"]["position"].as_u64().unwrap();

            // Send `download.save_as` while download is still active, then complete it.
            client
                .send(&[
                    json!({
                        "jsonrpc": "2.0",
                        "id": 3,
                        "method": "download.save_as",
                        "params": { "download_id": download_id, "path": dest_str },
                    }),
                    json!({
                        "jsonrpc": "2.0",
                        "id": 4,
                        "method": "test.complete_download",
                        "params": { "run_id": "live-dl", "position": pos, "text": "fresh-complete-bytes" },
                    }),
                ])
                .await;
            let mut waited_save = Value::Null;
            let mut completed = Value::Null;
            while waited_save.is_null() || completed.is_null() {
                let msg = within(&mut client).await;
                if msg["id"] == json!(3) {
                    waited_save = msg;
                } else if msg["id"] == json!(4) {
                    completed = msg;
                }
            }

            // Flip 1 byte in the retained content-addressed file (same length) and call save_as again.
            let sha = completed["result"]["sha256"].as_str().unwrap();
            let blob = home
                .join("1")
                .join("runs")
                .join("live-dl")
                .join("files")
                .join(sha);
            std::fs::write(&blob, b"Xresh-complete-bytes").unwrap();
            let corrupted_save = call(
                &mut client,
                5,
                "download.save_as",
                json!({ "download_id": download_id, "path": dest_str }),
            )
            .await;
            call(&mut client, 6, "run.finish", json!({ "run_id": "live-dl" })).await;
            (waited_save, corrupted_save)
        }
    });

    assert_eq!(
        waited_save["result"]["written"],
        json!(true),
        "{waited_save}"
    );
    assert_eq!(
        corrupted_save["error"]["data"]["code"],
        json!("file_write_failed"),
        "{corrupted_save}"
    );
    assert_eq!(corrupted_save["error"]["data"]["side"], json!("engine"));
    assert_eq!(
        std::fs::read(&dest).unwrap(),
        b"fresh-complete-bytes",
        "prior valid destination must remain untouched when retained integrity check fails"
    );
    assert_eq!(hidden_in(env.folder()), Vec::<String>::new());
}

#[test]
fn daemon_download_save_as_catches_truncated_retained_blob_before_answering_success() {
    let env = TestEnv::new();
    let home = env.home().to_owned();
    let reply = per_install_on(&dl_engine(), &env, |mut talk| async move {
        talk.ok(1, "run.start", json!({ "run_id": "daemon-corrupt" }))
            .await;
        let b = talk
            .ok(
                2,
                "test.begin_download",
                json!({ "run_id": "daemon-corrupt", "url": "https://site.test/d.bin", "suggested_filename": "d.bin" }),
            )
            .await;
        let done = talk
            .ok(
                3,
                "test.complete_download",
                json!({ "run_id": "daemon-corrupt", "position": b["position"], "text": "exact-payload-1234" }),
            )
            .await;
        let sha = done["sha256"].as_str().unwrap();
        let blob = home
            .join("1")
            .join("runs")
            .join("daemon-corrupt")
            .join("files")
            .join(sha);
        // Truncate retained file on engine disk.
        std::fs::write(&blob, b"exact").unwrap();

        let client = talk.client();
        client
            .send(&[
                json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "download.save_as",
                    "params": { "download_id": b["download_id"] },
                }),
                credit(4, 16),
            ])
            .await;
        loop {
            let msg = within(client).await;
            if msg["id"] == json!(4) {
                break msg;
            }
        }
    });

    assert_eq!(
        reply["error"]["data"]["code"],
        json!("file_write_failed"),
        "{reply}"
    );
    assert_eq!(reply["error"]["data"]["side"], json!("engine"));
}

#[cfg(unix)]
#[test]
fn attached_download_save_as_post_install_dir_sync_failure_reports_replaced_uncertain_without_rollback()
 {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    struct RestorePermissions(std::path::PathBuf);
    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        }
    }

    let env = TestEnv::new();
    if std::fs::metadata(env.folder()).unwrap().uid() == 0 {
        return;
    }
    let dir = env.folder().join("write-only-dl");
    std::fs::create_dir(&dir).unwrap();
    let dest = dir.join("report.csv");
    std::fs::write(&dest, b"prior-before-download").unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o300)).unwrap();
    let restore = RestorePermissions(dir.clone());

    let asked = dest.display().to_string();
    let given = asked.clone();
    let failed = attached_on(&dl_engine(), &env, |mut client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await;
        call(&mut client, 1, "run.start", json!({ "run_id": "dl-sync" })).await;
        let b = call(
            &mut client,
            2,
            "test.begin_download",
            json!({ "run_id": "dl-sync", "url": "https://site.test/report.csv", "suggested_filename": "report.csv" }),
        )
        .await;
        call(
            &mut client,
            3,
            "test.complete_download",
            json!({ "run_id": "dl-sync", "position": b["result"]["position"], "text": "installed-download-bytes" }),
        )
        .await;
        let reply = call(
            &mut client,
            4,
            "download.save_as",
            json!({ "download_id": b["result"]["download_id"], "path": given }),
        )
        .await;
        call(&mut client, 5, "run.finish", json!({ "run_id": "dl-sync" })).await;
        reply
    });

    drop(restore);
    let data = &failed["error"]["data"];
    assert_eq!(
        (
            &data["code"],
            &data["retryable"],
            &data["side"],
            &data["reason"],
            &data["os_code"],
            &data["path"],
            &data["replaced"],
            &data["durability"],
        ),
        (
            &json!("file_write_failed"),
            &json!(false),
            &json!("program"),
            &json!("permission_denied"),
            &json!("EACCES"),
            &json!(asked),
            &json!(true),
            &json!("uncertain"),
        ),
        "{failed}"
    );
    assert_eq!(
        std::fs::read(&dest).unwrap(),
        b"installed-download-bytes",
        "installed bytes must remain without rollback"
    );
    assert_eq!(hidden_in(&dir), Vec::<String>::new());
}

#[test]
fn run_end_and_local_crash_resume_mark_active_downloads_interrupted_and_clean_crdownload_staging() {
    let env = TestEnv::new();
    let run_folder = super::super::run::run_folder(&env, "end-clean");
    let staging = run_folder.join("downloads").join("staging");
    let staging_for_end = staging.clone();

    // 1. Run end clears orphaned `.crdownload` files in `downloads/staging`.
    attached_on(&dl_engine(), &env, |mut client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await;
        call(
            &mut client,
            1,
            "run.start",
            json!({ "run_id": "end-clean" }),
        )
        .await;
        std::fs::create_dir_all(&staging_for_end).unwrap();
        std::fs::write(staging_for_end.join("orphan.crdownload"), b"partial").unwrap();
        call(
            &mut client,
            2,
            "run.finish",
            json!({ "run_id": "end-clean" }),
        )
        .await;
    });
    assert!(
        !staging.join("orphan.crdownload").exists(),
        "Run end must clean up orphaned .crdownload staging files"
    );

    // 2. Local crash-resume (`open_resumed`, no Checkpoint) marks `active` downloads
    //    `failed` (`interrupted_by_resume`) and removes leftover `.crdownload` files.
    let crash_folder = super::super::run::run_folder(&env, "crash-dl");
    let crash_staging = crash_folder.join("downloads").join("staging");
    let crash_staging_before = crash_staging.clone();
    let dl_id = attached_on(&dl_engine(), &env, |mut client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await;
        call(&mut client, 1, "run.start", json!({ "run_id": "crash-dl" })).await;
        let b = call(
            &mut client,
            2,
            "test.begin_download",
            json!({ "run_id": "crash-dl", "url": "https://site.test/big.iso", "suggested_filename": "big.iso" }),
        )
        .await;
        call(&mut client, 3, "run.stop", json!({ "run_id": "crash-dl" })).await;
        // Simulate an abrupt crash leaving an orphaned `.crdownload` beside the stopped Run.
        std::fs::create_dir_all(&crash_staging_before).unwrap();
        std::fs::write(crash_staging_before.join("crashed.crdownload"), b"partial").unwrap();
        b["result"]["download_id"].as_str().unwrap().to_owned()
    });
    assert!(crash_staging.join("crashed.crdownload").exists());

    let dl_id_for_resume = dl_id.clone();
    let save_dest = env.folder().join("never-written.iso");
    let save_dest_str = save_dest.display().to_string();
    let (listed, saved) = attached_on(&dl_engine(), &env, |mut client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await;
        let resumed = call(
            &mut client,
            1,
            "run.resume",
            json!({ "run_id": "crash-dl" }),
        )
        .await;
        assert!(resumed.get("result").is_some(), "{resumed}");
        let listed = call(
            &mut client,
            2,
            "run.downloads",
            json!({ "run_id": "crash-dl" }),
        )
        .await;
        let saved = call(
            &mut client,
            3,
            "download.save_as",
            json!({ "download_id": dl_id_for_resume, "path": save_dest_str }),
        )
        .await;
        call(
            &mut client,
            4,
            "run.finish",
            json!({ "run_id": "crash-dl" }),
        )
        .await;
        (listed, saved)
    });

    assert!(
        !crash_staging.join("crashed.crdownload").exists(),
        "local resume must clear leftover .crdownload staging files"
    );
    assert_eq!(
        listed["result"]["downloads"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(listed["result"]["downloads"][0]["state"], json!("failed"));
    assert_eq!(
        listed["result"]["downloads"][0]["failure"],
        json!("interrupted_by_resume")
    );
    assert_eq!(saved["error"]["data"]["code"], json!("download_failed"));
    assert_eq!(
        saved["error"]["data"]["reason"],
        json!("interrupted_by_resume")
    );
    assert!(!save_dest.exists());
}

#[test]
fn staged_confinement_preserves_external_files_adr_0116_io_errors_and_cleans_orphan_blobs() {
    let env = TestEnv::new();
    let outside = env.folder().join("outside-host-file.txt");
    std::fs::write(&outside, b"do-not-touch").unwrap();
    let outside_str = outside.display().to_string();
    let run_folder = super::super::run::run_folder(&env, "io-honesty");
    let missing_staged = run_folder
        .join("downloads")
        .join("staging")
        .join("missing-guid");
    let missing_staged_str = missing_staged.display().to_string();
    let save_escape = env.folder().join("escape.bin").display().to_string();
    let save_missing = env.folder().join("missing.bin").display().to_string();
    let orphan_payload = "orphan-blob-only-for-already-failed-download";
    let orphan_sha = sha256_hex(orphan_payload.as_bytes());

    let (escape_save, missing_save) = attached_on(&dl_engine(), &env, |mut client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await;
        call(
            &mut client,
            1,
            "run.start",
            json!({ "run_id": "io-honesty" }),
        )
        .await;
        std::fs::create_dir_all(run_folder.join("downloads").join("staging")).unwrap();

        // 1. Path outside `downloads/staging` must be refused without reading or unlinking it.
        let b1 = call(
            &mut client,
            2,
            "test.begin_download",
            json!({ "run_id": "io-honesty", "url": "https://site.test/escape.bin", "suggested_filename": "escape.bin" }),
        )
        .await;
        let escape_res = call(
            &mut client,
            3,
            "test.complete_download_from_path",
            json!({ "run_id": "io-honesty", "position": b1["result"]["position"], "path": outside_str }),
        )
        .await;
        assert_eq!(
            escape_res["error"]["data"]["code"],
            json!("file_write_failed")
        );
        assert_eq!(escape_res["error"]["data"]["reason"], json!("other"));

        let escape_save = call(
            &mut client,
            4,
            "download.save_as",
            json!({ "download_id": b1["result"]["download_id"], "path": save_escape }),
        )
        .await;

        // 2. Missing staged file inside `downloads/staging` preserves `not_found` + `ENOENT`
        //    in `run_downloads` rather than hardcoding `storage_full` / `null`.
        let b2 = call(
            &mut client,
            5,
            "test.begin_download",
            json!({ "run_id": "io-honesty", "url": "https://site.test/missing.bin", "suggested_filename": "missing.bin" }),
        )
        .await;
        let missing_res = call(
            &mut client,
            6,
            "test.complete_download_from_path",
            json!({ "run_id": "io-honesty", "position": b2["result"]["position"], "path": missing_staged_str }),
        )
        .await;
        assert_eq!(
            missing_res["error"]["data"]["code"],
            json!("file_write_failed")
        );
        assert_eq!(missing_res["error"]["data"]["reason"], json!("not_found"));

        let missing_save = call(
            &mut client,
            7,
            "download.save_as",
            json!({ "download_id": b2["result"]["download_id"], "path": save_missing }),
        )
        .await;

        // 3. Completing a download that was already failed (`placed == false`) must
        //    clean up the orphan blob from `files/<sha256>`.
        let b3 = call(
            &mut client,
            8,
            "test.begin_download",
            json!({ "run_id": "io-honesty", "url": "https://site.test/orphan.bin", "suggested_filename": "orphan.bin" }),
        )
        .await;
        call(
            &mut client,
            9,
            "test.fail_download",
            json!({ "run_id": "io-honesty", "position": b3["result"]["position"], "reason": "already_failed" }),
        )
        .await;
        call(
            &mut client,
            10,
            "test.complete_download",
            json!({ "run_id": "io-honesty", "position": b3["result"]["position"], "text": orphan_payload }),
        )
        .await;

        call(
            &mut client,
            11,
            "run.finish",
            json!({ "run_id": "io-honesty" }),
        )
        .await;
        (escape_save, missing_save)
    });

    assert_eq!(
        std::fs::read(&outside).unwrap(),
        b"do-not-touch",
        "external file outside staging dir must never be unlinked or modified"
    );
    assert_eq!(
        escape_save["error"]["data"]["code"],
        json!("file_write_failed")
    );
    assert_eq!(escape_save["error"]["data"]["side"], json!("engine"));
    assert_eq!(escape_save["error"]["data"]["reason"], json!("other"));

    assert_eq!(
        missing_save["error"]["data"]["code"],
        json!("file_write_failed")
    );
    assert_eq!(missing_save["error"]["data"]["side"], json!("engine"));
    assert_eq!(missing_save["error"]["data"]["reason"], json!("not_found"));
    #[cfg(unix)]
    assert_eq!(missing_save["error"]["data"]["os_code"], json!("ENOENT"));

    assert!(
        !super::super::run::run_folder(&env, "io-honesty")
            .join("files")
            .join(orphan_sha)
            .exists(),
        "orphan blob from placed == false completion must be removed"
    );
}

#[test]
fn daemon_download_save_as_cancelled_mid_stream_returns_call_cancelled() {
    let env = TestEnv::new();
    let payload = "x".repeat(160 * 1024);

    let reply = per_install_on(&dl_engine(), &env, |mut talk| async move {
        talk.ok(1, "run.start", json!({ "run_id": "cancel-dl" }))
            .await;
        let b = talk
            .ok(
                2,
                "test.begin_download",
                json!({ "run_id": "cancel-dl", "url": "https://site.test/big.bin", "suggested_filename": "big.bin" }),
            )
            .await;
        talk.ok(
            3,
            "test.complete_download",
            json!({ "run_id": "cancel-dl", "position": b["position"], "text": payload }),
        )
        .await;

        let client = talk.client();
        client
            .send(&[
                json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "download.save_as",
                    "params": { "download_id": b["download_id"] },
                }),
                credit(4, 1),
            ])
            .await;
        // Receive the first 64 KiB chunk, then cancel before granting further credits.
        loop {
            let msg = within(client).await;
            if msg["method"] == json!("$/chunk") && msg["params"]["id"] == json!(4) {
                break;
            }
        }
        client
            .send(&[json!({
                "jsonrpc": "2.0",
                "method": "$/cancel",
                "params": { "id": 4 },
            })])
            .await;
        loop {
            let msg = within(client).await;
            if msg["id"] == json!(4) {
                break msg;
            }
        }
    });

    assert_eq!(
        reply["error"]["data"]["code"],
        json!("call_cancelled"),
        "cancelled download.save_as stream must return call_cancelled, not Ok: {reply}"
    );
}

#[test]
fn named_token_authority_enforced_on_run_downloads_and_download_save_as() {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_protocol::daemon::DaemonEndpoint;
    use secrecy::SecretString;
    use tokio::io::{AsyncBufReadExt as _, BufReader};

    use crate::accounts::{AccountsStore, TokenScope};
    use crate::clock::Clock;
    use crate::daemon::{DaemonOptions, Drain, Holds, NoHandover};
    use crate::engine::{Dependencies, RunStateLocation};
    use crate::entropy::Entropy;
    use crate::home::Home;
    use crate::ops::Ops;
    use crate::run_state::RunStateOptions;
    use crate::tasks::BlockingPolicy;
    use crate::transport::{self, Network};

    const DAEMON_TOKEN: &str = "dl-auth-daemon-token";
    const FULL_TOKEN: &str = "dl-auth-full-token";
    const READONLY_TOKEN: &str = "dl-auth-readonly-token";

    let env = TestEnv::new();
    let accounts_path = env.home().join("0.0").join("accounts-store.sqlite");
    let accounts = AccountsStore::open(&accounts_path, None).unwrap();
    let now: jiff::Timestamp = "2026-01-05T09:00:00Z".parse().unwrap();
    accounts
        .add_scoped_named_token(
            "full-dl",
            &SecretString::from(FULL_TOKEN),
            TokenScope::Full,
            now,
        )
        .unwrap();
    accounts
        .add_scoped_named_token(
            "ro-dl",
            &SecretString::from(READONLY_TOKEN),
            TokenScope::ReadOnly,
            now,
        )
        .unwrap();
    let revocations = accounts.revocations();

    let engine = dl_engine();
    let runtime = goodfetch_test_support::real_time_runtime();
    let (ro_list, ro_save, rev_list, rev_save) = runtime.block_on(async {
        let (network, dialer) = transport::in_memory();
        let (listener, _) = Network::InMemory(network)
            .listen(Path::new("dl-auth-daemon.sock"))
            .unwrap();
        let dependencies = Dependencies {
            environment: BTreeMap::new(),
            keychain: crate::secrets::Keychain::absent(),
            home: Home::new(env.home().to_owned()),
            clock: Clock::system(),
            entropy: Entropy::from_os().unwrap(),
            blocking: BlockingPolicy::Threads,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: crate::politeness::PolitenessOptions::default(),
        };
        let shutdown = tokio_util::sync::CancellationToken::new();
        let options = DaemonOptions {
            token: DAEMON_TOKEN.to_owned(),
            endpoint: DaemonEndpoint::Unix("dl-auth-daemon.sock".into()),
            pid: 4299,
            idle_timeout: Duration::from_secs(600),
            keep_alive: false,
            holds: Holds::new(),
            succession: Arc::new(NoHandover),
            drain: Drain {
                asked: Some(shutdown.clone()),
                grace: Duration::from_secs(5),
            },
            install: None,
            ops: Ops::default(),
            websocket: None,
            live_view: None,
            accounts: Some(accounts),
            http_listener: None,
        };
        let server = tokio::spawn(async move {
            let _ = engine.run_daemon(listener, dependencies, options).await;
        });

        let open_conn = |token: &str| {
            let dialer = dialer.clone();
            let token = token.to_owned();
            async move {
                let (reader, writer) = dialer.connect().await.unwrap().split();
                let mut client = super::super::Client {
                    lines: BufReader::new(reader).lines(),
                    writer,
                };
                let mut msg = hello("collie", "0.1");
                msg["params"]["token"] = json!(token);
                client.send(&[msg]).await;
                let reply = within(&mut client).await;
                assert!(reply.get("result").is_some(), "hello failed: {reply}");
                client
            }
        };

        let mut full = open_conn(FULL_TOKEN).await;
        let mut ro = open_conn(READONLY_TOKEN).await;

        let started = call(&mut full, 1, "run.start", json!({ "run_id": "dl-auth" })).await;
        assert!(started.get("result").is_some(), "{started}");
        let b = call(
            &mut full,
            2,
            "test.begin_download",
            json!({ "run_id": "dl-auth", "url": "https://site.test/r.csv", "suggested_filename": "r.csv" }),
        )
        .await;
        call(
            &mut full,
            3,
            "test.complete_download",
            json!({ "run_id": "dl-auth", "position": b["result"]["position"], "text": "a,b\n1,2\n" }),
        )
        .await;
        let download_id = b["result"]["download_id"].as_str().unwrap().to_owned();

        // Read-only Named token may list `run.downloads` (Read) but is refused on
        // `download.save_as` (IdempotentWrite).
        let ro_list = call(&mut ro, 1, "run.downloads", json!({ "run_id": "dl-auth" })).await;
        let ro_save = call(
            &mut ro,
            2,
            "download.save_as",
            json!({ "download_id": download_id }),
        )
        .await;

        // Revoke the full Named token; both `run.downloads` and `download.save_as`
        // must immediately fail with `token_not_authorized` (`revoked`).
        revocations.mark_revoked("full-dl");
        let rev_list = call(&mut full, 4, "run.downloads", json!({ "run_id": "dl-auth" })).await;
        let rev_save = call(
            &mut full,
            5,
            "download.save_as",
            json!({ "download_id": download_id }),
        )
        .await;

        drop(ro);
        drop(full);
        shutdown.cancel();
        let _ = server.await;
        (ro_list, ro_save, rev_list, rev_save)
    });

    assert_eq!(
        ro_list["result"]["downloads"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(
        (
            &ro_save["error"]["data"]["code"],
            &ro_save["error"]["data"]["reason"],
        ),
        (&json!("token_not_authorized"), &json!("read_only_scope")),
        "{ro_save}"
    );
    assert_eq!(
        (
            &rev_list["error"]["data"]["code"],
            &rev_list["error"]["data"]["reason"],
        ),
        (&json!("token_not_authorized"), &json!("revoked")),
        "{rev_list}"
    );
    assert_eq!(
        (
            &rev_save["error"]["data"]["code"],
            &rev_save["error"]["data"]["reason"],
        ),
        (&json!("token_not_authorized"), &json!("revoked")),
        "{rev_save}"
    );
}
