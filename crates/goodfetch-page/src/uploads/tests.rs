use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use data_encoding::BASE64;
use goodfetch_protocol::page::CHUNK_BYTES;
use goodfetch_protocol::page::files::{InputFile, UploadChunkParams, UploadId};
use tokio_util::sync::CancellationToken;

use super::batch::{ParsedInputFile, parse_input_file};
use super::fs::{
    LocalCopyError, StagedTarget, copy_local_upload, max_existing_seq, staging_partial_path,
    write_staged_bytes,
};
use super::stream::{MAX_CHUNK_BASE64_BYTES, decode_upload_chunk};
use super::{
    MAX_UPLOAD_BYTES, RunUploads, StagingDirGuard, UploadLimits, UploadsState, validate_file_name,
};
use crate::sync::Mutex;

fn uploads_with_limits(
    next_seq: u64,
    entries: usize,
    file_bytes: u64,
    run_bytes: u64,
) -> RunUploads {
    RunUploads {
        inner: Arc::new(Mutex::new(UploadsState {
            next_seq,
            staged: BTreeMap::new(),
            batch_entries: 0,
            in_flight_entries: 0,
            total_bytes: 0,
            limits: UploadLimits {
                entries,
                file_bytes,
                run_bytes,
            },
        })),
    }
}

#[test]
fn parse_input_file_refuses_engine_path_on_shared_host() {
    let input = InputFile {
        path: Some("/etc/passwd".to_owned()),
        ..InputFile::default()
    };
    let err = parse_input_file(&input, true, MAX_UPLOAD_BYTES)
        .expect_err("shared host must refuse local path");
    assert_eq!(err.code(), "invalid_params");
    assert!(err.message().contains("Daemon with accounts"));
}

#[test]
fn parse_input_file_accepts_engine_path_without_accounts() {
    let input = InputFile {
        path: Some("/tmp/upload.txt".to_owned()),
        ..InputFile::default()
    };
    assert_eq!(
        parse_input_file(&input, false, MAX_UPLOAD_BYTES).unwrap(),
        ParsedInputFile::LocalPath {
            path: "/tmp/upload.txt".to_owned(),
            name: None,
        }
    );
}

#[test]
fn parse_input_file_rejects_path_traversal_in_name() {
    let input = InputFile {
        name: Some("../escape.txt".to_owned()),
        content_base64: Some("aGVsbG8=".to_owned()),
        ..InputFile::default()
    };
    let err = parse_input_file(&input, false, MAX_UPLOAD_BYTES)
        .expect_err("traversal name must be refused");
    assert_eq!(err.code(), "path_unsafe");
}

#[test]
fn parse_input_file_rejects_ambiguous_or_empty_variants() {
    let empty = InputFile::default();
    assert_eq!(
        parse_input_file(&empty, false, MAX_UPLOAD_BYTES)
            .unwrap_err()
            .code(),
        "invalid_params"
    );
    let both = InputFile {
        upload_id: Some(UploadId("r1.upload-1".to_owned())),
        path: Some("/tmp/a.txt".to_owned()),
        ..InputFile::default()
    };
    assert_eq!(
        parse_input_file(&both, false, MAX_UPLOAD_BYTES)
            .unwrap_err()
            .code(),
        "invalid_params"
    );
}

#[test]
fn parse_input_file_accepts_in_memory_and_upload_id_on_shared_host() {
    let mem = InputFile {
        name: Some("report.txt".to_owned()),
        mime_type: Some("text/plain".to_owned()),
        content_base64: Some("aGVsbG8=".to_owned()),
        ..InputFile::default()
    };
    assert_eq!(
        parse_input_file(&mem, true, MAX_UPLOAD_BYTES).unwrap(),
        ParsedInputFile::InMemory {
            name: "report.txt".to_owned(),
            bytes: b"hello".to_vec(),
        }
    );

    let uploaded = InputFile {
        upload_id: Some(UploadId("run-1.upload-1".to_owned())),
        ..InputFile::default()
    };
    assert_eq!(
        parse_input_file(&uploaded, true, MAX_UPLOAD_BYTES).unwrap(),
        ParsedInputFile::Uploaded(UploadId("run-1.upload-1".to_owned()))
    );
}

