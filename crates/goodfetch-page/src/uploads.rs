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

use std::collections::BTreeMap;
use std::io::{self, Write as _};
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

use crate::sync::Mutex;

/// Folder inside a Run's directory holding staged upload files, removed with
/// the Run when it is discarded (ADR 0001).
const UPLOADS_DIR: &str = "uploads";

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
/// `run.upload_file`, plus sequence numbers for inline/local batch staging.
#[derive(Clone, Default)]
pub(crate) struct RunUploads {
    inner: Arc<Mutex<UploadsState>>,
}

#[derive(Default)]
struct UploadsState {
    next_seq: u64,
    staged: BTreeMap<UploadId, StagedUpload>,
}

impl RunUploads {
    fn next_seq(&self) -> u64 {
        let mut state = self.inner.lock();
        state.next_seq += 1;
        state.next_seq
    }

    fn register(&self, upload_id: UploadId, entry: StagedUpload) {
        self.inner.lock().staged.insert(upload_id, entry);
    }

    pub(crate) fn lookup(&self, upload_id: &UploadId) -> Option<StagedUpload> {
        self.inner.lock().staged.get(upload_id).cloned()
    }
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
fn parse_input_file(file: &InputFile, shared_host: bool) -> Result<ParsedInputFile, CallError> {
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
    let bytes = BASE64.decode(content_base64.as_bytes()).map_err(|_| {
        invalid(format!(
            "file `{name}` has invalid Base64 in `content_base64`"
        ))
    })?;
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
/// registers its [`UploadId`] on `uploads` (ADRs 0056 and 0085).
pub(crate) async fn stage_streamed(
    identity: &RunIdentity,
    run_files: &RunFiles,
    uploads: &RunUploads,
    params: RunUploadFileParams,
    context: &CallContext,
) -> Result<UploadedFile, CallError> {
    validate_file_name(&params.name)?;
    check_storage_not_critical(identity, run_files)?;

    let seq = uploads.next_seq();
    let upload_id = UploadId::of(identity.id(), seq);
    let dir = identity
        .folder()
        .join(UPLOADS_DIR)
        .join(format!("stream-{seq}"));
    let partial_path = dir.join(format!(".{}.partial", params.name));
    let final_path = dir.join(&params.name);

    let open_dir = dir.clone();
    let open_partial = partial_path.clone();
    let mut file = identity
        .owner()
        .blocking(move || create_partial_file(&open_dir, &open_partial))
        .await
        .map_err(|error| storage_io_error(identity, &error, "create staged upload file"))?;

    let input = context.input();
    let mut credits = UPLOAD_CHUNK_CREDITS;
    let granted = input
        .notify(
            CREDIT,
            &CreditParams {
                id: input.id().clone(),
                credits,
            },
        )
        .await;
    if !granted {
        cleanup_dir(identity, dir).await;
        return Err(upload_cancelled());
    }

    let mut hasher = Sha256::new();
    let mut total_size: u64 = 0;
    let mut finished = false;

    loop {
        let next = match input.next().await {
            Ok(Some(msg)) => msg,
            Ok(None) => break,
            Err(error) => {
                drop(file);
                cleanup_dir(identity, dir).await;
                return Err(error);
            }
        };
        let chunk: UploadChunkParams = match next.read() {
            Ok(chunk) => chunk,
            Err(error) => {
                drop(file);
                cleanup_dir(identity, dir).await;
                return Err(invalid(format!(
                    "invalid `$/upload_chunk` payload: {error}"
                )));
            }
        };
        if credits == 0 {
            drop(file);
            cleanup_dir(identity, dir).await;
            return Err(invalid(
                "a `$/upload_chunk` arrived with 0 credits granted: honour `$/credit` grants",
            ));
        }
        credits -= 1;

        let bytes = match BASE64.decode(chunk.data_base64.as_bytes()) {
            Ok(bytes) => bytes,
            Err(_) => {
                drop(file);
                cleanup_dir(identity, dir).await;
                return Err(invalid(format!(
                    "upload `{}` has invalid Base64 in `$/upload_chunk`",
                    params.name
                )));
            }
        };
        if bytes.len() > CHUNK_BYTES {
            drop(file);
            cleanup_dir(identity, dir).await;
            return Err(invalid(format!(
                "upload chunk of {} bytes exceeds the {CHUNK_BYTES}-byte limit",
                bytes.len()
            )));
        }

        if !bytes.is_empty() {
            hasher.update(&bytes);
            total_size = total_size.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
            let write_result = identity
                .owner()
                .blocking(move || {
                    let res = file.write_all(&bytes);
                    (file, res)
                })
                .await;
            file = write_result.0;
            if let Err(error) = write_result.1 {
                drop(file);
                cleanup_dir(identity, dir).await;
                return Err(storage_io_error(identity, &error, "write upload chunk"));
            }
        }

        if chunk.end {
            finished = true;
            break;
        }

        credits += 1;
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
        drop(file);
        cleanup_dir(identity, dir).await;
        if context.is_cancelled() {
            return Err(upload_cancelled());
        }
        return Err(invalid(
            "upload stream ended before a final `$/upload_chunk` with `end: true`",
        ));
    }

    let rename_from = partial_path;
    let rename_to = final_path.clone();
    if let Err(error) = identity
        .owner()
        .blocking(move || finalize_partial_file(file, &rename_from, &rename_to))
        .await
    {
        cleanup_dir(identity, dir).await;
        return Err(storage_io_error(
            identity,
            &error,
            "finalize staged upload file",
        ));
    }

    let sha256 = hex_lower(&hasher.finalize());
    uploads.register(
        upload_id.clone(),
        StagedUpload {
            path: final_path,
            name: params.name.clone(),
            mime_type: params.mime_type,
            size: total_size,
            sha256: sha256.clone(),
        },
    );

    Ok(UploadedFile {
        upload_id,
        name: params.name,
        size: total_size,
        sha256,
    })
}

/// Resolves and stages `files` into absolute paths inside `<run_folder>/uploads/...`
/// ready for CDP `DOM.setFileInputFiles`.
///
/// Validates every file and enforces `shared_host` refusal on local paths
/// before touching the filesystem.
pub(crate) async fn resolve_input_files(
    identity: &RunIdentity,
    run_files: &RunFiles,
    uploads: &RunUploads,
    files: &[InputFile],
    shared_host: bool,
) -> Result<Vec<String>, CallError> {
    if files.is_empty() {
        return Ok(Vec::new());
    }

    let parsed: Vec<ParsedInputFile> = files
        .iter()
        .map(|file| parse_input_file(file, shared_host))
        .collect::<Result<Vec<_>, _>>()?;

    let mut resolved = Vec::with_capacity(parsed.len());
    let mut batch_seq: Option<u64> = None;

    for (index, item) in parsed.into_iter().enumerate() {
        match item {
            ParsedInputFile::Uploaded(upload_id) => {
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
                let Some(entry) = uploads.lookup(&upload_id) else {
                    return Err(invalid(format!(
                        "unknown upload `{}`: stage it with `run.upload_file` first",
                        upload_id.0
                    )));
                };
                resolved.push(entry.path.to_string_lossy().into_owned());
            }
            ParsedInputFile::InMemory { name, bytes } => {
                check_storage_not_critical(identity, run_files)?;
                let seq = *batch_seq.get_or_insert_with(|| uploads.next_seq());
                let dir = identity
                    .folder()
                    .join(UPLOADS_DIR)
                    .join(format!("batch-{seq}"))
                    .join(index.to_string());
                let target = dir.join(&name);
                let write_target = target.clone();
                identity
                    .owner()
                    .blocking(move || write_staged_bytes(&dir, &write_target, &bytes))
                    .await
                    .map_err(|error| {
                        storage_io_error(identity, &error, "stage in-memory upload")
                    })?;
                resolved.push(target.to_string_lossy().into_owned());
            }
            ParsedInputFile::LocalPath { path, name } => {
                check_storage_not_critical(identity, run_files)?;
                let source = PathBuf::from(&path);
                let file_name = match name {
                    Some(explicit) => explicit,
                    None => {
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
                    }
                };
                let seq = *batch_seq.get_or_insert_with(|| uploads.next_seq());
                let dir = identity
                    .folder()
                    .join(UPLOADS_DIR)
                    .join(format!("batch-{seq}"))
                    .join(index.to_string());
                let target = dir.join(&file_name);
                let copy_target = target.clone();
                let copy_path = path.clone();
                let outcome = identity
                    .owner()
                    .blocking(move || copy_local_upload(&source, &dir, &copy_target))
                    .await;
                match outcome {
                    Ok(()) => resolved.push(target.to_string_lossy().into_owned()),
                    Err(LocalCopyError::Source(error)) => {
                        return Err(invalid(format!(
                            "could not read upload file `{copy_path}`: {error}"
                        )));
                    }
                    Err(LocalCopyError::Staging(error)) => {
                        return Err(storage_io_error(
                            identity,
                            &error,
                            "copy local upload into Run directory",
                        ));
                    }
                }
            }
        }
    }

    Ok(resolved)
}

enum LocalCopyError {
    Source(io::Error),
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
    file.flush()?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(partial, final_path)
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs under the Run owner's blocking policy"
)]
fn write_staged_bytes(dir: &Path, target: &Path, bytes: &[u8]) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let partial = dir.join(".staging.partial");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)?;
    file.write_all(bytes)?;
    file.flush()?;
    drop(file);
    std::fs::rename(&partial, target)
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs under the Run owner's blocking policy"
)]
fn copy_local_upload(source: &Path, dir: &Path, target: &Path) -> Result<(), LocalCopyError> {
    let metadata = std::fs::metadata(source).map_err(LocalCopyError::Source)?;
    if !metadata.is_file() {
        return Err(LocalCopyError::Source(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        )));
    }
    let mut reader = std::fs::File::open(source).map_err(LocalCopyError::Source)?;
    std::fs::create_dir_all(dir).map_err(LocalCopyError::Staging)?;
    let partial = dir.join(".staging.partial");
    let mut writer = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
        .map_err(LocalCopyError::Staging)?;
    if let Err(error) = io::copy(&mut reader, &mut writer) {
        let _ = std::fs::remove_file(&partial);
        return Err(LocalCopyError::Staging(error));
    }
    writer.flush().map_err(LocalCopyError::Staging)?;
    drop(writer);
    std::fs::rename(&partial, target).map_err(LocalCopyError::Staging)
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs under the Run owner's blocking policy"
)]
async fn cleanup_dir(identity: &RunIdentity, dir: PathBuf) {
    let _ = identity
        .owner()
        .blocking(move || std::fs::remove_dir_all(&dir))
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
        let err = parse_input_file(&input, true).expect_err("shared host must refuse local path");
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
            parse_input_file(&input, false).unwrap(),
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
        let err = parse_input_file(&input, false).expect_err("traversal name must be refused");
        assert_eq!(err.code(), "path_unsafe");
    }

    #[test]
    fn parse_input_file_rejects_ambiguous_or_empty_variants() {
        let empty = InputFile::default();
        assert_eq!(
            parse_input_file(&empty, false).unwrap_err().code(),
            "invalid_params"
        );
        let both = InputFile {
            upload_id: Some(UploadId("r1.upload-1".to_owned())),
            path: Some("/tmp/a.txt".to_owned()),
            ..InputFile::default()
        };
        assert_eq!(
            parse_input_file(&both, false).unwrap_err().code(),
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
            parse_input_file(&mem, true).unwrap(),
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
            parse_input_file(&uploaded, true).unwrap(),
            ParsedInputFile::Uploaded(UploadId("run-1.upload-1".to_owned()))
        );
    }
}
