//! Replicating Browser host downloads back into the driving Run's own
//! `run_downloads` ledger and content-addressed kept files (ADRs 0022, 0085
//! and 0116; #3288).

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use goodfetch_engine::{CallError, wire};
use goodfetch_protocol::checkpoint::{FILE_WRITE_FAILED, FileWriteFailedDetails, WriteSide};
use goodfetch_protocol::download::{DOWNLOAD_FAILED, DOWNLOAD_SAVE_AS, DownloadId, DownloadSaved};
use goodfetch_protocol::events::{CREDIT, CreditParams};
use goodfetch_protocol::jsonrpc::{ErrorObject, ProtocolFailure, RequestId};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::sync::Ordering;

use super::calls::{
    ActiveTransport, CancelOnDrop, LinkCalls, Outbound, ReplyReceiver, TransportGeneration,
    decode_reply,
};
use super::remote_sessions::{RemoteDownloadKey, RemoteDownloadSlot};
use super::{
    BrowserHostLink, CANCEL_SETTLE_TIMEOUT, RemoteSessions, cancelled_by_client, unreachable_error,
};

const INITIAL_CREDITS: u32 = 16;

type DownloadReplyOutcome = Result<
    Result<Result<goodfetch_engine::framing::Received, ErrorObject>, oneshot::error::RecvError>,
    CallError,
>;

struct ChunkStagingFile {
    file: std::fs::File,
    hasher: Sha256,
    size: u64,
}

struct FinalizedStaging {
    size: u64,
    sha256: String,
}

struct EnqueuedChunkStream {
    id: RequestId,
    outgoing: mpsc::Sender<Outbound>,
    transport_shutdown: CancellationToken,
    reply_rx: ReplyReceiver,
    chunk_rx: mpsc::Receiver<Vec<u8>>,
    cancel_on_drop: CancelOnDrop,
}

struct DownloadStreamOutcome {
    reply_outcome: DownloadReplyOutcome,
    writer_state: Option<ChunkStagingFile>,
    write_error: Option<std::io::Error>,
}

struct PendingDownloadGuardState {
    remote: Arc<RemoteSessions>,
    key: RemoteDownloadKey,
    tx: watch::Sender<RemoteDownloadSlot>,
}

/// Removes an unsettled `Pending` slot from `RemoteState` and notifies waiters
/// with `RemoteDownloadSlot::Failed` if `begin_download` errors, is aborted,
/// or unwinds (ADR 0148: uses `lock_on_drop()`, never `.lock()`).
struct PendingDownloadGuard {
    state: Option<PendingDownloadGuardState>,
}

impl PendingDownloadGuard {
    fn arm(
        remote: Arc<RemoteSessions>,
        key: RemoteDownloadKey,
        tx: watch::Sender<RemoteDownloadSlot>,
    ) -> Self {
        Self {
            state: Some(PendingDownloadGuardState { remote, key, tx }),
        }
    }

    fn disarm(&mut self) -> Option<PendingDownloadGuardState> {
        self.state.take()
    }
}

impl Drop for PendingDownloadGuard {
    fn drop(&mut self) {
        let Some(PendingDownloadGuardState { remote, key, tx }) = self.state.take() else {
            return;
        };
        if let Some(mut state) = remote.state.lock_on_drop() {
            state.remove_pending_remote_download(&key);
        }
        tx.send_replace(RemoteDownloadSlot::Failed);
    }
}

struct DownloadReplicationJob {
    remote: Arc<RemoteSessions>,
    link: Arc<BrowserHostLink>,
    key: RemoteDownloadKey,
    tx: watch::Sender<RemoteDownloadSlot>,
    remote_download_id: String,
    generation: TransportGeneration,
    local_page_id: Option<String>,
    url: String,
    suggested_filename: String,
    cancel: CancellationToken,
}