#[test]
fn decode_upload_chunk_rejects_empty_non_final_and_oversized_encoded_chunks() {
    let req_id = goodfetch_protocol::jsonrpc::RequestId::Number(1);

    let empty_non_final = UploadChunkParams {
        id: req_id.clone(),
        data_base64: String::new(),
        end: false,
    };
    assert_eq!(
        decode_upload_chunk(&empty_non_final, "a.bin")
            .unwrap_err()
            .code(),
        "invalid_params"
    );

    let empty_final = UploadChunkParams {
        id: req_id.clone(),
        data_base64: String::new(),
        end: true,
    };
    assert_eq!(decode_upload_chunk(&empty_final, "a.bin").unwrap(), b"");

    // Encoded ceiling (MAX_CHUNK_BASE64_BYTES = 87_384) is checked before Base64 decode.
    let oversized_encoded = UploadChunkParams {
        id: req_id.clone(),
        data_base64: "!".repeat(MAX_CHUNK_BASE64_BYTES + 1),
        end: true,
    };
    let err = decode_upload_chunk(&oversized_encoded, "a.bin").unwrap_err();
    assert_eq!(err.code(), "invalid_params");
    assert!(
        err.message().contains("Base64 payload"),
        "{}",
        err.message()
    );

    // 65_537 decoded bytes still encodes to 87_384 Base64 chars, caught after decode.
    let over_decoded = UploadChunkParams {
        id: req_id,
        data_base64: BASE64.encode(&vec![0xAB; CHUNK_BYTES + 1]),
        end: true,
    };
    let err = decode_upload_chunk(&over_decoded, "a.bin").unwrap_err();
    assert_eq!(err.code(), "invalid_params");
    assert!(
        err.message().contains("65536-byte limit"),
        "{}",
        err.message()
    );
}

#[test]
fn staging_partial_path_stays_within_name_max_for_255_byte_names_and_avoids_self_collision() {
    let dir = PathBuf::from("/tmp/uploads/stream-1");
    let name_255 = format!("{}.txt", "a".repeat(251));
    assert_eq!(name_255.len(), 255);
    validate_file_name(&name_255).unwrap();
    let partial = staging_partial_path(&dir, &name_255);
    assert_eq!(partial.file_name().unwrap(), ".staging.partial");

    let colliding = staging_partial_path(&dir, ".staging.partial");
    assert_ne!(colliding.file_name().unwrap(), ".staging.partial");
}

#[test]
fn run_uploads_enforces_entry_file_and_total_byte_caps_and_reclaims_on_drop() {
    let uploads = uploads_with_limits(0, 2, 10, 15);
    let run_id = goodfetch_protocol::run::RunId::parse("run-bounds").unwrap();

    let mut first = uploads.reserve_stream().unwrap();
    first.reserve_bytes(10).unwrap();
    // Exceeding per-file limit (10) fails without consuming quota.
    assert_eq!(first.reserve_bytes(1).unwrap_err().code(), "invalid_params");
    first.commit(UploadId::of(&run_id, 1), PathBuf::from("/tmp/1"));

    let mut second = uploads.reserve_stream().unwrap();
    // Entry cap (2) blocks a third concurrent stream while second is in flight.
    assert_eq!(
        uploads.reserve_stream().err().unwrap().code(),
        "invalid_params"
    );
    // Run byte cap (15) rejects 6 bytes (10 + 6 > 15), accepts 5.
    assert_eq!(
        second.reserve_bytes(6).unwrap_err().code(),
        "invalid_params"
    );
    second.reserve_bytes(5).unwrap();
    // Dropping `second` without commit releases both its entry slot and 5 bytes.
    drop(second);

    let mut retry = uploads.reserve_stream().unwrap();
    retry.reserve_bytes(5).unwrap();
    retry.commit(UploadId::of(&run_id, 2), PathBuf::from("/tmp/2"));
    // Entry cap (2) reached once both are committed.
    assert_eq!(
        uploads.reserve_stream().err().unwrap().code(),
        "invalid_params"
    );
}

