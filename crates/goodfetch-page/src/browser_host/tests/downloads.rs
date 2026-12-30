//! Regression tests for Browser host download replication (`browser_host/downloads.rs`,
//! `reader.rs`, `link.rs`, `calls.rs`, `remote_sessions.rs`, `translation.rs`; #3288).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use goodfetch_engine::run_files::{ActiveDownloadOutcome, DOWNLOAD_STARTED_NOTIFICATION};
use goodfetch_engine::wire;
use goodfetch_protocol::checkpoint::FILE_WRITE_FAILED;
use goodfetch_protocol::connection::CANCEL;
use goodfetch_protocol::download::{DOWNLOAD_SAVE_AS, DownloadId, DownloadSaved};
use goodfetch_protocol::events::CREDIT;
use goodfetch_protocol::page::CHUNK;
use goodfetch_protocol::run::RUN_FINISH;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::sync::{AtomicBool, Ordering};

use super::super::calls::{Outbound, TransportGeneration};
use super::super::offline::HostKind;
use super::super::remote_sessions::{RemoteDownloadSlot, RemoteState};
use super::super::{MAX_REMOTE_EPHEMERAL_IDS, OUTGOING_CAPACITY};
use super::harness::*;

fn sha256_hex(bytes: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(&Sha256::digest(bytes))
}

fn chunk_line(id: &Value, bytes: &[u8]) -> Vec<u8> {
    wire::notification_line(
        CHUNK,
        &json!({
            "id": id,
            "data": data_encoding::BASE64.encode(bytes),
        }),
    )
}

fn download_started_line(download_id: &str, page_id: &str, url: &str, filename: &str) -> Vec<u8> {
    wire::notification_line(
        DOWNLOAD_STARTED_NOTIFICATION,
        &json!({
            "download_id": download_id,
            "page_id": page_id,
            "url": url,
            "suggested_filename": filename,
        }),
    )
}

async fn read_download_row(
    run: &goodfetch_engine::runs::RunParts,
    position: u64,
) -> Option<(String, Option<i64>, Option<String>, Option<String>)> {
    run.state
        .read(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT state, size, sha256, failure_code FROM run_downloads WHERE position = ?1",
            )?;
            let mut rows = stmt.query([i64::try_from(position).unwrap_or(i64::MAX)])?;
            if let Some(row) = rows.next()? {
                Ok(Some((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                )))
            } else {
                Ok(None)
            }
        })
        .await
        .expect("read run_downloads row")
}

async fn count_download_rows(run: &goodfetch_engine::runs::RunParts) -> i64 {
    run.state
        .read(|conn| {
            let mut stmt = conn.prepare_cached("SELECT COUNT(*) FROM run_downloads")?;
            let mut rows = stmt.query([])?;
            Ok(rows.next()?.map_or(0, |r| r.get::<_, i64>(0).unwrap_or(0)))
        })
        .await
        .expect("count run_downloads")
}

/// Regression for B2 + S5: when staging fails during a >1 MiB (>16-chunk)
/// credit-gated download replication stream, `drive_download_stream` detaches
/// `chunks`, closes `chunk_rx`, settles `$/cancel` so the Browser host never
/// deadlocks waiting for credit 17, and records `file_write_failed` (never
/// shadowed by `call_cancelled`).
///
/// Covers: `story:5-37`
#[test]
fn download_replication_write_error_cancels_remote_stream_and_records_file_write_failed() {
    run_with_context(|run, context| async move {
        let (_remote, link, peer) =
            test_link_with_in_memory_peer(HostKind::Hosted, &run, &context).await;

        // Pre-create a directory at the exact staging file path so opening the
        // staging file fails deterministically with EISDIR on every OS/uid.
        let staging_dir = run.files.downloads_staging_dir();
        let faulty_staged_path = staging_dir.join(format!("bh-{}-1", link.link_id));
        #[expect(
            clippy::disallowed_methods,
            reason = "unit test plants a directory collision at the staging path to force an I/O write error"
        )]
        std::fs::create_dir_all(&faulty_staged_path).expect("plant directory at staging path");

        let saw_cancel = Arc::new(AtomicBool::new(false));
        let saw_cancel_peer = Arc::clone(&saw_cancel);
        let peer_tasks = tokio_util::task::TaskTracker::new();
        peer_tasks.spawn(async move {
            let (reader, mut writer) = peer.split();
            let mut lines = BufReader::new(reader).lines();

            // Announce a >1 MiB (20 * 64 KiB) download from the Browser host.
            let started = download_started_line(
                "remote-dl-big",
                "remote-page-1",
                "https://example.test/archive.bin",
                "archive.bin",
            );
            writer.write_all(&started).await.expect("write started");
            writer.flush().await.expect("flush started");

            // Wait for `download.save_as`.
            let save_req: Value = loop {
                let raw_line = lines.next_line().await.expect("read").expect("save_as");
                let msg: Value = serde_json::from_str(&raw_line).expect("json");
                if msg["method"] == json!(DOWNLOAD_SAVE_AS.name) {
                    break msg;
                }
            };
            let req_id = save_req["id"].clone();
            let total_chunks: u32 = 20;
            let chunk_bytes = vec![0xAB_u8; 64 * 1024];
            let mut sent_chunks: u32 = 0;

            // Credit-gated remote stream matching real `CallStream::spend(1)`:
            // after 16 chunks (1 MiB) the peer blocks until more `$/credit` or
            // `$/cancel` arrives.
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).expect("json");
                if msg["method"] == json!(CREDIT) && msg["params"]["id"] == req_id {
                    let granted = u32::try_from(
                        msg["params"]["credits"].as_u64().unwrap_or(0),
                    )
                    .unwrap_or(0);
                    for _ in 0..granted {
                        if sent_chunks >= total_chunks {
                            break;
                        }
                        let frame = chunk_line(&req_id, &chunk_bytes);
                        if writer.write_all(&frame).await.is_err() {
                            return;
                        }
                        sent_chunks += 1;
                    }
                    let _ = writer.flush().await;
                } else if msg["method"] == json!(CANCEL) && msg["params"]["id"] == req_id {
                    saw_cancel_peer.store(true, Ordering::SeqCst);
                    let reply = format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":{req_id},\"error\":{{\"code\":-32000,\"message\":\"cancelled\",\"data\":{{\"code\":\"call_cancelled\",\"retryable\":false,\"details\":{{}}}}}}}}\n"
                    );
                    let _ = writer.write_all(reply.as_bytes()).await;
                    let _ = writer.flush().await;
                    break;
                }
            }
        });
        peer_tasks.close();

        // Wait for row 1 to appear, then await its terminal outcome without deadlocking.
        let outcome = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(outcome) = run.files.wait_download(1).await {
                    return outcome;
                }
                if let Some((state, _, _, failure_code)) = read_download_row(&run, 1).await
                    && state != "active"
                {
                    return ActiveDownloadOutcome::Failed {
                        code: failure_code.unwrap_or_default(),
                        reason: String::new(),
                        io_reason: None,
                        os_code: None,
                    };
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("staging write error on >1 MiB stream must settle promptly without deadlocking");

        match outcome {
            ActiveDownloadOutcome::Failed { code, .. } => {
                assert_eq!(
                    code, FILE_WRITE_FAILED.name,
                    "write error must record file_write_failed, not call_cancelled or download_failed"
                );
            }
            ActiveDownloadOutcome::Complete { .. } => {
                panic!("faulty staging path must not complete");
            }
        }
        peer_tasks.wait().await;
        assert!(
            saw_cancel.load(Ordering::SeqCst),
            "Browser host must receive $/cancel when staging write fails"
        );
        let row = read_download_row(&run, 1).await.expect("row 1");
        assert_eq!(row.0, "failed");
        assert_eq!(row.3.as_deref(), Some(FILE_WRITE_FAILED.name));

        link.shutdown().await;
        #[expect(
            clippy::disallowed_methods,
            reason = "unit test removes planted directory fixture after shutdown"
        )]
        let _ = std::fs::remove_dir(&faulty_staged_path);
    });
}

