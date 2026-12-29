//! Streamed Run uploads (`run.upload_file`) over credited `$/upload_chunk`
//! notifications (ADRs 0056, 0085, and 0116).

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use data_encoding::BASE64;
use goodfetch_engine::run_files::RunFiles;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_protocol::connection::{CALL_CANCELLED, CallCancelledDetails, CancelledBy};
use goodfetch_protocol::events::{CREDIT, CreditParams};
use goodfetch_protocol::page::CHUNK_BYTES;
use goodfetch_protocol::page::files::{
    RUN_UPLOAD_FILE, RunUploadFileParams, UPLOAD_CHUNK_CREDITS, UploadChunkParams, UploadId,
    UploadedFile,
};
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;

use super::fs::{
    check_storage_not_critical, create_partial_file, finalize_partial_file, remove_dir_best_effort,
    staging_partial_path, storage_io_error,
};
use super::{
    RunUploads, StagingDirGuard, StreamReservation, UPLOADS_DIR, invalid, validate_file_name,
};

/// Maximum RFC 4648 standard Base64 length for one [`CHUNK_BYTES`] chunk
/// (`ceil(65_536 / 3) * 4 = 87_384` bytes).
pub(super) const MAX_CHUNK_BASE64_BYTES: usize = CHUNK_BYTES.div_ceil(3) * 4;

/// Streams a file from the Client over `$/upload_chunk` notifications under
/// `$/credit` flow control into `<run_folder>/uploads/stream-<seq>/<name>` and
/// registers its [`UploadId`] on `uploads` (ADRs 0056, 0085 and 0116).
pub(crate) async fn stage_streamed(
    identity: &RunIdentity,
    run_files: &RunFiles,
    uploads: &RunUploads,
    params: RunUploadFileParams,
    context: &CallContext,
) -> Result<UploadedFile, CallError> {
    validate_file_name(&params.name)?;
    check_storage_not_critical(identity, run_files)?;
    let mut reservation = uploads.reserve_stream()?;

    let seq = uploads.next_seq();
    let upload_id = UploadId::of(identity.id(), seq);
    let dir = identity
        .folder()
        .join(UPLOADS_DIR)
        .join(format!("stream-{seq}"));
    let partial_path = staging_partial_path(&dir, &params.name);
    let final_path = dir.join(&params.name);

    // Declared before opening `file` so cancellation/drop closes `file` first
    // and then removes `dir` (important on Windows as well as Unix).
    let mut dir_guard = StagingDirGuard::new(dir.clone());
    let cancelled = dir_guard.cancelled();

    let file = match open_staged_partial(identity, &dir, &partial_path, &cancelled).await {
        Ok(file) => file,
        Err(error) => {
            dir_guard.remove(identity).await;
            return Err(error);
        }
    };

    let (file, total_size, sha256) = match receive_streamed_chunks(
        identity,
        run_files,
        &params.name,
        file,
        &mut reservation,
        &dir,
        &cancelled,
        context,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            dir_guard.remove(identity).await;
            return Err(error);
        }
    };

    if let Err(error) = finalize_staged_stream(
        identity,
        file,
        &dir,
        partial_path,
        final_path.clone(),
        cancelled,
    )
    .await
    {
        dir_guard.remove(identity).await;
        return Err(error);
    }

    reservation.commit(upload_id.clone(), final_path);
    dir_guard.disarm();

    Ok(UploadedFile {
        upload_id,
        name: params.name,
        size: total_size,
        sha256,
    })
}

async fn open_staged_partial(
    identity: &RunIdentity,
    dir: &Path,
    partial_path: &Path,
    cancelled: &CancellationToken,
) -> Result<std::fs::File, CallError> {
    let open_dir = dir.to_path_buf();
    let open_partial = partial_path.to_path_buf();
    let open_cancelled = cancelled.clone();
    identity
        .owner()
        .blocking(move || {
            let res = create_partial_file(&open_dir, &open_partial);
            if open_cancelled.is_cancelled() {
                drop(res);
                remove_dir_best_effort(&open_dir);
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "upload cancelled",
                ));
            }
            res
        })
        .await
        .map_err(|error| storage_io_error(identity, &error, "create staged upload file"))
}

async fn finalize_staged_stream(
    identity: &RunIdentity,
    file: std::fs::File,
    dir: &Path,
    rename_from: PathBuf,
    rename_to: PathBuf,
    cancelled: CancellationToken,
) -> Result<(), CallError> {
    let finalize_dir = dir.to_path_buf();
    identity
        .owner()
        .blocking(move || {
            let res = finalize_partial_file(file, &rename_from, &rename_to);
            if cancelled.is_cancelled() {
                remove_dir_best_effort(&finalize_dir);
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "upload cancelled",
                ));
            }
            res
        })
        .await
        .map_err(|error| storage_io_error(identity, &error, "finalize staged upload file"))
}

