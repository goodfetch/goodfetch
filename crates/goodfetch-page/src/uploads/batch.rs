//! Batch input-file parsing and staging for `locator.set_input_files` and
//! `file_chooser.set_files` (ADRs 0056, 0067, and 0085).

use std::path::PathBuf;

use data_encoding::BASE64;
use goodfetch_engine::CallError;
use goodfetch_engine::run_files::RunFiles;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_protocol::page::files::{InputFile, UploadId};
use tokio_util::sync::CancellationToken;

use super::fs::{
    LocalCopyError, StagedTarget, check_storage_not_critical, copy_local_upload, storage_io_error,
    write_staged_bytes,
};
use super::{RunUploads, StagedBatch, StagingDirGuard, UPLOADS_DIR, invalid, validate_file_name};

struct ActiveBatchDir {
    root: PathBuf,
    guard: StagingDirGuard,
}

/// Parsed, boundary-validated representation of one [`InputFile`].
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ParsedInputFile {
    Uploaded(UploadId),
    LocalPath { path: String, name: Option<String> },
    InMemory { name: String, bytes: Vec<u8> },
}

/// Parses and validates one [`InputFile`] at the RPC boundary, refusing
/// engine-local `path` inputs when `shared_host` is true before any filesystem
/// access (ADR 0056).
pub(super) fn parse_input_file(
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
                "uploading a file by a path on the engine's machine is refused on a Daemon with accounts, for a model, or in a Recipe: stream the file with `run.upload_file` or pass its bytes in memory",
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
    let mut reservation = uploads.start_batch();
    let new_entries = parsed
        .iter()
        .filter(|item| !matches!(item, ParsedInputFile::Uploaded(_)))
        .count();
    reservation.reserve_entries(new_entries)?;
    let mut active_dir: Option<ActiveBatchDir> = None;

    let stage_result: Result<(), CallError> = async {
        for (index, item) in parsed.into_iter().enumerate() {
            match item {
                ParsedInputFile::Uploaded(upload_id) => {
                    resolved.push(resolve_uploaded(identity, uploads, &upload_id)?);
                }
                ParsedInputFile::InMemory { name, bytes } => {
                    check_storage_not_critical(identity, run_files)?;
                    reservation.reserve_bytes(u64::try_from(bytes.len()).unwrap_or(u64::MAX))?;
                    let active = active_dir.get_or_insert_with(|| {
                        let root = batch_root_dir(identity, uploads.next_seq());
                        ActiveBatchDir {
                            guard: StagingDirGuard::new(root.clone()),
                            root,
                        }
                    });
                    let batch_root = active.root.clone();
                    let cancelled = active.guard.cancelled();
                    let dir = active.root.join(index.to_string());
                    let target = dir.join(&name);
                    let write_target = target.clone();
                    let write_name = name.clone();
                    identity
                        .owner()
                        .blocking(move || {
                            write_staged_bytes(
                                &StagedTarget {
                                    batch_root: &batch_root,
                                    dir: &dir,
                                    path: &write_target,
                                    final_name: &write_name,
                                    cancelled: &cancelled,
                                },
                                &bytes,
                            )
                        })
                        .await
                        .map_err(|error| {
                            storage_io_error(identity, &error, "stage in-memory upload")
                        })?;
                    resolved.push(target.to_string_lossy().into_owned());
                }
                ParsedInputFile::LocalPath { path, name } => {
                    check_storage_not_critical(identity, run_files)?;
                    let active = active_dir.get_or_insert_with(|| {
                        let root = batch_root_dir(identity, uploads.next_seq());
                        ActiveBatchDir {
                            guard: StagingDirGuard::new(root.clone()),
                            root,
                        }
                    });
                    let batch_root = active.root.clone();
                    let cancelled = active.guard.cancelled();
                    let dir = active.root.join(index.to_string());
                    let (staged_path, copied_bytes) =
                        stage_local_path(identity, uploads, batch_root, dir, path, name, cancelled)
                            .await?;
                    reservation.reserve_bytes(copied_bytes)?;
                    resolved.push(staged_path);
                }
            }
        }
        Ok(())
    }
    .await;

    if let Err(error) = stage_result {
        if let Some(active) = active_dir {
            active.guard.remove(identity).await;
        }
        reservation.release();
        return Err(error);
    }

    Ok(StagedBatch::new(
        resolved,
        active_dir.map(|active| active.guard),
        reservation,
    ))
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
    let Some(path) = uploads.lookup(upload_id) else {
        return Err(invalid(format!(
            "unknown upload `{}`: stage it with `run.upload_file` first",
            upload_id.0
        )));
    };
    Ok(path.to_string_lossy().into_owned())
}

async fn stage_local_path(
    identity: &RunIdentity,
    uploads: &RunUploads,
    batch_root: PathBuf,
    dir: PathBuf,
    path: String,
    name: Option<String>,
    cancelled: CancellationToken,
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
                &StagedTarget {
                    batch_root: &batch_root,
                    dir: &dir,
                    path: &copy_target,
                    final_name: &copy_name,
                    cancelled: &cancelled,
                },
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
