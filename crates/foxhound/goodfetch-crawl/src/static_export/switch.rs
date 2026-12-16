//! Whole-folder staging, switch, and ADR 0116 error translation for
//! `run.export_static` and `static_export.save_as` (#4867).
//!
//! Runs blocking filesystem operations on the engine's `TaskOwner::blocking`
//! policy, maps [`FolderError`] onto `path_not_writable`, `file_write_failed`
//! (pre-replacement vs post-replacement `replaced: true, durability:
//! "uncertain"` on `WriteSide::Program`), or `call_cancelled`, and extracts
//! metadata from a kept `GFSE` bundle.

use std::fs::File;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use goodfetch_engine::CallContext;
use goodfetch_engine::CallError;
use goodfetch_protocol::checkpoint::{
    FILE_WRITE_FAILED, FileWriteFailedDetails, PATH_NOT_WRITABLE, PathNotWritableDetails, WriteSide,
};
use goodfetch_protocol::connection::{CALL_CANCELLED, CallCancelledDetails, CancelledBy};
use goodfetch_saved_file::{
    FOLDER_BUNDLE_MAGIC, FolderError, PathShape, check_path, os_code, reason_of, unix_code,
    unpack_bundle_to_folder,
};
use sha2::{Digest as _, Sha256};

/// Summary extracted by scanning a kept `GFSE` bundle file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BundleSummary {
    /// Total bytes across all published files in the folder.
    pub(super) total_bytes: u64,
    /// Number of files contained in the bundle.
    pub(super) file_count: u64,
    /// Lowercase hex SHA-256 of `manifest.json` inside the bundle.
    pub(super) manifest_sha256: String,
}

/// Validates a destination folder path upfront before doing snapshot/rewrite
/// work so bad paths fail immediately without touching anything.
pub(super) async fn precheck_destination(
    context: &CallContext,
    path: &str,
    run_folder: &Path,
) -> Result<(), CallError> {
    let target = PathBuf::from(path);
    let check = context
        .engine()
        .owner()
        .blocking(move || precheck_destination_sync(&target))
        .await;
    check.map_err(|error| folder_call_error(error, path, run_folder))
}

fn precheck_destination_sync(target: &Path) -> Result<(), FolderError> {
    check_path(target, PathShape::SavePath).map_err(|issue| FolderError::Path {
        reason: "invalid_filename",
        os_code: None,
        message: format!("`{}` cannot be written: {issue}", target.display()),
        source: None,
    })?;
    if target.file_name().is_none() {
        return Err(FolderError::Path {
            reason: "invalid_filename",
            os_code: None,
            message: format!("`{}` names no folder", target.display()),
            source: None,
        });
    }
    match std::fs::symlink_metadata(target) {
        Ok(meta) if meta.file_type().is_symlink() => Err(FolderError::Path {
            reason: "not_a_directory",
            os_code: unix_code("ENOTDIR"),
            message: format!("`{}` is a symbolic link, not a folder", target.display()),
            source: None,
        }),
        Ok(meta) if !meta.is_dir() => Err(FolderError::Path {
            reason: "not_a_directory",
            os_code: unix_code("ENOTDIR"),
            message: format!("`{}` is a file, not a folder", target.display()),
            source: None,
        }),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            let reason = reason_of(error.kind());
            let code = error.raw_os_error().and_then(os_code);
            let message = format!("could not inspect the target folder: {error}");
            if goodfetch_saved_file::blames_path(reason) {
                Err(FolderError::Path {
                    reason,
                    os_code: code,
                    message,
                    source: Some(error),
                })
            } else {
                Err(FolderError::Storage {
                    reason,
                    os_code: code,
                    message,
                    source: Some(error),
                })
            }
        }
    }
}

/// Unpacks a kept `GFSE` bundle file at `bundle_path` into `target_path` on an
/// Attached engine using [`goodfetch_saved_file::unpack_bundle_to_folder`].
pub(super) async fn switch_bundle_to_path(
    context: &CallContext,
    bundle_path: PathBuf,
    target_path: &str,
    run_folder: &Path,
) -> Result<(), CallError> {
    let owner = Arc::clone(context.engine().owner());
    let token = context.child_cancellation();
    let target = PathBuf::from(target_path);
    owner
        .blocking(move || {
            switch_bundle_to_path_sync(&bundle_path, &target, &|| token.is_cancelled())
        })
        .await
        .map_err(|error| folder_call_error(error, target_path, run_folder))
}

#[expect(
    clippy::disallowed_methods,
    reason = "blocking filesystem helper runs exclusively inside TaskOwner::blocking"
)]
fn switch_bundle_to_path_sync(
    bundle_path: &Path,
    target: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), FolderError> {
    let mut file = File::open(bundle_path).map_err(|error| FolderError::InvalidBundle {
        message: format!("could not open kept static export bundle: {error}"),
    })?;
    unpack_bundle_to_folder(&mut file, target, cancelled)
}

/// Inspects a kept `GFSE` bundle file to verify it is a static export bundle
/// and extract `(total_bytes, file_count, manifest_sha256)`.
pub(super) async fn summarize_bundle(
    context: &CallContext,
    bundle_path: PathBuf,
) -> io::Result<Option<BundleSummary>> {
    context
        .engine()
        .owner()
        .blocking(move || summarize_bundle_sync(&bundle_path))
        .await
}