/// Regression for B2 + S4 + S5: unreadable `DownloadSaved` replies, remote
/// error replies (with buffered trailing chunks), and SHA-256 mismatches all
/// drop `writer_state` before unlinking `staged_path`, leaving zero staging
/// files behind and skipping post-loop chunk drain on error.
///
/// Covers: `story:5-37`
#[test]
fn download_replication_decode_error_remote_error_and_mismatch_unlink_staging() {
    run_with_context(|run, context| async move {
        let (_remote, link, peer) =
            test_link_with_in_memory_peer(HostKind::Hosted, &run, &context).await;
        let gen1 = TransportGeneration(1);
        let staging_dir = run.files.downloads_staging_dir();

        let peer_tasks = tokio_util::task::TaskTracker::new();
        peer_tasks.spawn(async move {
            let (reader, mut writer) = peer.split();
            let mut lines = BufReader::new(reader).lines();
            let mut handled = 0_u32;
            while handled < 3 {
                let raw_line = lines.next_line().await.expect("read").expect("req");
                let msg: Value = serde_json::from_str(&raw_line).expect("json");
                if msg["method"] != json!(DOWNLOAD_SAVE_AS.name) {
                    continue;
                }
                let req_id = msg["id"].clone();
                let dl_id = msg["params"]["download_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                // Wait for initial `$/credit` before sending chunks.
                loop {
                    let credit_line = lines.next_line().await.expect("read").expect("credit");
                    let cmsg: Value = serde_json::from_str(&credit_line).expect("json");
                    if cmsg["method"] == json!(CREDIT) && cmsg["params"]["id"] == req_id {
                        break;
                    }
                }
                let frame = chunk_line(&req_id, b"partial-staged-payload");
                writer.write_all(&frame).await.expect("write chunk");
                let reply = match dl_id.as_str() {
                    "dl-bad-decode" => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": { "unexpected": true }
                    }),
                    "dl-remote-err" => {
                        // Also push a second chunk right before error reply so
                        // `chunk_rx` has a buffered chunk when reply wins.
                        let extra = chunk_line(&req_id, b"should-not-drain");
                        writer.write_all(&extra).await.expect("write extra chunk");
                        json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "error": {
                                "code": -32000,
                                "message": "remote failed",
                                "data": {
                                    "code": "download_failed",
                                    "retryable": false,
                                    "details": { "reason": "remote aborted" }
                                }
                            }
                        })
                    }
                    "dl-mismatch" => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": DownloadSaved {
                            size: 22,
                            sha256: "0".repeat(64),
                            written: false,
                        }
                    }),
                    other => panic!("unexpected download_id: {other}"),
                };
                let mut reply_bytes = serde_json::to_vec(&reply).expect("encode reply");
                reply_bytes.push(b'\n');
                writer.write_all(&reply_bytes).await.expect("write reply");
                writer.flush().await.expect("flush reply");
                handled += 1;
            }
        });
        peer_tasks.close();

        // 1. DownloadSaved decode error unlinks staging file.
        let bad_decode_path = staging_dir.join("bad-decode.stage");
        let err1 = link
            .stream_download_chunks(
                gen1,
                "dl-bad-decode",
                &staging_dir,
                "bad-decode.stage",
                CancellationToken::new(),
            )
            .await
            .expect_err("malformed DownloadSaved must fail");
        assert_eq!(err1.code(), "internal_error");
        assert!(
            !bad_decode_path.exists(),
            "DownloadSaved decode error must drop writer_state and unlink staged file"
        );

        // 2. Remote error reply skips post-loop chunk drain and unlinks staging file.
        let remote_err_path = staging_dir.join("remote-err.stage");
        let err2 = link
            .stream_download_chunks(
                gen1,
                "dl-remote-err",
                &staging_dir,
                "remote-err.stage",
                CancellationToken::new(),
            )
            .await
            .expect_err("remote error must fail");
        assert_eq!(err2.code(), "download_failed");
        assert!(
            !remote_err_path.exists(),
            "remote error must drop writer_state and unlink staged file"
        );

        // 3. SHA-256 mismatch unlinks staging file and returns file_write_failed.
        let mismatch_path = staging_dir.join("mismatch.stage");
        let err3 = link
            .stream_download_chunks(
                gen1,
                "dl-mismatch",
                &staging_dir,
                "mismatch.stage",
                CancellationToken::new(),
            )
            .await
            .expect_err("sha256 mismatch must fail");
        assert_eq!(err3.code(), FILE_WRITE_FAILED.name);
        assert!(
            !mismatch_path.exists(),
            "integrity mismatch must unlink staged file"
        );

        peer_tasks.wait().await;
        link.shutdown().await;
    });
}

