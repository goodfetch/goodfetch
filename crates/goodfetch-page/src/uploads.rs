//! Program file uploads staged into a Run's directory (ADRs 0056, 0067,
//! 0085 and 0116; SA-13; pitfall B23):
//! - `run.upload_file` streams a file's bytes from the Client over the
//!   JSON-RPC connection in `$/upload_chunk` notifications (at most 64 KiB
//!   before Base64 per chunk, under `$/credit` grants) into
//!   `<run_folder>/uploads/stream-<seq>/<name>`, computing SHA-256 on the fly
//!   and placing it atomically once `end: true` arrives.
//! - `resolve_input_files` turns each
//!   [`InputFile`](goodfetch_protocol::page::files::InputFile) (streamed
//!   `upload_id`, in-memory `name` + `content_base64`, or local `path`) into an
//!   absolute path inside `<run_folder>/uploads/...` whose basename matches
//!   `File.name`, ready for CDP `DOM.setFileInputFiles`.
//! - On a shared host (Daemon with accounts, Exposed Daemon, behind Goodfetch
//!   Cloud's gateway, Daemon group member, or Browser host link), for a Client
//!   acting for a model, or for a third-party Recipe Run, a local `path` on
//!   the engine's machine is refused before any filesystem call (ADRs 0056,
//!   0067, 0089, and 0149).

mod batch;
mod fs;
mod stream;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use goodfetch_engine::hostile_input::{PathShape, check_path};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::files::UploadId;
use tokio_util::sync::CancellationToken;

pub(crate) use batch::resolve_input_files;
pub(crate) use stream::stage_streamed;

use crate::sync::Mutex;

/// Folder inside a Run's directory holding staged upload files, removed when
/// the Run ends and when discarded (ADR 0001).
const UPLOADS_DIR: &str = "uploads";

/// Maximum number of staged upload files (streamed or batch-staged) kept per
/// Run (ADR 0040; `STYLE.md`: every collection that grows with load is bounded).
const MAX_STAGED_UPLOADS: usize = 256;

/// Maximum size in bytes of one staged upload file (64 MiB).
const MAX_UPLOAD_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum total staged upload bytes kept across one Run (256 MiB).
const MAX_RUN_STAGED_BYTES: u64 = 256 * 1024 * 1024;

/// Upper bounds for staged uploads in one Run (ADR 0040).
#[derive(Clone, Copy, Debug)]
struct UploadLimits {
    entries: usize,
    file_bytes: u64,
    run_bytes: u64,
}

impl Default for UploadLimits {
    fn default() -> Self {
        Self {
            entries: MAX_STAGED_UPLOADS,
            file_bytes: MAX_UPLOAD_BYTES,
            run_bytes: MAX_RUN_STAGED_BYTES,
        }
    }
}

/// Per-Run registry of files streamed into the Run's directory by
/// `run.upload_file`, plus sequence numbers and byte/entry bounds for staged
/// uploads.
#[derive(Clone)]
pub(crate) struct RunUploads {
    inner: Arc<Mutex<UploadsState>>,
}

#[derive(Default)]
struct UploadsState {
    next_seq: u64,
    /// Staged `run.upload_file` paths inside `<run_folder>/uploads/...`, whose
    /// basenames match the validated upload names so Chromium's
    /// `DOM.setFileInputFiles` exposes `File.name`.
    staged: BTreeMap<UploadId, PathBuf>,
    /// Committed batch-staged files (in-memory or copied local paths) kept in
    /// `<run_folder>/uploads/batch-<seq>/...` until Run end.
    batch_entries: usize,
    in_flight_entries: usize,
    total_bytes: u64,
    limits: UploadLimits,
}

impl UploadsState {
    fn total_entries(&self) -> usize {
        self.staged
            .len()
            .saturating_add(self.batch_entries)
            .saturating_add(self.in_flight_entries)
    }
}

impl RunUploads {
    /// Opens a Run's upload registry, seeding its sequence counter past any
    /// `stream-<N>` / `batch-<N>` directories already present on disk (for
    /// example after `run.resume` following an unclean stop) so new staged
    /// files never collide with `EEXIST` or overwrite earlier files.
    pub(crate) async fn open(identity: &RunIdentity) -> Self {
        let uploads_dir = identity.folder().join(UPLOADS_DIR);
        let seeded_seq = identity
            .owner()
            .blocking(move || fs::max_existing_seq(&uploads_dir))
            .await;
        Self {
            inner: Arc::new(Mutex::owned(
                UploadsState {
                    next_seq: seeded_seq,
                    ..UploadsState::default()
                },
                identity.owner().state_owner(),
            )),
        }
    }

