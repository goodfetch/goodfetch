//! Handlers for Run trace copies, Timeline paging, and step artifact streaming
//! (`run.trace`, `trace.save_as`, `trace.stream`, `run.timeline`,
//! `trace.step_artifact`), enforcing capture-time masking proof on every output
//! (ADRs 0031 and 0092, issue #1044).

use std::path::{Path, PathBuf};

use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::{RunId, RunParams};
use goodfetch_protocol::run_trace::{
    RunTimelineParams, RunTimelineResult, RunTraceResult, TRACE_MASKING_UNPROVEN,
    TraceMaskingUnprovenDetails, TraceSaveAsParams, TraceSaved, TraceStepArtifact,
    TraceStepArtifactParams, TraceStreamParams, TraceStreamed,
};
use rusqlite::OptionalExtension as _;

use crate::call_error::CallError;
use crate::composition::CallContext;
use crate::run::run_error;
use crate::run_files::{self, KeepError, SaveError};
use crate::runs::{RunError, TraceCopyError};

use super::{keep_error, kept_size, save_error, save_kept, send_kept};

/// A trace copy path not kept for the named Run.
fn no_trace_copy(run_id: &RunId, location: &str) -> CallError {
    CallError::protocol(
        ProtocolFailure::InvalidParams,
        format!(
            "the Run `{run_id}` keeps no trace copy at `{location}`: give the `location` that `run.trace` answered"
        ),
    )
}

/// A verified trace copy file in its Run's folder.
struct KeptTrace {
    folder: PathBuf,
    file: PathBuf,
    size: u64,
    digest: String,
}

/// `trace_masking_unproven` when capture-time masking cannot be proven for
/// the required output scope (ADR 0031, ADR 0092).
fn trace_masking_unproven(run_id: &RunId, reason: String) -> CallError {
    CallError::new(
        &TRACE_MASKING_UNPROVEN,
        format!(
            "The Run `{run_id}` trace output was refused because capture-time masking could not be proven: {reason}"
        ),
        &TraceMaskingUnprovenDetails {
            run_id: run_id.clone(),
            reason,
        },
    )
}

fn trace_read_error(
    run_id: &RunId,
    folder: &Path,
    error: crate::run_trace::TraceReadError,
    action: &str,
) -> CallError {
    match error {
        crate::run_trace::TraceReadError::MaskingUnproven(reason) => {
            trace_masking_unproven(run_id, reason)
        }
        crate::run_trace::TraceReadError::Io(io_err) => {
            keep_error(run_id, folder, KeepError::io(&io_err, action))
        }
    }
}

async fn kept_trace(
    run_id: &RunId,
    location: &str,
    context: &CallContext,
) -> Result<KeptTrace, CallError> {
    context.check_authority()?;
    let failed = |error: RunError| run_error(error, context);
    // Verify capture-time masking scope proof before releasing any stored trace copy.
    let scope = if let Ok(live) = context.runs().live(run_id.clone()).await {
        live.trace.proven_scope()
    } else {
        let mut reader = context
            .runs()
            .reader(run_id.clone())
            .await
            .map_err(failed)?;
        reader
            .read(crate::run_trace::index::read_verified_scope)
            .await
            .map_err(failed)?
    };
    if scope.is_none() {
        return Err(trace_masking_unproven(
            run_id,
            "run lacks persisted capture-time masking scope proof".to_owned(),
        ));
    }
    let folder = context
        .runs()
        .folder(run_id.clone())
        .await
        .map_err(failed)?;
    let given = Path::new(location);
    let digest = given
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| no_trace_copy(run_id, location))?;
    let file = run_files::trace_copy_file(&folder, digest)
        .ok_or_else(|| no_trace_copy(run_id, location))?;
    if given != file {
        return Err(no_trace_copy(run_id, location));
    }
    let size = kept_size(context, &file)
        .await
        .map_err(|_| no_trace_copy(run_id, location))?;
    // Re-verify capture-time masking proof on both the Run's trace files and
    // the kept trace archive itself before releasing any bytes (B5).
    let verify_folder = folder.clone();
    let verify_file = file.clone();
    let verify_digest = digest.to_owned();
    context
        .engine()
        .owner()
        .blocking(move || {
            crate::run_trace::verify_trace_files_masking(&verify_folder, scope, false)?;
            crate::run_trace::verify_trace_archive_masking(&verify_file, &verify_digest, scope)
        })
        .await
        .map_err(|error| {
            trace_read_error(
                run_id,
                &folder,
                error,
                "verify capture-time masking on the kept Run trace copy",
            )
        })?;
    Ok(KeptTrace {
        folder,
        file,
        size,
        digest: digest.to_owned(),
    })
}