/// Regression for B3 + S3b: when the `outgoing` channel is at full capacity
/// (`OUTGOING_CAPACITY` = 1024), `enqueue_download_stream` waits via
/// `outgoing.reserve()` without failing, and `drive_download_stream` both
/// drains `chunk_rx` under `outgoing` backpressure and delivers coalesced
/// initial + refill `$/credit` frames with zero dropped credits.
///
/// Covers: `story:5-37`
#[test]
fn download_replication_backpressure_delivers_request_and_coalesced_credits_without_deadlock() {
    run_with_context(|run, context| async move {
        let (_remote, link, outgoing, mut outgoing_rx) =
            test_link_with_channel(&run, &context, OUTGOING_CAPACITY);
        let gen1 = TransportGeneration(1);
        let staging_dir = run.files.downloads_staging_dir();

        // Completely saturate `outgoing` (1024/1024) before starting replication.
        for _ in 0..OUTGOING_CAPACITY {
            outgoing
                .try_send(Outbound::Bytes(b"filler\n".to_vec()))
                .expect("fill outgoing to capacity");
        }

        let stream_link = Arc::clone(&link);
        let stream_dir = staging_dir.clone();
        let (done_tx, mut done_rx) = oneshot::channel();
        let stream_tasks = tokio_util::task::TaskTracker::new();
        stream_tasks.spawn(async move {
            let outcome = stream_link
                .stream_download_chunks(
                    gen1,
                    "dl-backpressure",
                    &stream_dir,
                    "bp.stage",
                    CancellationToken::new(),
                )
                .await;
            let _ = done_tx.send(outcome);
        });
        stream_tasks.close();

        // Give `enqueue_download_stream` turns to park on `outgoing.reserve()`.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            done_rx.try_recv().is_err(),
            "enqueue_download_stream must await outgoing.reserve() rather than failing on Full"
        );

        // Drain the 1024 fillers, then read the queued `download.save_as` request.
        for _ in 0..OUTGOING_CAPACITY {
            assert!(outgoing_rx.recv().await.is_some());
        }
        let req_id = match tokio::time::timeout(Duration::from_secs(2), outgoing_rx.recv())
            .await
            .expect("receive download.save_as request")
            .expect("outgoing open")
        {
            Outbound::Request { id, bytes } => {
                let parsed: Value = serde_json::from_slice(&bytes).expect("json");
                assert_eq!(parsed["method"], json!(DOWNLOAD_SAVE_AS.name));
                assert_eq!(parsed["params"]["download_id"], json!("dl-backpressure"));
                id
            }
            Outbound::Bytes(_) => panic!("expected Outbound::Request before $/credit"),
        };

        // Re-fill `outgoing` to 1024 BEFORE initial `$/credit` can be sent (if
        // initial credit still wasn't sent yet, fill remaining slots to cap).
        let mut initial_credits = 0_u64;
        while let Ok(item) = outgoing_rx.try_recv() {
            if let Outbound::Bytes(bytes) = item {
                let msg: Value = serde_json::from_slice(&bytes).expect("json");
                if msg["method"] == json!(CREDIT) {
                    initial_credits += msg["params"]["credits"].as_u64().unwrap_or(0);
                }
            }
        }
        let mut refilled_fillers = 0_usize;
        while outgoing
            .try_send(Outbound::Bytes(b"filler2\n".to_vec()))
            .is_ok()
        {
            refilled_fillers += 1;
        }
        // Drain fillers and collect initial 16 credits.
        for _ in 0..refilled_fillers {
            let item = outgoing_rx.recv().await.expect("filler2");
            if let Outbound::Bytes(bytes) = item
                && bytes != b"filler2\n"
            {
                let msg: Value = serde_json::from_slice(&bytes).expect("json");
                if msg["method"] == json!(CREDIT) {
                    initial_credits += msg["params"]["credits"].as_u64().unwrap_or(0);
                }
            }
        }
        while initial_credits < 16 {
            let item = tokio::time::timeout(Duration::from_secs(2), outgoing_rx.recv())
                .await
                .expect("initial $/credit must arrive after backpressure clears")
                .expect("outgoing open");
            if let Outbound::Bytes(bytes) = item {
                let msg: Value = serde_json::from_slice(&bytes).expect("json");
                assert_eq!(msg["method"], json!(CREDIT));
                initial_credits += msg["params"]["credits"].as_u64().unwrap_or(0);
            }
        }
        assert_eq!(initial_credits, 16);

        // Now saturate `outgoing` to 1024 AGAIN and feed 40 chunks (>32-slot
        // `chunk_rx` capacity) into `chunk_tx` while `outgoing` is completely
        // full! This proves `drive_download_stream` still drains `chunk_rx`
        // during backpressure and coalesces all 40 refill credits without
        // dropping any.
        let chunk_tx = link
            .calls
            .lock()
            .chunks
            .get(&req_id)
            .expect("chunks sender registered")
            .1
            .clone();
        for _ in 0..OUTGOING_CAPACITY {
            outgoing
                .try_send(Outbound::Bytes(b"filler3\n".to_vec()))
                .expect("saturate outgoing before chunk burst");
        }
        let chunk_payload = vec![0x5A_u8; 4096];
        let mut full_payload = Vec::with_capacity(44 * 4096);
        for _ in 0..40 {
            tokio::time::timeout(Duration::from_secs(2), chunk_tx.send(chunk_payload.clone()))
                .await
                .expect("chunk_rx must drain even while outgoing is full")
                .expect("chunk_tx open");
            full_payload.extend_from_slice(&chunk_payload);
        }
        // Let `drive_download_stream` stage all 40 chunks and accumulate refill credits.
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
        // Drain the 1024 fillers and collect the coalesced refill credits.
        for _ in 0..OUTGOING_CAPACITY {
            assert!(outgoing_rx.recv().await.is_some());
        }
        let mut refill_credits = 0_u64;
        while refill_credits < 40 {
            let item = tokio::time::timeout(Duration::from_secs(2), outgoing_rx.recv())
                .await
                .expect("refill $/credit must arrive without drops")
                .expect("outgoing open");
            if let Outbound::Bytes(bytes) = item {
                let msg: Value = serde_json::from_slice(&bytes).expect("json");
                assert_eq!(msg["method"], json!(CREDIT));
                refill_credits += msg["params"]["credits"].as_u64().unwrap_or(0);
            }
        }
        assert_eq!(refill_credits, 40);

        // Send the remaining 4 chunks and deliver the final `DownloadSaved` reply.
        for _ in 0..4 {
            chunk_tx
                .send(chunk_payload.clone())
                .await
                .expect("send remaining chunk");
            full_payload.extend_from_slice(&chunk_payload);
        }
        let saved = DownloadSaved {
            size: u64::try_from(full_payload.len()).expect("len"),
            sha256: sha256_hex(&full_payload),
            written: false,
        };
        let reply_json = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": saved,
        }))
        .expect("encode reply");
        let goodfetch_engine::framing::Incoming::Reply { answer, .. } =
            goodfetch_engine::framing::decode(reply_json).expect("decode reply")
        else {
            panic!("expected reply");
        };
        let reply_tx = link
            .calls
            .lock()
            .pending
            .remove(&req_id)
            .expect("pending call")
            .reply;
        reply_tx.send(answer).expect("deliver reply");

        let (staged_path, result_saved) = tokio::time::timeout(Duration::from_secs(2), done_rx)
            .await
            .expect("stream task completes")
            .expect("oneshot ok")
            .expect("stream succeeds");
        stream_tasks.wait().await;
        assert_eq!(result_saved, saved);
        assert!(staged_path.exists());
        #[expect(
            clippy::disallowed_methods,
            reason = "unit test removes staged file after verifying replication"
        )]
        let _ = std::fs::remove_file(&staged_path);
        link.shutdown().await;
    });
}

