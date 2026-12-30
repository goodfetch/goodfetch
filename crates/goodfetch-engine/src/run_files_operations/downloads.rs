//! `run.downloads` and `download.save_as` handlers (ADRs 0001, 0085 and 0116;
//! #3288): bounded recovery of a Run's Downloads ledger and whole-file
//! delivery with single-pass integrity verification.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use goodfetch_protocol::checkpoint::{FILE_WRITE_FAILED, FileWriteFailedDetails, WriteSide};
use goodfetch_protocol::download::{
    DOWNLOAD_FAILED, DOWNLOADS_PAGE_DEFAULT, DOWNLOADS_PAGE_MAX, DownloadFailedDetails, DownloadId,
    DownloadSaveAsParams, DownloadSaved, DownloadState, DownloadSummary, RunDownloadsParams,
    RunDownloadsResult,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;

use super::{save_error, send_kept_inner};
use crate::call_error::CallError;
use crate::composition::CallContext;
use crate::run::run_error;
use crate::run_files::{self, SaveError};
use crate::runs::RunError;

/// A Download ID no Run's state names.
fn no_download(download_id: &DownloadId) -> CallError {
    CallError::protocol(
        ProtocolFailure::InvalidParams,
        format!(
            "no Run keeps a Download `{}`: a Download ID is the one the engine named",
            download_id.0
        ),
    )
}

/// `download_failed` for a Download that failed, was cancelled, or did not
/// complete before being saved.
fn download_failed_error(download_id: DownloadId, reason: String) -> CallError {
    CallError::new(
        &DOWNLOAD_FAILED,
        format!("The Download `{}` failed ({reason}).", download_id.0),
        &DownloadFailedDetails {
            download_id,
            reason,
        },
    )
}

pub(super) async fn run_downloads(
    params: RunDownloadsParams,
    context: CallContext,
) -> Result<RunDownloadsResult, CallError> {
    context.check_authority()?;
    let limit = match params.limit {
        None => DOWNLOADS_PAGE_DEFAULT,
        Some(0) => {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                "`limit` must be at least 1",
            ));
        }
        Some(n) if n > DOWNLOADS_PAGE_MAX => {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("`limit` must be at most {DOWNLOADS_PAGE_MAX}, got {n}"),
            ));
        }
        Some(n) => n,
    };
    let after = params.after.unwrap_or(0);
    let upper_bound = params.upper_bound;
    let failed = |error: RunError| run_error(error, &context);
    let mut reader = context
        .runs()
        .reader(params.run_id.clone())
        .await
        .map_err(failed)?;
    let (exists, page) = reader
        .read(move |connection| {
            let count: i64 = connection
                .prepare_cached("SELECT count(*) FROM run")?
                .query_row([], |row| row.get(0))?;
            if count == 0 {
                return Ok((false, None));
            }
            let page = run_files::list_downloads(connection, after, upper_bound, limit)?;
            Ok((true, Some(page)))
        })
        .await
        .map_err(failed)?;
    if !exists {
        return Err(run_error(RunError::NotFound(params.run_id), &context));
    }
    let page = page.expect("invariant: run row exists");
    context.check_authority()?;
    let run_id = &params.run_id;
    let downloads = page
        .downloads
        .into_iter()
        .map(|row| DownloadSummary {
            download_id: DownloadId::of(run_id, row.position),
            position: row.position,
            page_id: row.page_id,
            url: row.url,
            suggested_filename: row.suggested_filename,
            state: row.state,
            size: row.size,
            sha256: row.sha256,
            failure: row.failure_reason,
        })
        .collect();
    Ok(RunDownloadsResult {
        downloads,
        next: page.next,
        upper_bound: page.upper_bound,
        has_more: page.has_more,
    })
}

pub(super) async fn save_as(
    params: DownloadSaveAsParams,
    context: CallContext,
) -> Result<DownloadSaved, CallError> {
    context.check_authority()?;
    let download_id = params.download_id;
    let Some((run_id, position)) = download_id.split() else {
        return Err(no_download(&download_id));
    };
    let (size, sha256) =
        resolve_download_artifact(&context, &run_id, &download_id, position).await?;
    let failed = |error: RunError| run_error(error, &context);
    let folder = context.runs().folder(run_id).await.map_err(failed)?;
    let source = run_files::file(&folder, &sha256).ok_or_else(|| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("the Run's state names the file `{sha256}`"),
        )
    })?;
    let written = save_kept_verified(&context, &folder, source, size, &sha256, params.path).await?;
    Ok(DownloadSaved {
        size,
        sha256,
        written,
    })
}