#[test]
fn batch_reservation_enforces_entry_cap_for_zero_byte_files_and_reclaims_on_drop() {
    let uploads = uploads_with_limits(0, 3, 10, 100);

    // Single batch requesting more than the entry cap fails at once.
    let mut oversized = uploads.start_batch();
    assert_eq!(
        oversized.reserve_entries(4).unwrap_err().code(),
        "invalid_params"
    );

    // 0-byte batch entries consume quota and reclaim on drop when uncommitted.
    let mut dropped_batch = uploads.start_batch();
    dropped_batch.reserve_entries(3).unwrap();
    dropped_batch.reserve_bytes(0).unwrap();
    assert_eq!(
        uploads.reserve_stream().err().unwrap().code(),
        "invalid_params"
    );
    drop(dropped_batch);

    // Reclaimed entries can now be committed across batches and streams.
    let mut committed_batch = uploads.start_batch();
    committed_batch.reserve_entries(2).unwrap();
    committed_batch.reserve_bytes(0).unwrap();
    committed_batch.commit();
    drop(committed_batch);

    // 1 slot remains (2 batch + 1 stream = 3).
    let mut extra_batch = uploads.start_batch();
    assert_eq!(
        extra_batch.reserve_entries(2).unwrap_err().code(),
        "invalid_params"
    );
    let stream = uploads.reserve_stream().unwrap();
    // At full capacity (3/3), neither streams nor new batch entries fit,
    // while a 0-entry batch (reusing existing `upload_id`s) is still allowed.
    assert_eq!(
        extra_batch.reserve_entries(1).unwrap_err().code(),
        "invalid_params"
    );
    extra_batch.reserve_entries(0).unwrap();
    drop(stream);
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous unit test fixture setup"
)]
#[test]
fn cancelled_batch_staging_tasks_leave_no_orphan_directory() {
    let temp = tempfile::tempdir().unwrap();
    let batch_root = temp.path().join("batch-1");
    let dir = batch_root.join("0");
    let target_path = dir.join("note.txt");
    let cancelled = CancellationToken::new();
    cancelled.cancel();

    let target = StagedTarget {
        batch_root: &batch_root,
        dir: &dir,
        path: &target_path,
        final_name: "note.txt",
        cancelled: &cancelled,
    };

    let write_err = write_staged_bytes(&target, b"hello").unwrap_err();
    assert_eq!(write_err.kind(), std::io::ErrorKind::Interrupted);
    assert!(!batch_root.exists());

    let source = temp.path().join("src.txt");
    std::fs::write(&source, b"source-bytes").unwrap();
    let copy_err = copy_local_upload(&source, &target, UploadLimits::default(), 1024).unwrap_err();
    assert!(matches!(
        copy_err,
        LocalCopyError::Staging(err) if err.kind() == std::io::ErrorKind::Interrupted
    ));
    assert!(!batch_root.exists());
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous unit test fixture setup"
)]
#[test]
fn max_existing_seq_seeds_past_prior_stream_and_batch_dirs_and_drop_guard_removes_dir() {
    let temp = tempfile::tempdir().unwrap();
    let uploads_dir = temp.path().join("uploads");
    std::fs::create_dir_all(uploads_dir.join("stream-4")).unwrap();
    std::fs::create_dir_all(uploads_dir.join("batch-11")).unwrap();
    std::fs::create_dir_all(uploads_dir.join("other")).unwrap();
    assert_eq!(max_existing_seq(&uploads_dir), 11);

    let doomed = uploads_dir.join("stream-12");
    std::fs::create_dir_all(&doomed).unwrap();
    std::fs::write(doomed.join(".staging.partial"), b"partial").unwrap();
    {
        let _guard = StagingDirGuard::new(doomed.clone());
    }
    assert!(!doomed.exists(), "dropping StagingDirGuard must remove dir");
}