/// Regression for B3 + S3a + S7: `!ready`, stale/mismatched generation,
/// Personal `Offline`, and `shutdown.is_cancelled()` are all rejected by both
/// `LinkReader::dispatch_download_started` and `enqueue_download_stream`.
///
/// Covers: `story:5-37`
#[test]
fn download_replication_rejects_unready_offline_stale_and_shutdown_transports() {
    run_with_context(|run, context| async move {
        let staging_dir = run.files.downloads_staging_dir();

        // Subcase A: attached transport that is NOT yet marked ready (`active.ready == false`).
        let (remote, link) = test_link(HostKind::Personal, &run, &context);
        let (outgoing, mut outgoing_rx) = mpsc::channel::<Outbound>(8);
        let (gen1, _) = link
            .calls
            .lock()
            .attach_transport(outgoing.clone(), link.shutdown.child_token());
        assert!(!link.calls.lock().is_generation_ready(gen1));

        let reader1 = test_link_reader(&link, &remote, gen1, outgoing.clone());
        reader1
            .dispatch(download_started_line(
                "dl-unready",
                "p-1",
                "https://example.test/a",
                "a.bin",
            ))
            .await;
        assert!(
            remote.lock_state().remote_downloads.is_empty(),
            "unready transport must ignore $/download_started"
        );
        let err_unready = link
            .stream_download_chunks(
                gen1,
                "dl-unready",
                &staging_dir,
                "unready.stage",
                CancellationToken::new(),
            )
            .await
            .expect_err("unready transport must refuse download.save_as");
        assert_eq!(err_unready.code(), "browser_host_unreachable");
        assert!(outgoing_rx.try_recv().is_err());

        // Subcase B: ready gen1 rejects stale/wrong generation frames and calls.
        assert!(link.mark_generation_ready(gen1));
        link.tracker.mark_opened().await;
        let stale_reader =
            test_link_reader(&link, &remote, TransportGeneration(99), outgoing.clone());
        stale_reader
            .dispatch(download_started_line(
                "dl-stale-gen",
                "p-1",
                "https://example.test/b",
                "b.bin",
            ))
            .await;
        assert!(
            remote.lock_state().remote_downloads.is_empty(),
            "stale generation $/download_started must be ignored"
        );
        let err_stale = link
            .stream_download_chunks(
                TransportGeneration(99),
                "dl-stale-gen",
                &staging_dir,
                "stale.stage",
                CancellationToken::new(),
            )
            .await
            .expect_err("mismatched generation must be refused");
        assert_eq!(err_stale.code(), "browser_host_unreachable");
        assert!(outgoing_rx.try_recv().is_err());

        // Subcase C: Personal tracker goes Offline while transport stays attached/ready.
        let _ = link
            .tracker
            .on_link_lost_with_pause_if(|| true, || None)
            .await
            .expect("personal goes offline");
        assert!(link.tracker.is_offline());
        reader1
            .dispatch(download_started_line(
                "dl-offline",
                "p-1",
                "https://example.test/c",
                "c.bin",
            ))
            .await;
        assert!(
            remote.lock_state().remote_downloads.is_empty(),
            "offline Personal link must ignore $/download_started"
        );
        let err_offline = link
            .stream_download_chunks(
                gen1,
                "dl-offline",
                &staging_dir,
                "offline.stage",
                CancellationToken::new(),
            )
            .await
            .expect_err("offline link must refuse download.save_as");
        assert_eq!(err_offline.code(), "browser_host_unreachable");
        assert!(outgoing_rx.try_recv().is_err());

        // Subcase D: link shutdown refuses both $/download_started and enqueue.
        let _ = link.tracker.on_host_back_if(true, || true).await;
        link.shutdown.cancel();
        reader1
            .dispatch(download_started_line(
                "dl-shutdown",
                "p-1",
                "https://example.test/d",
                "d.bin",
            ))
            .await;
        assert!(remote.lock_state().remote_downloads.is_empty());
        let err_shutdown = link
            .stream_download_chunks(
                gen1,
                "dl-shutdown",
                &staging_dir,
                "shutdown.stage",
                CancellationToken::new(),
            )
            .await
            .expect_err("shutting-down link must refuse download.save_as");
        assert_eq!(err_shutdown.code(), "browser_host_unreachable");
        assert!(outgoing_rx.try_recv().is_err());
        assert_eq!(count_download_rows(&run).await, 0);

        link.shutdown().await;
    });
}