async fn resolve_download_artifact(
    context: &CallContext,
    run_id: &goodfetch_protocol::run::RunId,
    download_id: &DownloadId,
    position: u64,
) -> Result<(u64, String), CallError> {
    let failed = |error: RunError| run_error(error, context);
    let mut reader = context
        .runs()
        .reader(run_id.clone())
        .await
        .map_err(failed)?;
    let Some(mut row) = reader
        .read(move |connection| run_files::find_download(connection, position))
        .await
        .map_err(failed)?
    else {
        return Err(no_download(download_id));
    };
    if row.state == DownloadState::Active {
        let Ok(live) = context.runs().live(run_id.clone()).await else {
            return Err(download_failed_error(
                download_id.clone(),
                "the download did not complete before the Run stopped".to_owned(),
            ));
        };
        tokio::select! {
            biased;
            () = context.cancelled() => {
                return Err(save_error(SaveError::Cancelled, "", Path::new("")));
            }
            _ = live.files.wait_download(position) => {}
        }
        context.check_authority()?;
        row = reader
            .read(move |connection| run_files::find_download(connection, position))
            .await
            .map_err(failed)?
            .ok_or_else(|| no_download(download_id))?;
    }
    match row.state {
        DownloadState::Complete => match (row.size, row.sha256) {
            (Some(size), Some(sha256)) => Ok((size, sha256)),
            _ => Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!(
                    "completed Download `{}` is missing size or sha256 metadata",
                    download_id.0
                ),
            )),
        },
        DownloadState::Failed => {
            let reason = row
                .failure_reason
                .unwrap_or_else(|| "the browser download failed".to_owned());
            if row.failure_code.as_deref() == Some(FILE_WRITE_FAILED.name) {
                let folder = context
                    .runs()
                    .folder(run_id.clone())
                    .await
                    .map_err(failed)?;
                let io_reason = row.failure_io_reason.as_deref().unwrap_or("other");
                return Err(CallError::new(
                    &FILE_WRITE_FAILED,
                    format!(
                        "The kept file could not be stored where the engine keeps it ({reason}); check the storage where the engine keeps its Runs, or ask the Daemon's operator, then call `saveAs` again."
                    ),
                    &FileWriteFailedDetails::before_replacement(
                        io_reason,
                        row.failure_os_code,
                        Some(folder.display().to_string()),
                        WriteSide::Engine,
                    ),
                ));
            }
            Err(download_failed_error(download_id.clone(), reason))
        }
        DownloadState::Cancelled => {
            let reason = row
                .failure_reason
                .unwrap_or_else(|| "the download was cancelled".to_owned());
            Err(download_failed_error(download_id.clone(), reason))
        }
        DownloadState::Active => Err(download_failed_error(
            download_id.clone(),
            "the download did not complete".to_owned(),
        )),
    }
}

async fn save_kept_verified(
    context: &CallContext,
    folder: &Path,
    source: PathBuf,
    expected_size: u64,
    expected_sha256: &str,
    path: Option<String>,
) -> Result<bool, CallError> {
    match path {
        Some(path) if context.daemon().is_none() => {
            written_verified(
                context,
                folder,
                source,
                expected_size,
                expected_sha256.to_owned(),
                path,
            )
            .await?;
            Ok(true)
        }
        _ => {
            send_kept_inner(
                context,
                folder,
                &source,
                Some((expected_size, expected_sha256)),
            )
            .await?;
            Ok(false)
        }
    }
}

/// Writes the kept file `source` of the Run folder `folder` at the
/// program's `path`, verifying `(expected_size, expected_sha256)` in a single
/// pass before replacing the destination.
async fn written_verified(
    context: &CallContext,
    folder: &Path,
    source: PathBuf,
    expected_size: u64,
    expected_sha256: String,
    path: String,
) -> Result<(), CallError> {
    context.check_authority()?;
    let owner = Arc::clone(context.engine().owner());
    let token = context.child_cancellation();
    let target = PathBuf::from(&path);
    owner
        .blocking(move || {
            run_files::save_verified(&source, &target, expected_size, &expected_sha256, &|| {
                token.is_cancelled()
            })
        })
        .await
        .map_err(|error| save_error(error, &path, folder))?;
    context.check_authority()
}