pub(super) async fn run_trace(
    params: RunParams,
    context: CallContext,
) -> Result<RunTraceResult, CallError> {
    context.check_authority()?;
    let failed = |error: RunError| run_error(error, &context);
    let folder = context
        .runs()
        .folder(params.run_id.clone())
        .await
        .map_err(failed)?;
    let trace = context
        .runs()
        .keep_trace_copy(params.run_id.clone())
        .await
        .map_err(|error| match error {
            TraceCopyError::Keep(err) => keep_error(&params.run_id, &folder, err),
            TraceCopyError::MaskingUnproven(reason) => {
                trace_masking_unproven(&params.run_id, reason)
            }
        })?;
    Ok(RunTraceResult { trace })
}

pub(super) async fn trace_save_as(
    params: TraceSaveAsParams,
    context: CallContext,
) -> Result<TraceSaved, CallError> {
    let kept = kept_trace(&params.run_id, &params.location, &context).await?;
    let written = save_kept(&context, &kept.folder, kept.file, params.path).await?;
    Ok(TraceSaved {
        size: kept.size,
        digest: kept.digest,
        written,
    })
}

pub(super) async fn trace_stream(
    params: TraceStreamParams,
    context: CallContext,
) -> Result<TraceStreamed, CallError> {
    let kept = kept_trace(&params.run_id, &params.location, &context).await?;
    send_kept(&context, &kept.folder, &kept.file).await?;
    Ok(TraceStreamed {
        size: kept.size,
        digest: kept.digest,
    })
}

pub(super) async fn run_timeline(
    params: RunTimelineParams,
    context: CallContext,
) -> Result<RunTimelineResult, CallError> {
    context.check_authority()?;
    let failed = |error: RunError| run_error(error, &context);
    let (live_segments, live_no_trace, live_scope, live_ended, live_folder) =
        if let Ok(live) = context.runs().live(params.run_id.clone()).await {
            let segments = live
                .trace
                .flush_segments_snapshot()
                .await
                .unwrap_or_default();
            (
                segments,
                live.trace.no_trace_mark(),
                Some(live.trace.proven_scope()),
                false,
                Some(live.identity.folder().to_owned()),
            )
        } else {
            (Vec::new(), None, None, true, None)
        };
    let mut reader = context
        .runs()
        .reader(params.run_id.clone())
        .await
        .map_err(failed)?;
    let (exists, lifecycle_ended, mut indexed, meta, persisted_scope) = reader
        .read(|connection| {
            let lifecycle: Option<String> = connection
                .prepare_cached("SELECT lifecycle FROM run")?
                .query_row([], |row| row.get(0))
                .optional()?;
            let exists = lifecycle.is_some();
            let lifecycle_ended = lifecycle
                .as_deref()
                .is_some_and(|l| l != goodfetch_protocol::run::Lifecycle::Running.as_str());
            let segments = crate::run_trace::index::read_segments(connection)?;
            let meta = crate::run_trace::index::read_meta(connection)?;
            let persisted_scope =
                crate::run_trace::index::verified_persisted_scope(connection, meta.as_ref())?;
            Ok((exists, lifecycle_ended, segments, meta, persisted_scope))
        })
        .await
        .map_err(failed)?;
    if !exists {
        return Err(run_error(RunError::NotFound(params.run_id), &context));
    }
    let folder = match live_folder {
        Some(folder) => folder,
        None => context
            .runs()
            .folder(params.run_id.clone())
            .await
            .map_err(failed)?,
    };
    indexed.extend(live_segments);
    let no_trace = live_no_trace.or_else(|| meta.and_then(|m| m.no_trace));
    let required_scope = match live_scope {
        Some(scope) => scope,
        None => persisted_scope,
    };
    let run_ended = live_ended && lifecycle_ended;
    let after = params.after;
    let limit = params.limit;
    let kinds = params.kinds;
    let read_folder = folder.clone();
    context
        .engine()
        .owner()
        .blocking(move || {
            crate::run_trace::timeline::read_timeline(crate::run_trace::TimelineRead {
                run_folder: &read_folder,
                indexed_segments: &indexed,
                no_trace,
                required_scope,
                run_ended,
                after,
                limit,
                kinds: kinds.as_deref(),
            })
        })
        .await
        .map_err(|error| {
            trace_read_error(
                &params.run_id,
                &folder,
                error,
                "read the Run trace Timeline",
            )
        })
}