/// Regression for B5 + S2 + S3a:
/// 1. `dispatch_download_started` synchronously spawns the unified task onto
///    `link.download_tasks` so an immediate `finish_and_close()` (which calls
///    `tracker.close().await` BEFORE `drain_download_replications()`) drains
///    the entire `begin_download` + `download.save_as` flow BEFORE sending
///    `run.finish`.
/// 2. `BrowserHostLink::shutdown()` runs `owner.stop().await` THEN
///    `download_tasks.stop().await` so no download replication task outlives
///    `shutdown()`.
///
/// Covers: `story:5-37`
#[test]
fn finish_and_close_drains_in_flight_download_and_shutdown_awaits_download_tasks() {
    run_with_context(|run, context| async move {
        // --- Subcase 1: immediate `finish_and_close()` drains in-flight download ---
        let (remote, link, peer) =
            test_link_with_in_memory_peer(HostKind::Hosted, &run, &context).await;
        let gen1 = TransportGeneration(1);
        link.tracker.mark_opened().await;

        let payload = b"drained-before-run-finish-bytes".to_vec();
        let expected_sha = sha256_hex(&payload);
        let expected_len = i64::try_from(payload.len()).expect("len");
        let download_completed_before_finish = Arc::new(AtomicBool::new(false));
        let flag_peer = Arc::clone(&download_completed_before_finish);
        let payload_peer = payload.clone();

        let peer_tasks = tokio_util::task::TaskTracker::new();
        peer_tasks.spawn(async move {
            let (reader, mut writer) = peer.split();
            let mut lines = BufReader::new(reader).lines();
            let mut save_req_id: Option<Value> = None;
            let mut save_done = false;
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).expect("json");
                if msg["method"] == json!(DOWNLOAD_SAVE_AS.name) {
                    save_req_id = Some(msg["id"].clone());
                } else if msg["method"] == json!(CREDIT)
                    && save_req_id.as_ref() == Some(&msg["params"]["id"])
                    && !save_done
                {
                    let req_id = save_req_id.clone().expect("req_id");
                    let chunk = chunk_line(&req_id, &payload_peer);
                    writer.write_all(&chunk).await.expect("write chunk");
                    let saved = DownloadSaved {
                        size: u64::try_from(payload_peer.len()).expect("len"),
                        sha256: sha256_hex(&payload_peer),
                        written: false,
                    };
                    let mut reply = serde_json::to_vec(&json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": saved,
                    }))
                    .expect("encode reply");
                    reply.push(b'\n');
                    writer.write_all(&reply).await.expect("write reply");
                    writer.flush().await.expect("flush reply");
                    save_done = true;
                } else if msg["method"] == json!(RUN_FINISH.name) {
                    flag_peer.store(save_done, Ordering::SeqCst);
                    let reply = format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{{}}}}\n",
                        msg["id"]
                    );
                    let _ = writer.write_all(reply.as_bytes()).await;
                    let _ = writer.flush().await;
                    break;
                }
            }
        });
        peer_tasks.close();

        // Dispatch `$/download_started` synchronously and call `finish_and_close()`
        // IMMEDIATELY without yielding — `begin_download` has not even started yet.
        let (dummy_out, _dummy_rx) = mpsc::channel::<Outbound>(8);
        let reader = test_link_reader(&link, &remote, gen1, dummy_out);
        reader
            .dispatch(download_started_line(
                "remote-dl-drain",
                "remote-p-1",
                "https://example.test/report.csv",
                "report.csv",
            ))
            .await;
        tokio::time::timeout(Duration::from_secs(3), link.finish_and_close())
            .await
            .expect("finish_and_close must drain download and complete cleanly");
        peer_tasks.wait().await;

        assert!(
            download_completed_before_finish.load(Ordering::SeqCst),
            "download.save_as must finish draining BEFORE run.finish is sent"
        );
        let row = read_download_row(&run, 1).await.expect("row 1");
        assert_eq!(row.0, "complete");
        assert_eq!(row.1, Some(expected_len));
        assert_eq!(row.2.as_deref(), Some(expected_sha.as_str()));

        // --- Subcase 2: `shutdown()` awaits `download_tasks` to completion ---
        let (remote2, link2, peer2) =
            test_link_with_in_memory_peer(HostKind::Hosted, &run, &context).await;
        link2.tracker.mark_opened().await;

        let saw_save_as = Arc::new(tokio::sync::Notify::new());
        let saw_save_bg = Arc::clone(&saw_save_as);
        let shutdown_peer_tasks = tokio_util::task::TaskTracker::new();
        shutdown_peer_tasks.spawn(async move {
            let (reader, _writer) = peer2.split();
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).expect("json");
                if msg["method"] == json!(DOWNLOAD_SAVE_AS.name) {
                    saw_save_bg.notify_one();
                    // Hold peer open without replying until link2 shuts down.
                }
            }
        });
        shutdown_peer_tasks.close();

        let (dummy_out2, _dummy_rx2) = mpsc::channel::<Outbound>(8);
        let reader2 = test_link_reader(&link2, &remote2, gen1, dummy_out2);
        reader2
            .dispatch(download_started_line(
                "remote-dl-shutdown-drain",
                "remote-p-2",
                "https://example.test/stalled.bin",
                "stalled.bin",
            ))
            .await;
        tokio::time::timeout(Duration::from_secs(2), saw_save_as.notified())
            .await
            .expect("peer2 received download.save_as");

        tokio::time::timeout(Duration::from_secs(3), link2.shutdown())
            .await
            .expect("shutdown must cancel and await download_tasks");
        shutdown_peer_tasks.wait().await;

        // By the time `shutdown()` returns, the download task has ALREADY
        // settled row 2 to `failed` — zero tasks left running after shutdown.
        let row2 = read_download_row(&run, 2).await.expect("row 2");
        assert_eq!(
            row2.0, "failed",
            "shutdown() must await download_tasks so row 2 is already settled before returning"
        );
    });
}