/// Validates and decodes one `$/upload_chunk` payload before touching disk:
/// rejects empty non-final chunks and enforces the encoded Base64 ceiling
/// (`MAX_CHUNK_BASE64_BYTES`) prior to Base64 allocation as well as the
/// `CHUNK_BYTES` decoded limit.
pub(super) fn decode_upload_chunk(
    chunk: &UploadChunkParams,
    name: &str,
) -> Result<Vec<u8>, CallError> {
    if !chunk.end && chunk.data_base64.is_empty() {
        return Err(invalid(
            "an empty `$/upload_chunk` is only allowed on the final chunk (`end: true`)",
        ));
    }
    if chunk.data_base64.len() > MAX_CHUNK_BASE64_BYTES {
        return Err(invalid(format!(
            "upload chunk Base64 payload of {} bytes exceeds the {MAX_CHUNK_BASE64_BYTES}-byte limit ({CHUNK_BYTES} decoded bytes)",
            chunk.data_base64.len()
        )));
    }
    let Ok(bytes) = BASE64.decode(chunk.data_base64.as_bytes()) else {
        return Err(invalid(format!(
            "upload `{name}` has invalid Base64 in `$/upload_chunk`"
        )));
    };
    if bytes.len() > CHUNK_BYTES {
        return Err(invalid(format!(
            "upload chunk of {} bytes exceeds the {CHUNK_BYTES}-byte limit",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// Receives credited `$/upload_chunk` notifications into `file`, returning the
/// completed handle, total decoded byte count, and lowercase hex SHA-256.
#[expect(
    clippy::too_many_arguments,
    reason = "streams chunks with Run identity, storage monitor, byte reservation, cancellation guard, and RPC context"
)]
async fn receive_streamed_chunks(
    identity: &RunIdentity,
    run_files: &RunFiles,
    name: &str,
    mut file: std::fs::File,
    reservation: &mut StreamReservation,
    staging_dir: &Path,
    cancelled: &CancellationToken,
    context: &CallContext,
) -> Result<(std::fs::File, u64, String), CallError> {
    let input = context.input();
    // `CallInput`'s unread room is set to `UPLOAD_CHUNK_CREDITS` (16), so a
    // client sending more unread chunks than granted fails immediately with
    // `invalid_params` on `input.next()`.
    let granted = input
        .notify(
            CREDIT,
            &CreditParams {
                id: input.id().clone(),
                credits: UPLOAD_CHUNK_CREDITS,
            },
        )
        .await;
    if !granted {
        return Err(upload_cancelled());
    }

    let mut hasher = Sha256::new();
    let mut total_size: u64 = 0;
    let mut finished = false;

    loop {
        let Some(next) = input.next().await? else {
            break;
        };
        let chunk: UploadChunkParams = next
            .read()
            .map_err(|error| invalid(format!("invalid `$/upload_chunk` payload: {error}")))?;
        let bytes = decode_upload_chunk(&chunk, name)?;

        if !bytes.is_empty() {
            check_storage_not_critical(identity, run_files)?;
            let chunk_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
            reservation.reserve_bytes(chunk_len)?;
            hasher.update(&bytes);
            total_size = total_size.saturating_add(chunk_len);
            let write_dir = staging_dir.to_path_buf();
            let write_cancelled = cancelled.clone();
            let (returned, write_res) = identity
                .owner()
                .blocking(move || {
                    let res = file.write_all(&bytes);
                    if write_cancelled.is_cancelled() {
                        drop(file);
                        remove_dir_best_effort(&write_dir);
                        return (
                            None,
                            Err(io::Error::new(
                                io::ErrorKind::Interrupted,
                                "upload cancelled",
                            )),
                        );
                    }
                    (Some(file), res)
                })
                .await;
            if let Err(error) = write_res {
                return Err(storage_io_error(identity, &error, "write upload chunk"));
            }
            file = returned.expect("invariant: file returned when write succeeded");
        }

        if chunk.end {
            finished = true;
            break;
        }

        let sent = input
            .notify(
                CREDIT,
                &CreditParams {
                    id: input.id().clone(),
                    credits: 1,
                },
            )
            .await;
        if !sent {
            break;
        }
    }

    if !finished {
        if context.is_cancelled() {
            return Err(upload_cancelled());
        }
        return Err(invalid(
            "upload stream ended before a final `$/upload_chunk` with `end: true`",
        ));
    }

    Ok((file, total_size, hex_lower(&hasher.finalize())))
}

fn upload_cancelled() -> CallError {
    CallError::new(
        &CALL_CANCELLED,
        format!(
            "`{}` was cancelled before the upload finished",
            RUN_UPLOAD_FILE.name
        ),
        &CallCancelledDetails {
            by: CancelledBy::Program,
            closed: None,
            person: None,
        },
    )
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}