    fn next_seq(&self) -> u64 {
        let mut state = self.inner.lock();
        state.next_seq += 1;
        state.next_seq
    }

    fn limits(&self) -> UploadLimits {
        self.inner.lock().limits
    }

    fn remaining_run_bytes(&self) -> u64 {
        let state = self.inner.lock();
        state.limits.run_bytes.saturating_sub(state.total_bytes)
    }

    fn reserve_stream(&self) -> Result<StreamReservation, CallError> {
        let mut state = self.inner.lock();
        if state.total_entries() >= state.limits.entries {
            return Err(invalid(format!(
                "Run has reached the limit of {} staged uploads",
                state.limits.entries
            )));
        }
        state.in_flight_entries += 1;
        Ok(StreamReservation {
            uploads: self.clone(),
            bytes: 0,
            active: true,
        })
    }

    fn start_batch(&self) -> BatchReservation {
        BatchReservation {
            uploads: self.clone(),
            entries: 0,
            bytes: 0,
            committed: false,
        }
    }

    fn lookup(&self, upload_id: &UploadId) -> Option<PathBuf> {
        self.inner.lock().staged.get(upload_id).cloned()
    }
}

/// Reserves one `run.upload_file` entry slot and its streamed bytes against
/// [`RunUploads`]'s bounds, releasing them automatically if the stream fails,
/// cancels, or drops before committing (ADR 0148).
struct StreamReservation {
    uploads: RunUploads,
    bytes: u64,
    active: bool,
}

impl StreamReservation {
    fn reserve_bytes(&mut self, chunk_bytes: u64) -> Result<(), CallError> {
        if chunk_bytes == 0 {
            return Ok(());
        }
        let mut state = self.uploads.inner.lock();
        let next_file = self.bytes.saturating_add(chunk_bytes);
        if next_file > state.limits.file_bytes {
            return Err(invalid(format!(
                "upload exceeds the {}-byte file limit",
                state.limits.file_bytes
            )));
        }
        let next_run = state.total_bytes.saturating_add(chunk_bytes);
        if next_run > state.limits.run_bytes {
            return Err(invalid(format!(
                "Run staged uploads exceed the {}-byte limit",
                state.limits.run_bytes
            )));
        }
        self.bytes = next_file;
        state.total_bytes = next_run;
        Ok(())
    }

    fn commit(mut self, upload_id: UploadId, path: PathBuf) {
        let mut state = self.uploads.inner.lock();
        state.in_flight_entries = state.in_flight_entries.saturating_sub(1);
        state.staged.insert(upload_id, path);
        self.active = false;
    }
}

impl Drop for StreamReservation {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let Some(mut state) = self.uploads.inner.lock_on_drop() else {
            return;
        };
        state.in_flight_entries = state.in_flight_entries.saturating_sub(1);
        state.total_bytes = state.total_bytes.saturating_sub(self.bytes);
    }
}

/// Tracks staged file entries and bytes reserved for one
/// `locator.set_input_files` or `file_chooser.set_files` batch, releasing them
/// if the call fails or drops before Chromium accepts the files (ADR 0148).
struct BatchReservation {
    uploads: RunUploads,
    entries: usize,
    bytes: u64,
    committed: bool,
}

impl BatchReservation {
    fn reserve_entries(&mut self, count: usize) -> Result<(), CallError> {
        if count == 0 {
            return Ok(());
        }
        let mut state = self.uploads.inner.lock();
        let next_entries = state.total_entries().saturating_add(count);
        if next_entries > state.limits.entries {
            return Err(invalid(format!(
                "Run has reached the limit of {} staged uploads",
                state.limits.entries
            )));
        }
        self.entries = self.entries.saturating_add(count);
        state.in_flight_entries = state.in_flight_entries.saturating_add(count);
        Ok(())
    }

    fn reserve_bytes(&mut self, file_bytes: u64) -> Result<(), CallError> {
        if file_bytes == 0 {
            return Ok(());
        }
        let mut state = self.uploads.inner.lock();
        if file_bytes > state.limits.file_bytes {
            return Err(invalid(format!(
                "upload file exceeds the {}-byte file limit",
                state.limits.file_bytes
            )));
        }
        let next_run = state.total_bytes.saturating_add(file_bytes);
        if next_run > state.limits.run_bytes {
            return Err(invalid(format!(
                "Run staged uploads exceed the {}-byte limit",
                state.limits.run_bytes
            )));
        }
        self.bytes = self.bytes.saturating_add(file_bytes);
        state.total_bytes = next_run;
        Ok(())
    }