/// Regression for B4 + S6: a Personal Browser host reconnect (`gen1 -> gen2`)
/// reusing the identical `remote_download_id` creates two distinct local
/// downloads, translates errors/text to the newest generation's local ID, and
/// clears all three maps on `prune_remote_maps`.
///
/// Covers: `story:5-37`
#[test]
fn personal_reconnect_generation_scopes_identical_remote_download_id() {
    run_with_context(|run, context| async move {
        let (remote, link, peer1) =
            test_link_with_in_memory_peer(HostKind::Personal, &run, &context).await;
        let gen1 = TransportGeneration(1);
        link.tracker.mark_opened().await;

        let spawn_simple_peer = |peer: goodfetch_engine::transport::Connection,
                                 payload: Vec<u8>| {
            let tracker = tokio_util::task::TaskTracker::new();
            tracker.spawn(async move {
                let (reader, mut writer) = peer.split();
                let mut lines = BufReader::new(reader).lines();
                let mut req_id: Option<Value> = None;
                while let Ok(Some(line)) = lines.next_line().await {
                    let msg: Value = serde_json::from_str(&line).expect("json");
                    if msg["method"] == json!(DOWNLOAD_SAVE_AS.name) {
                        req_id = Some(msg["id"].clone());
                    } else if msg["method"] == json!(CREDIT)
                        && req_id.as_ref() == Some(&msg["params"]["id"])
                    {
                        let id = req_id.take().expect("id");
                        let chunk = chunk_line(&id, &payload);
                        writer.write_all(&chunk).await.expect("write chunk");
                        let saved = DownloadSaved {
                            size: u64::try_from(payload.len()).expect("len"),
                            sha256: sha256_hex(&payload),
                            written: false,
                        };
                        let mut reply = serde_json::to_vec(&json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": saved,
                        }))
                        .expect("encode reply");
                        reply.push(b'\n');
                        writer.write_all(&reply).await.expect("write reply");
                        writer.flush().await.expect("flush reply");
                        break;
                    }
                }
            });
            tracker.close();
            tracker
        };

        let bytes_gen1 = b"generation-one-payload".to_vec();
        let peer1_tasks = spawn_simple_peer(peer1, bytes_gen1.clone());

        let mut event1 = json!({
            "download_id": "remote-dl-same",
            "page_id": "remote-page-1",
            "url": "https://example.test/v1.txt",
            "suggested_filename": "v1.txt",
        });
        remote
            .translate_download_event(&link, gen1, &mut event1)
            .await;
        let local_id_1 = event1["download_id"]
            .as_str()
            .expect("local download_id 1")
            .to_owned();
        assert_eq!(local_id_1, DownloadId::of(&link.run_id, 1).0);
        peer1_tasks.wait().await;
        let out1 = run.files.wait_download(1).await;
        assert!(
            out1.is_some()
                || read_download_row(&run, 1)
                    .await
                    .is_some_and(|r| r.0 == "complete")
        );
        let row1 = read_download_row(&run, 1).await.expect("row 1");
        assert_eq!(row1.0, "complete");
        assert_eq!(row1.2.as_deref(), Some(sha256_hex(&bytes_gen1).as_str()));

        // Reconnect Personal link to `gen2` and receive a download with the
        // EXACT SAME `remote_download_id = "remote-dl-same"`.
        let (peer2, link_conn2) = in_memory_pair().await;
        let (gen2, _) = link.attach_connection(link_conn2, Arc::clone(&remote));
        let gen2 = gen2.expect("gen2 attached");
        assert_eq!(gen2, TransportGeneration(2));
        assert!(link.mark_generation_ready(gen2));
        let _ = link.tracker.on_host_back_if(true, || true).await;
        assert!(
            !link.tracker.is_offline(),
            "reconnected Personal link must return online before gen2 download"
        );

        let bytes_gen2 = b"generation-two-distinct-payload".to_vec();
        let peer2_tasks = spawn_simple_peer(peer2, bytes_gen2.clone());

        let mut event2 = json!({
            "download_id": "remote-dl-same",
            "page_id": "remote-page-1",
            "url": "https://example.test/v2.txt",
            "suggested_filename": "v2.txt",
        });
        remote
            .translate_download_event(&link, gen2, &mut event2)
            .await;
        let local_id_2 = event2["download_id"]
            .as_str()
            .expect("local download_id 2")
            .to_owned();
        assert_eq!(local_id_2, DownloadId::of(&link.run_id, 2).0);
        assert_ne!(
            local_id_1, local_id_2,
            "gen1 and gen2 with identical remote_download_id must create two distinct local downloads"
        );
        peer2_tasks.wait().await;
        let _ = run.files.wait_download(2).await;
        let row2 = read_download_row(&run, 2).await.expect("row 2");
        assert_eq!(row2.0, "complete");
        assert_eq!(row2.2.as_deref(), Some(sha256_hex(&bytes_gen2).as_str()));

        // Object & text translation must resolve `"remote-dl-same"` to the newest generation (`gen2`).
        {
            let state = remote.lock_state();
            let mut obj = Map::new();
            obj.insert(
                "download_id".to_owned(),
                Value::String("remote-dl-same".to_owned()),
            );
            assert!(state.translate_known_object_ids(link.link_id, &mut obj, false));
            assert_eq!(obj["download_id"], json!(local_id_2));

            let mut msg = "failed saving remote-dl-same".to_owned();
            state.replace_known_ids_in_text(link.link_id, &mut msg);
            assert_eq!(msg, format!("failed saving {local_id_2}"));
        }

        link.shutdown().await;
        {
            let mut state = remote.lock_state();
            state.prune_remote_maps(&BTreeSet::from([link.link_id]));
            assert!(state.remote_downloads.is_empty());
            assert!(state.remote_download_ids.is_empty());
            assert!(state.remote_downloads_order.is_empty());
        }
    });
}

