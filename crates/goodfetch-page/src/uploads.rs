//! Program file uploads staged into a Run's directory (ADRs 0056, 0067,
//! 0085 and 0116; SA-13; pitfall B23):
//! - `run.upload_file` streams a file's bytes from the Client over the
//!   JSON-RPC connection in `$/upload_chunk` notifications (at most 64 KiB
//!   before Base64 per chunk, under `$/credit` grants) into
//!   `<run_folder>/uploads/stream-<seq>/<name>`, computing SHA-256 on the fly
//!   and placing it atomically once `end: true` arrives.
//! - `resolve_input_files` turns each [`InputFile`] (streamed `upload_id`,
//!   in-memory `name` + `content_base64`, or local `path`) into an absolute
//!   path inside `<run_folder>/uploads/...` whose basename matches `File.name`,
//!   ready for CDP `DOM.setFileInputFiles`.
//! - On a Daemon with accounts (or an Exposed Daemon / behind Goodfetch Cloud
//!   gateway), a local `path` on the engine's machine is refused before any
//!   filesystem call (ADR 0056).
//!
//! Size: per-Run upload staging state, byte/entry reservations, streaming,
//! batch staging, and cleanup guards kept together so all disk and quota
//! invariants stay enforced through one module.

use std::collections::BTreeMap;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use data_encoding::BASE64;
use goodfetch_engine::hostile_input::{PathShape, check_path};
use goodfetch_engine::run_files::{KeepError, RunFiles};
use goodfetch_engine::run_files_operations::keep_error;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_protocol::connection::{CALL_CANCELLED, CallCancelledDetails, CancelledBy};
use goodfetch_protocol::events::{CREDIT, CreditParams};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::CHUNK_BYTES;
use goodfetch_protocol::page::actions::InputFile;
use goodfetch_protocol::page::files::{
    RUN_UPLOAD_FILE, RunUploadFileParams, UPLOAD_CHUNK_CREDITS, UploadChunkParams, UploadId,
    UploadedFile,
};
use goodfetch_protocol::storage::StorageLevel;
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;

use crate::sync::Mutex;

/// Folder inside a Run's directory holding staged upload files, removed when
/// the Run ends and when discarded (ADR 0001).
const UPLOADS_DIR: &str = "uploads";

/// Maximum RFC 4648 standard Base64 length for one [`CHUNK_BYTES`] chunk
/// (`ceil(65_536 / 3) * 4 = 87_384` bytes).
const MAX_CHUNK_BASE64_BYTES: usize = CHUNK_BYTES.div_ceil(3) * 4;

/// Maximum number of staged `run.upload_file` entries kept per Run
/// (ADR 0040; `STYLE.md`: every collection that grows with load is bounded).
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

/// One staged upload file kept inside its Run's directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StagedUpload {
    /// Absolute path inside `<run_folder>/uploads/...`, whose basename is
    /// `name` so Chromium's `DOM.setFileInputFiles` exposes `File.name`.
    pub(crate) path: PathBuf,
    /// Validated file name.
    pub(crate) name: String,
    /// Optional MIME type declared when staged.
    pub(crate) mime_type: Option<String>,
    /// Total bytes written.
    pub(crate) size: u64,
    /// Lowercase hex SHA-256 of the bytes.
    pub(crate) sha256: String,
}

/// Per-Run registry of files streamed into the Run's directory by
/// `run.upload_file`, plus sequence numbers and byte/entry bounds for staged
/// uploads.
#[derive(Clone, Default)]
pub(crate) struct RunUploads {
    inner: Arc<Mutex<UploadsState>>,
}

#[derive(Default)]
struct UploadsState {
    next_seq: u64,
    staged: BTreeMap<UploadId, StagedUpload>,
    in_flight_entries: usize,
    total_bytes: u64,
    limits: UploadLimits,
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
            .blocking(move || max_existing_seq(&uploads_dir))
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