impl RemoteSessions {
    /// Replicates a remote `page.download` event into the driving Run's own
    /// `run_downloads` ledger and rewrites `data["page_id"]` and
    /// `data["download_id"]` to the driving Run's local IDs before forwarding.
    ///
    /// # Cancel safety
    ///
    /// Starting replication is synchronous and runs in one unified task on
    /// `link.download_tasks`; dropping this future only stops waiting on the
    /// `watch::Receiver` and never leaves `remote_downloads` stuck `Pending`.
    pub(super) async fn translate_download_event(
        self: &Arc<Self>,
        link: &Arc<BrowserHostLink>,
        generation: TransportGeneration,
        data: &mut Value,
    ) {
        let Some(obj) = data.as_object() else {
            return;
        };
        let Some(remote_download_id) = obj
            .get("download_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return;
        };
        let remote_page_id = obj
            .get("page_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let url = obj
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let suggested_filename = obj
            .get("suggested_filename")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let local_id = match self.start_download_replication(
            link,
            generation,
            remote_download_id,
            remote_page_id.as_deref(),
            url,
            suggested_filename,
        ) {
            Some(mut rx) => rx
                .wait_for(|slot| !matches!(slot, RemoteDownloadSlot::Pending))
                .await
                .ok()
                .and_then(|guard| match &*guard {
                    RemoteDownloadSlot::Registered(id) => Some(id.clone()),
                    RemoteDownloadSlot::Pending | RemoteDownloadSlot::Failed => None,
                }),
            None => None,
        };
        if let Some(obj) = data.as_object_mut() {
            if let Some(remote_pid) = remote_page_id {
                let mapped_page = self.lock_state().intern_page(link, &remote_pid);
                obj.insert("page_id".to_owned(), Value::String(mapped_page.0));
            }
            if let Some(local_id) = local_id {
                obj.insert("download_id".to_owned(), Value::String(local_id.0));
            }
        }
    }

    /// Synchronously ensures a Download started on `link` for `generation` is
    /// registered once in the driving Run's `run_downloads` ledger and driven
    /// by one unified task on `link.download_tasks` (so `finish_and_close`'s
    /// `drain_download_replications` sees it immediately and cancelling event
    /// forwarding never poisons `remote_downloads`; #3288).
    pub(super) fn start_download_replication(
        self: &Arc<Self>,
        link: &Arc<BrowserHostLink>,
        generation: TransportGeneration,
        remote_download_id: String,
        remote_page_id: Option<&str>,
        url: String,
        suggested_filename: String,
    ) -> Option<watch::Receiver<RemoteDownloadSlot>> {
        let key: RemoteDownloadKey = (link.link_id, remote_download_id.clone(), generation);
        let mut state = self.lock_state();
        if let Some(rx) = state.remote_downloads.get(&key) {
            return Some(rx.clone());
        }
        // Strict lock order: `remote.state -> link.calls` (never reverse).
        // Holding `link.calls` across the readiness check and task spawn
        // serializes against `BrowserHostLink::shutdown()`'s transport detach
        // before `download_tasks.stop().await`. Omit `tracker.is_closed()` so
        // teardown-window downloads during `finish_and_close` still drain.
        let calls = link.calls.lock();
        if link.shutdown.is_cancelled()
            || link.tracker.is_offline()
            || !calls.is_generation_ready(generation)
        {
            return None;
        }
        if !state.make_room_for_remote_download(link.link_id) {
            tracing::warn!(
                run_id = %link.run_id,
                link_id = link.link_id,
                "remote download table reached capacity with all entries still pending; refusing new download replication"
            );
            return None;
        }
        let local_page_id = remote_page_id.map(|pid| state.intern_page(link, pid).0);
        let (tx, rx) = watch::channel(RemoteDownloadSlot::Pending);
        state.remote_downloads.insert(key.clone(), rx.clone());
        state
            .remote_downloads_order
            .entry(link.link_id)
            .or_default()
            .push_back((remote_download_id.clone(), generation));

        let cancel = link.download_tasks.child_token();
        link.download_tasks
            .spawn(run_download_replication(DownloadReplicationJob {
                remote: Arc::clone(self),
                link: Arc::clone(link),
                key,
                tx,
                remote_download_id,
                generation,
                local_page_id,
                url,
                suggested_filename,
                cancel,
            }));
        drop(calls);
        Some(rx)
    }
}

async fn run_download_replication(job: DownloadReplicationJob) {
    let DownloadReplicationJob {
        remote,
        link,
        key,
        tx,
        remote_download_id,
        generation,
        local_page_id,
        url,
        suggested_filename,
        cancel,
    } = job;
    let mut pending_guard = PendingDownloadGuard::arm(remote, key, tx);
    let position = match link
        .run_files
        .begin_download(local_page_id, url, suggested_filename)
        .await
    {
        Ok(position) => position,
        Err(error) => {
            tracing::warn!(
                run_id = %link.run_id,
                %error,
                "could not register Browser host download in driving Run state"
            );
            return;
        }
    };
    let local_id = DownloadId::of(&link.run_id, position);
    if let Some(PendingDownloadGuardState { remote, key, tx }) = pending_guard.disarm() {
        {
            let mut state = remote.lock_state();
            if state.remote_downloads.contains_key(&key) {
                state.remote_download_ids.insert(key, local_id.clone());
            }
        }
        tx.send_replace(RemoteDownloadSlot::Registered(local_id));
    }
    replicate_download_task(link, generation, remote_download_id, position, cancel).await;
}

async fn replicate_download_task(
    link: Arc<BrowserHostLink>,
    generation: TransportGeneration,
    remote_download_id: String,
    position: u64,
    cancel: CancellationToken,
) {
    let staging_dir = link.run_files.downloads_staging_dir();
    let staging_name = format!("bh-{}-{position}", link.link_id);
    match link
        .stream_download_chunks(
            generation,
            &remote_download_id,
            &staging_dir,
            &staging_name,
            cancel,
        )
        .await
    {
        Ok((staged_path, _saved)) => {
            if let Err(error) = link
                .run_files
                .complete_download_from_path(position, staged_path)
                .await
            {
                tracing::warn!(
                    run_id = %link.run_id,
                    position,
                    %error,
                    "could not retain replicated Browser host download in driving Run"
                );
            }
        }
        Err(error) => {
            let code = error.code();
            let details = error.details();
            if code == FILE_WRITE_FAILED.name {
                let io_reason = details
                    .and_then(|d| d.get("reason"))
                    .and_then(Value::as_str);
                let os_code = details
                    .and_then(|d| d.get("os_code"))
                    .and_then(Value::as_str);
                let _ = link
                    .run_files
                    .fail_download_with_io(
                        position,
                        FILE_WRITE_FAILED.name,
                        error.message().to_owned(),
                        io_reason,
                        os_code,
                    )
                    .await;
            } else {
                let reason = details
                    .and_then(|d| d.get("reason"))
                    .and_then(Value::as_str)
                    .map_or_else(|| error.message().to_owned(), str::to_owned);
                let _ = link
                    .run_files
                    .fail_download(position, DOWNLOAD_FAILED.name, reason)
                    .await;
            }
        }
    }
}

impl BrowserHostLink {
    /// Waits briefly for active Browser-host download replication tasks to
    /// finish copying completed files before `run.finish` wipes the Browser
    /// host's ephemeral profile.
    pub(super) async fn drain_download_replications(&self) {
        let deadline = self.clock.sleep(CANCEL_SETTLE_TIMEOUT);
        tokio::pin!(deadline);
        tokio::select! {
            biased;
            () = self.run_identity.owner().cancelled() => {}
            () = self.shutdown.cancelled() => {}
            () = &mut deadline => {}
            () = self.download_tasks.wait() => {}
        }
    }