/// Regression for S6: `remote_downloads` and `remote_download_ids` are capped
/// at `MAX_REMOTE_EPHEMERAL_IDS` via FIFO insertion order, evicting oldest
/// settled entries (never lexicographically), skipping `Pending` entries, and
/// refusing new starts when all 4096 slots are `Pending`.
///
/// Covers: `story:5-37`
#[test]
fn remote_downloads_fifo_eviction_preserves_pending_and_avoids_lexicographical_hazard() {
    let link_id = 7_u64;
    let gen1 = TransportGeneration(1);
    let run_id = goodfetch_protocol::run::RunId::parse("fifo-test-run").expect("run id");
    let mut state = RemoteState::default();

    let insert_entry = |state: &mut RemoteState,
                        remote_id: &str,
                        slot: RemoteDownloadSlot,
                        position: Option<u64>| {
        let (_tx, rx) = watch::channel(slot);
        let key = (link_id, remote_id.to_owned(), gen1);
        state.remote_downloads.insert(key.clone(), rx);
        if let Some(pos) = position {
            state
                .remote_download_ids
                .insert(key, DownloadId::of(&run_id, pos));
        }
        state
            .remote_downloads_order
            .entry(link_id)
            .or_default()
            .push_back((remote_id.to_owned(), gen1));
    };

    // Plant `"download-9999"` FIRST (oldest, settled), `"download-2"` SECOND (Pending),
    // `"download-10"` THIRD (settled, lexicographically smaller than `"download-2"` and `"download-9999"`!).
    insert_entry(
        &mut state,
        "download-9999",
        RemoteDownloadSlot::Registered(DownloadId::of(&run_id, 1)),
        Some(1),
    );
    insert_entry(&mut state, "download-2", RemoteDownloadSlot::Pending, None);
    insert_entry(
        &mut state,
        "download-10",
        RemoteDownloadSlot::Registered(DownloadId::of(&run_id, 3)),
        Some(3),
    );
    for idx in 4..=MAX_REMOTE_EPHEMERAL_IDS {
        let pos = u64::try_from(idx).expect("pos");
        insert_entry(
            &mut state,
            &format!("download-fill-{idx}"),
            RemoteDownloadSlot::Registered(DownloadId::of(&run_id, pos)),
            Some(pos),
        );
    }
    assert_eq!(state.remote_downloads.len(), MAX_REMOTE_EPHEMERAL_IDS);

    // First eviction must pop `"download-9999"` (FIFO oldest), NOT `"download-10"` (lexicographically smallest).
    assert!(state.make_room_for_remote_download(link_id));
    assert!(
        !state
            .remote_downloads
            .contains_key(&(link_id, "download-9999".to_owned(), gen1))
    );
    assert!(
        !state
            .remote_download_ids
            .contains_key(&(link_id, "download-9999".to_owned(), gen1))
    );
    assert!(
        state
            .remote_downloads
            .contains_key(&(link_id, "download-2".to_owned(), gen1))
    );
    assert!(
        state
            .remote_downloads
            .contains_key(&(link_id, "download-10".to_owned(), gen1))
    );

    // Insert one more settled entry so cap is reached again; now `"download-2"` (Pending)
    // sits at the front of the FIFO queue. Next eviction must skip `"download-2"` and
    // evict `"download-10"` (oldest settled behind it).
    insert_entry(
        &mut state,
        "download-new",
        RemoteDownloadSlot::Registered(DownloadId::of(&run_id, 9001)),
        Some(9001),
    );
    assert!(state.make_room_for_remote_download(link_id));
    assert!(
        state
            .remote_downloads
            .contains_key(&(link_id, "download-2".to_owned(), gen1)),
        "Pending entry at front of queue must never be evicted"
    );
    assert!(
        !state
            .remote_downloads
            .contains_key(&(link_id, "download-10".to_owned(), gen1)),
        "oldest settled entry behind Pending must be evicted"
    );

    // All-Pending table at cap must refuse new starts without evicting anything.
    let mut all_pending = RemoteState::default();
    for idx in 0..MAX_REMOTE_EPHEMERAL_IDS {
        insert_entry(
            &mut all_pending,
            &format!("pending-{idx}"),
            RemoteDownloadSlot::Pending,
            None,
        );
    }
    assert!(
        !all_pending.make_room_for_remote_download(link_id),
        "must refuse new start when all 4096 entries are Pending"
    );
    assert_eq!(all_pending.remote_downloads.len(), MAX_REMOTE_EPHEMERAL_IDS);
}