#[expect(
    clippy::disallowed_methods,
    reason = "blocking filesystem helper runs exclusively inside TaskOwner::blocking"
)]
fn summarize_bundle_sync(bundle_path: &Path) -> io::Result<Option<BundleSummary>> {
    let mut file = File::open(bundle_path)?;
    let mut magic = [0_u8; 6];
    if file.read_exact(&mut magic).is_err() || &magic != FOLDER_BUNDLE_MAGIC {
        return Ok(None);
    }

    let mut total_bytes: u64 = 0;
    let mut file_count: u64 = 0;
    let mut manifest_sha256: Option<String> = None;

    loop {
        let mut len_buf = [0_u8; 4];
        file.read_exact(&mut len_buf)?;
        let path_len = usize::try_from(u32::from_be_bytes(len_buf)).unwrap_or(usize::MAX);
        if path_len == 0 {
            break;
        }
        if path_len > 4096 {
            return Ok(None);
        }
        let mut path_bytes = vec![0_u8; path_len];
        file.read_exact(&mut path_bytes)?;
        let Ok(rel_path) = String::from_utf8(path_bytes) else {
            return Ok(None);
        };

        let mut body_len_buf = [0_u8; 8];
        file.read_exact(&mut body_len_buf)?;
        let body_len = u64::from_be_bytes(body_len_buf);
        total_bytes = total_bytes.saturating_add(body_len);
        file_count = file_count.saturating_add(1);

        if rel_path == "manifest.json" {
            let mut hasher = Sha256::new();
            let mut limited = (&mut file).take(body_len);
            let mut buf = [0_u8; 16 * 1024];
            let mut read_total: u64 = 0;
            loop {
                let n = limited.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                read_total += u64::try_from(n).unwrap_or(u64::MAX);
            }
            if read_total != body_len {
                return Ok(None);
            }
            manifest_sha256 = Some(data_encoding::HEXLOWER.encode(&hasher.finalize()));
        } else {
            let skipped = io::copy(&mut (&mut file).take(body_len), &mut io::sink())?;
            if skipped != body_len {
                return Ok(None);
            }
        }
    }

    let Some(manifest_sha256) = manifest_sha256 else {
        return Ok(None);
    };
    Ok(Some(BundleSummary {
        total_bytes,
        file_count,
        manifest_sha256,
    }))
}

/// Maps a [`FolderError`] onto ADR 0116's typed `CallError`s.
pub(super) fn folder_call_error(error: FolderError, path: &str, run_folder: &Path) -> CallError {
    match error {
        FolderError::Path {
            reason,
            os_code,
            message,
            ..
        } => CallError::new(
            &PATH_NOT_WRITABLE,
            format!("The path `{path}` cannot be written ({message}); nothing was written there."),
            &PathNotWritableDetails {
                reason: reason.to_owned(),
                os_code: os_code.map(str::to_owned),
                path: path.to_owned(),
                fix: folder_path_fix(reason).to_owned(),
            },
        ),
        FolderError::Storage {
            reason,
            os_code,
            message,
            ..
        } => CallError::new(
            &FILE_WRITE_FAILED,
            format!(
                "The static folder could not be written at `{path}` ({message}); the path holds what it held before. Free space there, then call `saveAs` again: the engine still keeps the export."
            ),
            &FileWriteFailedDetails::before_replacement(
                reason,
                os_code.map(str::to_owned),
                Some(path.to_owned()),
                WriteSide::Program,
            ),
        ),
        FolderError::ReplacedDurabilityUncertain {
            reason,
            os_code,
            message,
            ..
        } => CallError::new(
            &FILE_WRITE_FAILED,
            format!(
                "The static folder replaced `{path}`, but synchronizing its parent folder failed ({message}); survival of a power cut is not confirmed, and a later writer may have changed that path since. Inspect `{path}` or issue an explicit new `saveAs` call."
            ),
            &FileWriteFailedDetails::after_replacement(
                reason,
                os_code.map(str::to_owned),
                Some(path.to_owned()),
                WriteSide::Program,
            ),
        ),
        FolderError::InvalidBundle { message } => CallError::new(
            &FILE_WRITE_FAILED,
            format!(
                "The kept static export bundle could not be read where the engine keeps it ({message}); check the storage where the engine keeps its Runs."
            ),
            &FileWriteFailedDetails::before_replacement(
                "other",
                None,
                Some(run_folder.display().to_string()),
                WriteSide::Engine,
            ),
        ),
        FolderError::Cancelled => CallError::new(
            &CALL_CANCELLED,
            "The call was cancelled by its Client.",
            &CallCancelledDetails {
                by: CancelledBy::Client,
                closed: None,
                person: None,
            },
        ),
    }
}

fn folder_path_fix(reason: &str) -> &'static str {
    match reason {
        "not_a_directory" => {
            "Give a folder path whose target and parent folders are folders, not files or links."
        }
        "invalid_filename" => "Give a folder path this filesystem accepts.",
        "file_too_large" => "Give a path on a filesystem that holds a folder this size.",
        _ => "Give a folder path in a parent folder this user can write.",
    }
}
