//! Deterministic Run trace ZIP and synthesized `trace.har` archive packaging
//! (ADR 0031, ADR 0122).

use std::io::{Cursor, Write as _};
use std::path::{Path, PathBuf};

use goodfetch_protocol::run::RunId;
use goodfetch_protocol::run_trace::RunTrace;

use crate::governor::Governor;
use crate::run_files::{self, KeepError};
use crate::run_trace;

/// Collects every regular file under `dir`, returning `(relative_posix_path, path)`.
#[expect(
    clippy::disallowed_methods,
    reason = "runs on the Runs TaskOwner blocking policy"
)]
fn collect_trace_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_trace_files(root, &path, out)?;
        } else if file_type.is_file() {
            let relative = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            out.push((relative, path));
        }
    }
    Ok(())
}

/// Packages `<folder>/trace/` into a deterministic ZIP stored atomically under
/// `<folder>/trace-copies/<sha256>`, or returns `Ok(None)` when no trace files exist.
#[expect(
    clippy::disallowed_methods,
    reason = "runs on the Runs TaskOwner blocking policy"
)]
pub(super) fn build_trace_copy(
    folder: &Path,
    run_id: &RunId,
    governor: &Governor,
) -> Result<Option<RunTrace>, KeepError> {
    let trace_dir = folder.join("trace");
    let mut files = Vec::new();
    collect_trace_files(&trace_dir, &trace_dir, &mut files)
        .map_err(|error| KeepError::io(&error, "read the Run trace folder"))?;
    let synthesized_har = run_trace::har::build_har(folder)
        .map_err(|error| KeepError::io(&error, "synthesize trace.har from the Run trace"))?;
    if files.is_empty() && synthesized_har.is_none() {
        return Ok(None);
    }
    if governor
        .storage_at(folder)
        .is_some_and(|filesystem| filesystem.is_critical())
    {
        return Err(KeepError::Storage {
            reason: "storage_full",
            os_code: None,
            message: format!(
                "the filesystem of `{}` is at the critical storage level",
                folder.display()
            ),
        });
    }
    files.sort_by(|(left, _), (right, _)| left.cmp(right));
    let has_har = files.iter().any(|(name, _)| name == "trace.har");
    let mut buffer = Cursor::new(Vec::new());
    {
        let mut archive = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .last_modified_time(zip::DateTime::default());
        for (name, path) in files {
            let bytes = std::fs::read(&path)
                .map_err(|error| KeepError::io(&error, "read a Run trace file"))?;
            archive
                .start_file(name, options)
                .map_err(|error| KeepError::Storage {
                    reason: "other",
                    os_code: None,
                    message: format!("could not write the Run trace archive: {error}"),
                })?;
            archive
                .write_all(&bytes)
                .map_err(|error| KeepError::io(&error, "write the Run trace archive"))?;
        }
        if !has_har && let Some(har_bytes) = synthesized_har {
            archive
                .start_file("trace.har", options)
                .map_err(|error| KeepError::Storage {
                    reason: "other",
                    os_code: None,
                    message: format!(
                        "could not write trace.har into the Run trace archive: {error}"
                    ),
                })?;
            archive.write_all(&har_bytes).map_err(|error| {
                KeepError::io(&error, "write trace.har into the Run trace archive")
            })?;
        }
        archive.finish().map_err(|error| KeepError::Storage {
            reason: "other",
            os_code: None,
            message: format!("could not finish the Run trace archive: {error}"),
        })?;
    }
    let bytes = buffer.into_inner();
    let mut cursor = Cursor::new(bytes);
    let (digest, size) = run_files::store_trace(folder, &mut cursor)
        .map_err(|error| KeepError::io(&error, "write the Run trace copy in the Run's folder"))?;
    let location = run_files::trace_copy_file(folder, &digest)
        .expect("invariant: store_trace returns a lowercase hex SHA-256")
        .display()
        .to_string();
    Ok(Some(RunTrace {
        run_id: run_id.clone(),
        location,
        size,
        digest,
    }))
}