/// Regression for S1: dropping `translate_download_event` mid-await (for
/// example when `forward_stream_batch_raced` cancels on client cancel) never
/// leaves `remote_downloads` poisoned in `Pending`; the unified task on
/// `link.download_tasks` finishes `begin_download` + replication cleanly and
/// subsequent waiters observe the registered local `DownloadId`.
///
/// Covers: `story:5-37`
#[test]
fn cancelled_translate_download_event_does_not_poison_remote_downloads() {
    run_with_context(|run, context| async move {
        let (remote, link, peer) =
            test_link_with_in_memory_peer(HostKind::Hosted, &run, &context).await;
        let gen1 = TransportGeneration(1);
        link.tracker.mark_opened().await;

        let payload = b"survived-cancelled-translate-event".to_vec();
        let expected_sha = sha256_hex(&payload);
        let payload_peer = payload.clone();
        let peer_tasks = tokio_util::task::TaskTracker::new();
        peer_tasks.spawn(async move {
            let (reader, mut writer) = peer.split();
            let mut lines = BufReader::new(reader).lines();
            let mut req_id: Option<Value> = None;
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).expect("json");
                if msg["method"] == json!(DOWNLOAD_SAVE_AS.name) {
                    req_id = Some(msg["id"].clone());
                } else if msg["method"] == json!(CREDIT)
                    && req_id.as_ref() == Some(&msg["params"]["id"])
                {
                    let id = req_id.take().expect("id");
                    let chunk = chunk_line(&id, &payload_peer);
                    writer.write_all(&chunk).await.expect("write chunk");
                    let saved = DownloadSaved {
                        size: u64::try_from(payload_peer.len()).expect("len"),
                        sha256: sha256_hex(&payload_peer),
                        written: false,
                    };
                    let mut reply = serde_json::to_vec(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": saved,
                    }))
                    .expect("encode reply");
                    reply.push(b'\n');
                    writer.write_all(&reply).await.expect("write reply");
                    writer.flush().await.expect("flush reply");
                    break;
                }
            }
        });
        peer_tasks.close();

        // Poll `translate_download_event` once (synchronously starts the unified
        // task and parks on `rx.wait_for(...)`), then immediately drop it!
        let mut event1 = json!({
            "download_id": "remote-dl-cancel-safe",
            "page_id": "remote-p-1",
            "url": "https://example.test/doc.pdf",
            "suggested_filename": "doc.pdf",
        });
        {
            let fut = remote.translate_download_event(&link, gen1, &mut event1);
            tokio::pin!(fut);
            let mut cx = Context::from_waker(Waker::noop());
            let first_poll = fut.as_mut().poll(&mut cx);
            assert!(
                matches!(first_poll, Poll::Pending),
                "first poll must park on watch::Receiver before begin_download settles"
            );
            // Dropping `fut` here simulates `forward_stream_batch_raced` cancelling it.
        }

        // A second `translate_download_event` for the same key must NOT hang on
        // a poisoned `Pending` slot; it must resolve to the single registered local ID.
        let mut event2 = json!({
            "download_id": "remote-dl-cancel-safe",
            "page_id": "remote-p-1",
            "url": "https://example.test/doc.pdf",
            "suggested_filename": "doc.pdf",
        });
        tokio::time::timeout(
            Duration::from_secs(3),
            remote.translate_download_event(&link, gen1, &mut event2),
        )
        .await
        .expect("second translate_download_event must not hang on poisoned Pending slot");
        assert_eq!(
            event2["download_id"],
            json!(DownloadId::of(&link.run_id, 1).0)
        );

        peer_tasks.wait().await;
        let _ = run.files.wait_download(1).await;
        assert_eq!(
            count_download_rows(&run).await,
            1,
            "deduplicated download must create exactly one row in run_downloads"
        );
        let row = read_download_row(&run, 1).await.expect("row 1");
        assert_eq!(row.0, "complete");
        assert_eq!(row.2.as_deref(), Some(expected_sha.as_str()));

        link.shutdown().await;
    });
}