    #[cfg(test)]
    fn with_limits(next_seq: u64, entries: usize, file_bytes: u64, run_bytes: u64) -> Self {
        Self {
            inner: Arc::new(Mutex::new(UploadsState {
                next_seq,
                staged: BTreeMap::new(),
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
        let active = state.staged.len().saturating_add(state.in_flight_entries);
        if active >= state.limits.entries {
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
            bytes: 0,
            committed: false,
        }
    }

    pub(crate) fn lookup(&self, upload_id: &UploadId) -> Option<StagedUpload> {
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

    fn commit(mut self, upload_id: UploadId, entry: StagedUpload) {
        let mut state = self.uploads.inner.lock();
        state.in_flight_entries = state.in_flight_entries.saturating_sub(1);
        state.staged.insert(upload_id, entry);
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

/// Tracks staged bytes reserved for one `locator.set_input_files` or
/// `file_chooser.set_files` batch, releasing them if the call fails or drops
/// before Chromium accepts the files (ADR 0148).
struct BatchReservation {
    uploads: RunUploads,
    bytes: u64,
    committed: bool,
}

impl BatchReservation {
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
        self.committed = true;
    }

    fn release(&mut self) {
        if self.committed || self.bytes == 0 {
            return;
        }
        let bytes = std::mem::take(&mut self.bytes);
        if let Some(mut state) = self.uploads.inner.lock_on_drop() {
            state.total_bytes = state.total_bytes.saturating_sub(bytes);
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
            cleanup_dir(identity, dir).await;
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
    cleanup_dir(identity, identity.folder().join(UPLOADS_DIR)).await;
}

/// Picks a fixed partial filename inside a unique staging directory so valid
/// filenames up to `NAME_MAX` (255 bytes) never overflow on `.partial`
/// suffixes, avoiding collision even when the target filename itself is
/// `.staging.partial`.
fn staging_partial_path(dir: &Path, final_name: &str) -> PathBuf {
    const PRIMARY: &str = ".staging.partial";
    const FALLBACK: &str = ".staging.partial.tmp";
    dir.join(if final_name == PRIMARY {
        FALLBACK
    } else {
        PRIMARY
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs under the Run owner's blocking policy"
)]
fn max_existing_seq(uploads_dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(uploads_dir) else {
        return 0;
    };
    let mut max_seq = 0_u64;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let suffix = name
            .strip_prefix("stream-")
            .or_else(|| name.strip_prefix("batch-"));
        if let Some(seq) = suffix.and_then(|digits| digits.parse::<u64>().ok()) {
            max_seq = max_seq.max(seq);
        }
    }
    max_seq
}

/// Whether this Call is served by an engine that shares a host across
/// accounts or remote callers (Daemon with accounts, Exposed Daemon, or behind
/// Goodfetch Cloud's gateway), where reading a file by an engine-local `path`
/// is refused (ADR 0056).
pub(crate) fn is_shared_host(identity: &RunIdentity, context: &CallContext) -> bool {
    let exposed = context.exposed();
    let resolved_settings = identity.settings().map(RunSettings::resolved);
    exposed
        || context.behind_gateway()
        || goodfetch_engine::accounts::enabled(resolved_settings, exposed)
}

/// Parsed, boundary-validated representation of one [`InputFile`].
#[derive(Debug, PartialEq, Eq)]
enum ParsedInputFile {
    Uploaded(UploadId),
    LocalPath { path: String, name: Option<String> },
    InMemory { name: String, bytes: Vec<u8> },
}

fn invalid(message: impl Into<String>) -> CallError {
    CallError::protocol(ProtocolFailure::InvalidParams, message.into())
}

/// Validates a single uploaded file name against ADR 0067's cross-OS safety
/// rules (`path_unsafe`).
fn validate_file_name(name: &str) -> Result<(), CallError> {
    check_path(name, PathShape::Name).map_err(|bad| bad.error())
}

/// Parses and validates one [`InputFile`] at the RPC boundary, refusing
/// engine-local `path` inputs when `shared_host` is true before any filesystem
/// access (ADR 0056).
fn parse_input_file(
    file: &InputFile,
    shared_host: bool,
    max_file_bytes: u64,
) -> Result<ParsedInputFile, CallError> {
    let has_upload = file.upload_id.is_some();
    let has_path = file.path.is_some();
    let has_content = file.content_base64.is_some();
    let kinds = usize::from(has_upload) + usize::from(has_path) + usize::from(has_content);
    if kinds != 1 {
        return Err(invalid(
            "each upload file must specify exactly one of `upload_id`, `path`, or `name` + `content_base64`",
        ));
    }

    if let Some(upload_id) = &file.upload_id {
        if file.name.is_some() || file.mime_type.is_some() {
            return Err(invalid(
                "an `upload_id` file must not also set `name` or `mime_type`",
            ));
        }
        return Ok(ParsedInputFile::Uploaded(upload_id.clone()));
    }

    if let Some(path) = &file.path {
        if shared_host {
            return Err(invalid(
                "uploading a file by a path on the engine's machine is refused on a Daemon with accounts: stream the file with `run.upload_file` or pass its bytes in memory",
            ));
        }
        if path.is_empty() {
            return Err(invalid("upload file `path` must not be empty"));
        }
        if let Some(name) = &file.name {
            validate_file_name(name)?;
        }
        return Ok(ParsedInputFile::LocalPath {
            path: path.clone(),
            name: file.name.clone(),
        });
    }

    let content_base64 = file
        .content_base64
        .as_deref()
        .expect("invariant: one of upload_id, path, or content_base64 is present");
    let name = file
        .name
        .as_deref()
        .ok_or_else(|| invalid("an in-memory upload file requires `name`"))?;
    validate_file_name(name)?;
    let max_encoded = max_file_bytes.div_ceil(3).saturating_mul(4);
    if u64::try_from(content_base64.len()).unwrap_or(u64::MAX) > max_encoded {
        return Err(invalid(format!(
            "file `{name}` exceeds the {max_file_bytes}-byte file limit"
        )));
    }
    let bytes = BASE64.decode(content_base64.as_bytes()).map_err(|_| {
        invalid(format!(
            "file `{name}` has invalid Base64 in `content_base64`"
        ))
    })?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_file_bytes {
        return Err(invalid(format!(
            "file `{name}` exceeds the {max_file_bytes}-byte file limit"
        )));
    }
    Ok(ParsedInputFile::InMemory {
        name: name.to_owned(),
        bytes,
    })
}

fn check_storage_not_critical(identity: &RunIdentity, files: &RunFiles) -> Result<(), CallError> {
    if files.storage_level() == Some(StorageLevel::Critical) {
        return Err(keep_error(
            identity.id(),
            identity.folder(),
            KeepError::Storage {
                reason: "storage_full",
                os_code: None,
                message: format!(
                    "the filesystem of `{}` is at the critical storage level",
                    identity.folder().display()
                ),
            },
        ));
    }
    Ok(())
}

fn io_reason(kind: io::ErrorKind) -> &'static str {
    match kind {
        io::ErrorKind::StorageFull => "storage_full",
        io::ErrorKind::PermissionDenied => "permission_denied",
        io::ErrorKind::ReadOnlyFilesystem => "read_only_filesystem",
        io::ErrorKind::NotFound => "not_found",
        io::ErrorKind::IsADirectory => "is_a_directory",
        io::ErrorKind::InvalidInput => "invalid_input",
        _ => "io_error",
    }
}

fn storage_io_error(identity: &RunIdentity, error: &io::Error, doing: &str) -> CallError {
    keep_error(
        identity.id(),
        identity.folder(),
        KeepError::Storage {
            reason: io_reason(error.kind()),
            os_code: None,
            message: format!("could not {doing}: {error}"),
        },
    )
}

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

    reservation.commit(
        upload_id.clone(),
        StagedUpload {
            path: final_path,
            name: params.name.clone(),
            mime_type: params.mime_type,
            size: total_size,
            sha256: sha256.clone(),
        },
    );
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
fn decode_upload_chunk(chunk: &UploadChunkParams, name: &str) -> Result<Vec<u8>, CallError> {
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

/// Resolves and stages `files` into absolute paths inside `<run_folder>/uploads/...`
/// ready for CDP `DOM.setFileInputFiles`, returning a [`StagedBatch`] that
/// cleans up any newly created `batch-<seq>` directory unless
/// [`StagedBatch::commit`] is called.
///
/// Validates every file, checks every `upload_id`, and enforces `shared_host`
/// refusal on local paths before touching the filesystem.
pub(crate) async fn resolve_input_files(
    identity: &RunIdentity,
    run_files: &RunFiles,
    uploads: &RunUploads,
    files: &[InputFile],
    shared_host: bool,
) -> Result<StagedBatch, CallError> {
    if files.is_empty() {
        return Ok(StagedBatch::empty());
    }

    let limits = uploads.limits();
    let parsed: Vec<ParsedInputFile> = files
        .iter()
        .map(|file| parse_input_file(file, shared_host, limits.file_bytes))
        .collect::<Result<Vec<_>, _>>()?;

    // Validate every `upload_id` before staging any in-memory or local file.
    for item in &parsed {
        if let ParsedInputFile::Uploaded(upload_id) = item {
            let _ = resolve_uploaded(identity, uploads, upload_id)?;
        }
    }

    let mut resolved = Vec::with_capacity(parsed.len());
    let mut batch_dir: Option<PathBuf> = None;
    let mut dir_guard: Option<StagingDirGuard> = None;
    let mut reservation = uploads.start_batch();

    let stage_result: Result<(), CallError> = async {
        for (index, item) in parsed.into_iter().enumerate() {
            match item {
                ParsedInputFile::Uploaded(upload_id) => {
                    resolved.push(resolve_uploaded(identity, uploads, &upload_id)?);
                }
                ParsedInputFile::InMemory { name, bytes } => {
                    check_storage_not_critical(identity, run_files)?;
                    reservation.reserve_bytes(u64::try_from(bytes.len()).unwrap_or(u64::MAX))?;
                    let root = batch_dir.get_or_insert_with(|| {
                        let dir = batch_root_dir(identity, uploads.next_seq());
                        dir_guard = Some(StagingDirGuard::new(dir.clone()));
                        dir
                    });
                    let dir = root.join(index.to_string());
                    let target = dir.join(&name);
                    let write_target = target.clone();
                    let write_name = name.clone();
                    identity
                        .owner()
                        .blocking(move || {
                            write_staged_bytes(&dir, &write_target, &write_name, &bytes)
                        })
                        .await
                        .map_err(|error| {
                            storage_io_error(identity, &error, "stage in-memory upload")
                        })?;
                    resolved.push(target.to_string_lossy().into_owned());
                }
                ParsedInputFile::LocalPath { path, name } => {
                    check_storage_not_critical(identity, run_files)?;
                    let root = batch_dir.get_or_insert_with(|| {
                        let dir = batch_root_dir(identity, uploads.next_seq());
                        dir_guard = Some(StagingDirGuard::new(dir.clone()));
                        dir
                    });
                    let dir = root.join(index.to_string());
                    let (staged_path, copied_bytes) =
                        stage_local_path(identity, uploads, dir, path, name).await?;
                    reservation.reserve_bytes(copied_bytes)?;
                    resolved.push(staged_path);
                }
            }
        }
        Ok(())
    }
    .await;

    if let Err(error) = stage_result {
        reservation.release();
        if let Some(guard) = dir_guard {
            guard.remove(identity).await;
        }
        return Err(error);
    }

    Ok(StagedBatch {
        paths: resolved,
        dir_guard,
        reservation: Some(reservation),
    })
}

fn batch_root_dir(identity: &RunIdentity, seq: u64) -> PathBuf {
    identity
        .folder()
        .join(UPLOADS_DIR)
        .join(format!("batch-{seq}"))
}

fn resolve_uploaded(
    identity: &RunIdentity,
    uploads: &RunUploads,
    upload_id: &UploadId,
) -> Result<String, CallError> {
    let Some((owner_run, _)) = upload_id.split() else {
        return Err(invalid(format!("unknown upload `{}`", upload_id.0)));
    };
    if owner_run != *identity.id() {
        return Err(invalid(format!(
            "upload `{}` does not belong to Run `{}`",
            upload_id.0,
            identity.id()
        )));
    }
    let Some(entry) = uploads.lookup(upload_id) else {
        return Err(invalid(format!(
            "unknown upload `{}`: stage it with `run.upload_file` first",
            upload_id.0
        )));
    };
    Ok(entry.path.to_string_lossy().into_owned())
}

async fn stage_local_path(
    identity: &RunIdentity,
    uploads: &RunUploads,
    dir: PathBuf,
    path: String,
    name: Option<String>,
) -> Result<(String, u64), CallError> {
    let source = PathBuf::from(&path);
    let file_name = if let Some(explicit) = name {
        explicit
    } else {
        let derived = source
            .file_name()
            .and_then(|segment| segment.to_str())
            .ok_or_else(|| {
                invalid(format!(
                    "upload path `{path}` does not end in a valid UTF-8 file name"
                ))
            })?
            .to_owned();
        validate_file_name(&derived)?;
        derived
    };
    let limits = uploads.limits();
    let remaining_run_bytes = uploads.remaining_run_bytes();
    let target = dir.join(&file_name);
    let copy_target = target.clone();
    let copy_path = path.clone();
    let copy_name = file_name.clone();
    let outcome = identity
        .owner()
        .blocking(move || {
            copy_local_upload(
                &source,
                &dir,
                &copy_target,
                &copy_name,
                limits,
                remaining_run_bytes,
            )
        })
        .await;
    match outcome {
        Ok(copied_bytes) => Ok((target.to_string_lossy().into_owned(), copied_bytes)),
        Err(LocalCopyError::Source(error)) => Err(invalid(format!(
            "could not read upload file `{copy_path}`: {error}"
        ))),
        Err(LocalCopyError::ExceedsFileLimit(limit)) => Err(invalid(format!(
            "upload file `{copy_path}` exceeds the {limit}-byte file limit"
        ))),
        Err(LocalCopyError::ExceedsRunLimit(limit)) => Err(invalid(format!(
            "Run staged uploads exceed the {limit}-byte limit"
        ))),
        Err(LocalCopyError::Staging(error)) => Err(storage_io_error(
            identity,
            &error,
            "copy local upload into Run directory",
        )),
    }
}

enum LocalCopyError {
    Source(io::Error),
    ExceedsFileLimit(u64),
    ExceedsRunLimit(u64),
    Staging(io::Error),
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs under the Run owner's blocking policy"
)]
fn create_partial_file(dir: &Path, partial: &Path) -> io::Result<std::fs::File> {
    std::fs::create_dir_all(dir)?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(partial)
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs under the Run owner's blocking policy"
)]
fn finalize_partial_file(
    mut file: std::fs::File,
    partial: &Path,
    final_path: &Path,
) -> io::Result<()> {
    let flush_result = file.flush().and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = flush_result {
        let _ = std::fs::remove_file(partial);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(partial, final_path) {
        let _ = std::fs::remove_file(partial);
        return Err(error);
    }
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs under the Run owner's blocking policy"
)]
fn write_staged_bytes(dir: &Path, target: &Path, final_name: &str, bytes: &[u8]) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let partial = staging_partial_path(dir, final_name);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)?;
    let write_result = file.write_all(bytes).and_then(|()| file.flush());
    drop(file);
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&partial);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&partial, target) {
        let _ = std::fs::remove_file(&partial);
        return Err(error);
    }
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs under the Run owner's blocking policy"
)]
fn copy_local_upload(
    source: &Path,
    dir: &Path,
    target: &Path,
    final_name: &str,
    limits: UploadLimits,
    remaining_run_bytes: u64,
) -> Result<u64, LocalCopyError> {
    let metadata = std::fs::metadata(source).map_err(LocalCopyError::Source)?;
    if !metadata.is_file() {
        return Err(LocalCopyError::Source(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        )));
    }
    let declared_len = metadata.len();
    if declared_len > limits.file_bytes {
        return Err(LocalCopyError::ExceedsFileLimit(limits.file_bytes));
    }
    if declared_len > remaining_run_bytes {
        return Err(LocalCopyError::ExceedsRunLimit(limits.run_bytes));
    }
    let reader = std::fs::File::open(source).map_err(LocalCopyError::Source)?;
    let copy_cap = limits.file_bytes.min(remaining_run_bytes);
    let mut limited = reader.take(copy_cap.saturating_add(1));