    fn commit(&mut self) {
        if self.committed {
            return;
        }
        self.committed = true;
        let entries = std::mem::take(&mut self.entries);
        if entries > 0 {
            let mut state = self.uploads.inner.lock();
            state.in_flight_entries = state.in_flight_entries.saturating_sub(entries);
            state.batch_entries = state.batch_entries.saturating_add(entries);
        }
    }

    fn release(&mut self) {
        if self.committed || (self.bytes == 0 && self.entries == 0) {
            return;
        }
        let bytes = std::mem::take(&mut self.bytes);
        let entries = std::mem::take(&mut self.entries);
        if let Some(mut state) = self.uploads.inner.lock_on_drop() {
            state.total_bytes = state.total_bytes.saturating_sub(bytes);
            state.in_flight_entries = state.in_flight_entries.saturating_sub(entries);
        }
    }
}

impl Drop for BatchReservation {
    fn drop(&mut self) {
        self.release();
    }
}

/// Removes a staging directory (`stream-<seq>` or `batch-<seq>`) on error,
/// cancellation, or drop unless explicitly disarmed after the files commit
/// (ADR 0116).
struct StagingDirGuard {
    dir: Option<PathBuf>,
    cancelled: CancellationToken,
}

impl StagingDirGuard {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir: Some(dir),
            cancelled: CancellationToken::new(),
        }
    }

    fn cancelled(&self) -> CancellationToken {
        self.cancelled.clone()
    }

    fn disarm(&mut self) {
        self.dir = None;
    }

    async fn remove(mut self, identity: &RunIdentity) {
        if let Some(dir) = self.dir.take() {
            self.cancelled.cancel();
            fs::cleanup_dir(identity, dir).await;
        }
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            self.cancelled.cancel();
            #[expect(
                clippy::disallowed_methods,
                reason = "best-effort fallback cleanup of a temporary staged upload directory on cancel or drop"
            )]
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

/// Resolved input file paths staged for one `locator.set_input_files` or
/// `file_chooser.set_files` call, holding cleanup ownership of any newly
/// created `batch-<seq>` staging directory until [`Self::commit`] is called.
pub(crate) struct StagedBatch {
    paths: Vec<String>,
    dir_guard: Option<StagingDirGuard>,
    reservation: Option<BatchReservation>,
}

impl StagedBatch {
    fn empty() -> Self {
        Self {
            paths: Vec::new(),
            dir_guard: None,
            reservation: None,
        }
    }

    fn new(
        paths: Vec<String>,
        dir_guard: Option<StagingDirGuard>,
        reservation: BatchReservation,
    ) -> Self {
        Self {
            paths,
            dir_guard,
            reservation: Some(reservation),
        }
    }

    pub(crate) fn paths(&self) -> &[String] {
        &self.paths
    }

    /// Marks the staged batch as handed off to Chromium so its `batch-<seq>`
    /// directory stays alive until the Run ends.
    pub(crate) fn commit(mut self) {
        if let Some(guard) = &mut self.dir_guard {
            guard.disarm();
        }
        if let Some(reservation) = &mut self.reservation {
            reservation.commit();
        }
    }

    /// Removes any newly staged `batch-<seq>` directory on the Run's blocking
    /// threads and releases its byte reservation after an early failure (such
    /// as `target_unsupported`).
    pub(crate) async fn cleanup(mut self, identity: &RunIdentity) {
        if let Some(mut reservation) = self.reservation.take() {
            reservation.release();
        }
        if let Some(guard) = self.dir_guard.take() {
            guard.remove(identity).await;
        }
    }
}

/// Removes `<run_folder>/uploads/` when a Run ends so finished Runs leave no
/// orphaned upload files on disk (ADR 0001).
pub(crate) async fn remove_run_uploads_dir(identity: &RunIdentity) {
    fs::cleanup_dir(identity, identity.folder().join(UPLOADS_DIR)).await;
}

/// Whether this Call is refused from reading an engine-local `path` upload
/// (ADRs 0056, 0067, 0089, and 0149): true on a shared host (Daemon with
/// accounts, Exposed Daemon, behind Goodfetch Cloud's gateway, Daemon group
/// member, or Browser host link), for a Client acting for a model (such as
/// MCP), or for a third-party Recipe Run.
pub(crate) fn is_shared_host(identity: &RunIdentity, context: &CallContext) -> bool {
    !context.navigator(identity).reads_files()
}

fn invalid(message: impl Into<String>) -> CallError {
    CallError::protocol(ProtocolFailure::InvalidParams, message.into())
}

/// Validates a single uploaded file name against ADR 0067's cross-OS safety
/// rules (`path_unsafe`).
fn validate_file_name(name: &str) -> Result<(), CallError> {
    check_path(name, PathShape::Name).map_err(|bad| bad.error())
}