async fn stream_step_artifact(
    context: &CallContext,
    handle_id: &str,
    folder: &Path,
    content_type: String,
    bytes: &[u8],
    digest: String,
) -> Result<TraceStepArtifact, CallError> {
    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let sent = context
        .stream()
        .send_bytes_checked(bytes, || context.check_authority())
        .await?;
    if sent < size {
        let error = if context.is_cancelled() {
            SaveError::Cancelled
        } else {
            SaveError::Source {
                reason: "broken_pipe",
                os_code: None,
                message: format!("the step artifact stream ended after {sent} of {size} bytes"),
            }
        };
        return Err(save_error(error, handle_id, folder));
    }
    context.check_authority()?;
    Ok(TraceStepArtifact {
        content_type,
        size,
        digest,
    })
}

pub(super) async fn trace_step_artifact(
    params: TraceStepArtifactParams,
    context: CallContext,
) -> Result<TraceStepArtifact, CallError> {
    context.check_authority()?;
    let failed = |error: RunError| run_error(error, &context);
    let (live_folder, live_scope) =
        if let Ok(live) = context.runs().live(params.run_id.clone()).await {
            let _ = live.trace.flush_segments_snapshot().await;
            (
                Some(live.identity.folder().to_owned()),
                Some(live.trace.proven_scope()),
            )
        } else {
            (None, None)
        };
    let mut reader = context
        .runs()
        .reader(params.run_id.clone())
        .await
        .map_err(failed)?;
    let (exists, persisted_scope) = reader
        .read(|connection| {
            let count: i64 = connection
                .prepare_cached("SELECT count(*) FROM run")?
                .query_row([], |row| row.get(0))?;
            let exists = count > 0;
            let scope = if exists {
                crate::run_trace::index::read_verified_scope(connection)?
            } else {
                None
            };
            Ok((exists, scope))
        })
        .await
        .map_err(failed)?;
    if !exists {
        return Err(run_error(RunError::NotFound(params.run_id), &context));
    }
    let folder = match live_folder {
        Some(folder) => folder,
        None => context
            .runs()
            .folder(params.run_id.clone())
            .await
            .map_err(failed)?,
    };
    let required_scope = match live_scope {
        Some(scope) => scope,
        None => persisted_scope,
    };
    let read_folder = folder.clone();
    let handle_id = params.handle_id.clone();
    let expected_digest = params.digest.clone();
    let resolved = context
        .engine()
        .owner()
        .blocking(move || {
            crate::run_trace::timeline::read_step_artifact(
                &read_folder,
                &handle_id,
                &expected_digest,
                required_scope,
            )
        })
        .await
        .map_err(|error| {
            trace_read_error(
                &params.run_id,
                &folder,
                error,
                "read the Timeline step artifact",
            )
        })?;
    let Some((content_type, bytes, digest)) = resolved else {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "the Run `{}` has no step artifact `{}` with digest `{}`",
                params.run_id, params.handle_id, params.digest
            ),
        ));
    };
    stream_step_artifact(
        &context,
        &params.handle_id,
        &folder,
        content_type,
        &bytes,
        digest,
    )
    .await
}