    std::fs::create_dir_all(dir).map_err(LocalCopyError::Staging)?;
    let partial = staging_partial_path(dir, final_name);
    let mut writer = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
        .map_err(LocalCopyError::Staging)?;
    let copy_result = io::copy(&mut limited, &mut writer).and_then(|copied| {
        writer.flush()?;
        Ok(copied)
    });
    drop(writer);
    let copied = match copy_result {
        Ok(copied) => copied,
        Err(error) => {
            let _ = std::fs::remove_file(&partial);
            return Err(LocalCopyError::Staging(error));
        }
    };
    if copied > limits.file_bytes {
        let _ = std::fs::remove_file(&partial);
        return Err(LocalCopyError::ExceedsFileLimit(limits.file_bytes));
    }
    if copied > remaining_run_bytes {
        let _ = std::fs::remove_file(&partial);
        return Err(LocalCopyError::ExceedsRunLimit(limits.run_bytes));
    }
    if let Err(error) = std::fs::rename(&partial, target) {
        let _ = std::fs::remove_file(&partial);
        return Err(LocalCopyError::Staging(error));
    }
    Ok(copied)
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs under the Run owner's blocking policy"
)]
fn remove_dir_best_effort(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

async fn cleanup_dir(identity: &RunIdentity, dir: PathBuf) {
    identity
        .owner()
        .blocking(move || remove_dir_best_effort(&dir))
        .await;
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

#[cfg(test)]
mod tests {
    use super::*;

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
        let uploads = RunUploads::with_limits(0, 2, 10, 15);
        let run_id = goodfetch_protocol::run::RunId::parse("run-bounds").unwrap();

        let mut first = uploads.reserve_stream().unwrap();
        first.reserve_bytes(10).unwrap();
        // Exceeding per-file limit (10) fails without consuming quota.
        assert_eq!(first.reserve_bytes(1).unwrap_err().code(), "invalid_params");
        first.commit(
            UploadId::of(&run_id, 1),
            StagedUpload {
                path: PathBuf::from("/tmp/1"),
                name: "1.bin".to_owned(),
                mime_type: None,
                size: 10,
                sha256: "0".repeat(64),
            },
        );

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
        retry.commit(
            UploadId::of(&run_id, 2),
            StagedUpload {
                path: PathBuf::from("/tmp/2"),
                name: "2.bin".to_owned(),
                mime_type: None,
                size: 5,
                sha256: "1".repeat(64),
            },
        );
        // Entry cap (2) reached once both are committed.
        assert_eq!(
            uploads.reserve_stream().err().unwrap().code(),
            "invalid_params"
        );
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
}