    fn ready_transport_for_generation<'a>(
        &self,
        calls: &'a LinkCalls,
        generation: TransportGeneration,
    ) -> Option<&'a ActiveTransport> {
        // Intentionally omit `!self.tracker.is_closed()`: `finish_and_close`
        // calls `tracker.close().await` before `drain_download_replications()`.
        if self.shutdown.is_cancelled() || self.tracker.is_offline() {
            return None;
        }
        calls
            .transport
            .as_ref()
            .filter(|active| active.ready && active.generation == generation)
    }

    async fn enqueue_download_stream(
        self: &Arc<Self>,
        generation: TransportGeneration,
        remote_download_id: &str,
        cancel: &CancellationToken,
    ) -> Result<EnqueuedChunkStream, CallError> {
        let params = json!({ "download_id": remote_download_id });
        if let Some(negotiated) = self.negotiated.get() {
            negotiated.check_call(DOWNLOAD_SAVE_AS.name, &params)?;
        }
        if cancel.is_cancelled() {
            return Err(cancelled_by_client());
        }
        let id = RequestId::Number(self.next_id.fetch_add(1, Ordering::Relaxed).cast_signed());
        let bytes = wire::request_line(&id, DOWNLOAD_SAVE_AS.name, &params).map_err(|error| {
            CallError::protocol(ProtocolFailure::InternalError, error.to_string())
        })?;
        let (outgoing, transport_shutdown) = {
            let calls = self.calls.lock();
            let Some(active) = self.ready_transport_for_generation(&calls, generation) else {
                return Err(unreachable_error(
                    "the Browser host connection is not ready to replicate the download",
                ));
            };
            (active.outgoing.clone(), active.transport_shutdown.clone())
        };
        let permit = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => {
                return Err(unreachable_error(
                    "the Browser host link closed before replicating the download",
                ));
            }
            () = cancel.cancelled() => {
                return Err(cancelled_by_client());
            }
            () = transport_shutdown.cancelled() => {
                return Err(unreachable_error(
                    "the Browser host connection closed before replicating the download",
                ));
            }
            permit = outgoing.reserve() => permit.map_err(|_| {
                unreachable_error(
                    "the Browser host connection closed before replicating the download",
                )
            })?,
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        let (chunk_tx, chunk_rx) = mpsc::channel::<Vec<u8>>(32);
        {
            let mut calls = self.calls.lock();
            if cancel.is_cancelled() {
                return Err(cancelled_by_client());
            }
            if self
                .ready_transport_for_generation(&calls, generation)
                .is_none()
            {
                return Err(unreachable_error(
                    "the Browser host connection closed before replicating the download",
                ));
            }
            calls.insert_call(id.clone(), generation, reply_tx, None, None);
            calls.chunks.insert(id.clone(), (generation, chunk_tx));
            permit.send(Outbound::Request {
                id: id.clone(),
                bytes,
            });
        }
        let cancel_on_drop = CancelOnDrop::arm(Arc::clone(self), id.clone(), outgoing.clone());
        Ok(EnqueuedChunkStream {
            id,
            outgoing,
            transport_shutdown,
            reply_rx,
            chunk_rx,
            cancel_on_drop,
        })
    }

    async fn cancel_download_stream(
        &self,
        id: &RequestId,
        reply_rx: &mut ReplyReceiver,
        chunk_rx: &mut mpsc::Receiver<Vec<u8>>,
        outgoing: &mpsc::Sender<Outbound>,
    ) {
        self.calls.lock().chunks.remove(id);
        chunk_rx.close();
        let _ = self.settle_cancelled_call(id, reply_rx, outgoing).await;
    }

    async fn drain_buffered_download_chunks(
        &self,
        chunk_rx: &mut mpsc::Receiver<Vec<u8>>,
        staging_dir: &Path,
        staged_path: &Path,
        writer_state: &mut Option<ChunkStagingFile>,
        reply_outcome: &mut DownloadReplyOutcome,
    ) -> Option<std::io::Error> {
        while let Ok(chunk) = chunk_rx.try_recv() {
            if self.shutdown.is_cancelled() {
                *reply_outcome = Err(unreachable_error(
                    "the Browser host link closed while replicating the download",
                ));
                return None;
            }
            match self
                .append_staged_chunk(writer_state.take(), staging_dir, staged_path, chunk)
                .await
            {
                Ok(state) => *writer_state = Some(state),
                Err(err) => return Some(err),
            }
        }
        None
    }

    async fn drive_download_stream(
        &self,
        stream: &mut EnqueuedChunkStream,
        staging_dir: &Path,
        staged_path: &Path,
        cancel: CancellationToken,
    ) -> DownloadStreamOutcome {
        let EnqueuedChunkStream {
            id,
            outgoing,
            transport_shutdown,
            reply_rx,
            chunk_rx,
            cancel_on_drop,
        } = stream;
        let mut writer_state: Option<ChunkStagingFile> = None;
        let mut chunks_open = true;
        let mut credit_open = true;
        let mut pending_credits: u32 = INITIAL_CREDITS;

        let mut reply_outcome = loop {
            tokio::select! {
                biased;
                () = self.shutdown.cancelled() => {
                    break Err(unreachable_error(
                        "the Browser host link closed while replicating the download",
                    ));
                }
                reply = &mut *reply_rx => {
                    break Ok(reply);
                }
                () = cancel.cancelled() => {
                    self.cancel_download_stream(id, reply_rx, chunk_rx, outgoing).await;
                    break Err(cancelled_by_client());
                }
                () = transport_shutdown.cancelled() => {
                    break Err(unreachable_error(
                        "the Browser host connection closed while replicating the download",
                    ));
                }
                maybe_chunk = chunk_rx.recv(), if chunks_open => {
                    let Some(chunk) = maybe_chunk else {
                        chunks_open = false;
                        continue;
                    };
                    match self
                        .append_staged_chunk(writer_state.take(), staging_dir, staged_path, chunk)
                        .await
                    {
                        Ok(state) => {
                            writer_state = Some(state);
                            pending_credits = pending_credits.saturating_add(1);
                        }
                        Err(err) => {
                            self.cancel_download_stream(id, reply_rx, chunk_rx, outgoing).await;
                            break Err(self.staging_io_error(
                                "stage replicated download from Browser host",
                                &err,
                            ));
                        }
                    }
                }
                permit = outgoing.reserve(), if credit_open && pending_credits > 0 => {
                    match permit {
                        Ok(permit) => {
                            let credits = std::mem::take(&mut pending_credits);
                            let msg = wire::notification_line(
                                CREDIT,
                                &CreditParams {
                                    id: id.clone(),
                                    credits,
                                },
                            );
                            permit.send(Outbound::Bytes(msg));
                        }
                        Err(_) => {
                            credit_open = false;
                        }
                    }
                }
            }
        };

        self.calls.lock().remove_call(id);
        chunk_rx.close();
        cancel_on_drop.disarm();

        let write_error = if matches!(&reply_outcome, Ok(Ok(Ok(_)))) {
            self.drain_buffered_download_chunks(
                chunk_rx,
                staging_dir,
                staged_path,
                &mut writer_state,
                &mut reply_outcome,
            )
            .await
        } else {
            None
        };
        DownloadStreamOutcome {
            reply_outcome,
            writer_state,
            write_error,
        }
    }

    /// Streams `remote_download_id`'s bytes from the Browser host via
    /// `download.save_as` (`$/chunk` + `$/credit`) into a staging file inside
    /// `staging_dir` without buffering the file in RAM, verifying total size
    /// and SHA-256 against the Browser host's `DownloadSaved` answer.
    pub(super) async fn stream_download_chunks(
        self: &Arc<Self>,
        generation: TransportGeneration,
        remote_download_id: &str,
        staging_dir: &Path,
        staging_name: &str,
        cancel: CancellationToken,
    ) -> Result<(PathBuf, DownloadSaved), CallError> {
        let mut stream = self
            .enqueue_download_stream(generation, remote_download_id, &cancel)
            .await?;
        let staged_path = staging_dir.join(staging_name);
        let DownloadStreamOutcome {
            reply_outcome,
            writer_state,
            write_error,
        } = self
            .drive_download_stream(&mut stream, staging_dir, &staged_path, cancel)
            .await;

        let answer = match reply_outcome {
            Ok(reply) => {
                let remote = self.remote.upgrade();
                decode_reply(
                    reply,
                    &tracing::Span::none(),
                    false,
                    self.link_id,
                    remote.as_deref(),
                    || "the Browser host closed the connection while replicating the download",
                )
            }
            Err(error) => Err(error),
        };
        let saved_value = match answer {
            Ok(val) => val,
            Err(error) => {
                drop(writer_state);
                self.remove_replicated_staging(staged_path).await;
                return Err(error);
            }
        };
        if let Some(err) = write_error {
            drop(writer_state);
            self.remove_replicated_staging(staged_path).await;
            return Err(self.staging_io_error("stage replicated download from Browser host", &err));
        }
        let saved: DownloadSaved = match serde_json::from_value(saved_value) {
            Ok(saved) => saved,
            Err(error) => {
                drop(writer_state);
                self.remove_replicated_staging(staged_path).await;
                return Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("unreadable `download.save_as` reply from Browser host: {error}"),
                ));
            }
        };
        let finalized = match self
            .finalize_staged_file(writer_state, staging_dir, &staged_path)
            .await
        {
            Ok(stats) => stats,
            Err(err) => {
                self.remove_replicated_staging(staged_path).await;
                return Err(
                    self.staging_io_error("finalize replicated download staging file", &err)
                );
            }
        };
        if finalized.size != saved.size || finalized.sha256 != saved.sha256 {
            self.remove_replicated_staging(staged_path).await;
            return Err(CallError::new(
                &FILE_WRITE_FAILED,
                format!(
                    "replicated download integrity mismatch from Browser host: received {} bytes (expected {}) with SHA-256 `{}` (expected `{}`)",
                    finalized.size, saved.size, finalized.sha256, saved.sha256
                ),
                &FileWriteFailedDetails::before_replacement(
                    "other",
                    None,
                    Some(self.run_identity.folder().display().to_string()),
                    WriteSide::Engine,
                ),
            ));
        }
        Ok((staged_path, saved))
    }

    fn staging_io_error(&self, doing: &str, err: &std::io::Error) -> CallError {
        let (io_reason, os_code) = goodfetch_engine::run_files::io_error_fields(err);
        CallError::new(
            &FILE_WRITE_FAILED,
            format!("could not {doing}: {err}"),
            &FileWriteFailedDetails::before_replacement(
                io_reason,
                os_code.map(str::to_owned),
                Some(self.run_identity.folder().display().to_string()),
                WriteSide::Engine,
            ),
        )
    }

    async fn append_staged_chunk(
        &self,
        existing: Option<ChunkStagingFile>,
        staging_dir: &Path,
        staged_path: &Path,
        chunk: Vec<u8>,
    ) -> std::io::Result<ChunkStagingFile> {
        let dir = staging_dir.to_owned();
        let path = staged_path.to_owned();
        self.download_tasks
            .blocking(move || {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "stages replicated Browser host download chunks under the link's blocking policy"
                )]
                let mut state = if let Some(state) = existing {
                    state
                } else {
                    std::fs::create_dir_all(&dir)?;
                    let file = std::fs::File::create(&path)?;
                    ChunkStagingFile {
                        file,
                        hasher: Sha256::new(),
                        size: 0,
                    }
                };
                state.file.write_all(&chunk)?;
                state.hasher.update(&chunk);
                state.size = state
                    .size
                    .saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
                Ok(state)
            })
            .await
    }

    async fn finalize_staged_file(
        &self,
        existing: Option<ChunkStagingFile>,
        staging_dir: &Path,
        staged_path: &Path,
    ) -> std::io::Result<FinalizedStaging> {
        let dir = staging_dir.to_owned();
        let path = staged_path.to_owned();
        self.download_tasks
            .blocking(move || {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "syncs replicated Browser host download staging file under the link's blocking policy"
                )]
                let state = if let Some(state) = existing {
                    state
                } else {
                    std::fs::create_dir_all(&dir)?;
                    let file = std::fs::File::create(&path)?;
                    ChunkStagingFile {
                        file,
                        hasher: Sha256::new(),
                        size: 0,
                    }
                };
                state.file.sync_all()?;
                let sha256 = data_encoding::HEXLOWER.encode(&state.hasher.finalize());
                Ok(FinalizedStaging {
                    size: state.size,
                    sha256,
                })
            })
            .await
    }

    async fn remove_replicated_staging(&self, staged_path: PathBuf) {
        self.download_tasks
            .blocking(move || {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "removes failed replicated Browser host staging file under the link's blocking policy"
                )]
                let _ = std::fs::remove_file(staged_path);
            })
            .await;
    }
}
