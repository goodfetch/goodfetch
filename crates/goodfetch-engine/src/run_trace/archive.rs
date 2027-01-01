//! Registered `run-trace` archive contract encoder, verifier, and Timeline
//! reader (ADRs 0031, 0066, 0102 and 0116).
//!
//! Every `run.trace` copy packages a versioned `manifest.json` (`run-trace`
//! format in `goodfetch-protocol::formats::RUN_TRACE`) alongside the Run's
//! masked trace files, declared gaps, optional `no_trace` mark, and synthesized
//! `trace.har`. Reading an archive verifies `format_version` BEFORE full
//! decoding (refusing newer or incompatible versions with
//! `format_version_unsupported`), verifies capture-time masking provenance and
//! every member's size and SHA-256 digest, and reads the Timeline and step
//! artifacts through the same shared core as direct Run-folder reads.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, BufRead as _, BufReader, Cursor, Read as _, Write as _};
use std::path::{Path, PathBuf};

use data_encoding::HEXLOWER;
use goodfetch_protocol::formats::{Compatibility, RUN_TRACE};
use goodfetch_protocol::run::{RUN_STATE_UNAVAILABLE, RunDetails, RunId};
use goodfetch_protocol::run_trace::{
    NoTraceMark, RUN_TRACE_FORMAT_VERSION, RunTimelineResult, RunTraceManifest, TimelineKind,
    TraceArchiveFile, TraceGap, TraceMasking, TraceMaskingStatus, TraceSegmentEntry,
};
use sha2::{Digest as _, Sha256};
use zip::ZipArchive;

use super::TraceStopped;
use super::index::{TraceMaskEntry, TraceMetaRecord};
use super::segments::{TimelineRecord, parse_segment_id};
use super::timeline::{
    RequestLogReader, SegmentSource, TimelineCoreArgs, parse_handle,
    read_step_artifact_from_reader, read_timeline_core,
};
use crate::call_error::{CallError, format_refusal};
use crate::mask::Redaction;

/// Filename of the registered `run-trace` contract manifest inside every trace
/// ZIP archive.
pub const TRACE_MANIFEST_FILE: &str = "manifest.json";

/// Upper bound on `manifest.json` size accepted when reading an untrusted
/// archive (16 MiB).
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;

/// Masking scope label recorded in `trace_mask_map` for capture-masked files.
pub const MASK_SCOPE_KEPT_OUTPUT: &str = "kept_output";

/// Masking scope label recorded in `trace_mask_map` when `security.redaction`
/// was switched off for the Run.
pub const MASK_SCOPE_UNMASKED: &str = "unmasked";

/// Failure reading, verifying, or building a registered `run-trace` archive or
/// verifying durable capture-time masking for a Run's trace.
#[derive(Debug, thiserror::Error)]
pub enum TraceArchiveError {
    /// The archive's `manifest.json` declares a `format_version` this engine
    /// cannot read (ADRs 0030 and 0066).
    #[error("unsupported run-trace format version {found}")]
    UnsupportedVersion {
        /// Version text found in `manifest.json`.
        found: String,
        /// Compatibility verdict from `RUN_TRACE.rule`.
        compatibility: Compatibility,
    },
    /// Durable capture-time masking cannot be verified (missing mask mapping,
    /// missing/mismatched digest, unmapped file on disk, or `security.redaction = false`).
    #[error("trace masking cannot be verified: {reason}")]
    MaskingUnverified {
        /// Human-readable reason explaining why masking could not be verified.
        reason: String,
    },
    /// The ZIP archive, `manifest.json`, or member integrity check is invalid.
    #[error("malformed run-trace archive: {reason}")]
    Malformed {
        /// Human-readable description of the contract violation.
        reason: String,
    },
    /// Underlying filesystem or stream I/O failure.
    #[error("trace archive I/O error: {0}")]
    Io(#[from] io::Error),
}

impl TraceArchiveError {
    /// Converts this archive or masking failure into its catalog [`CallError`]:
    /// `format_version_unsupported` for version refusals and
    /// `run_state_unavailable` for unverified masking or malformed archives.
    #[must_use]
    pub fn to_call_error(&self, run_id: &RunId, path: Option<&Path>) -> CallError {
        match self {
            Self::UnsupportedVersion {
                found,
                compatibility,
            } => format_refusal(&RUN_TRACE, found, *compatibility),
            Self::MaskingUnverified { reason } | Self::Malformed { reason } => CallError::new(
                &RUN_STATE_UNAVAILABLE,
                format!("The trace of the Run `{run_id}` cannot be delivered: {reason}"),
                &RunDetails {
                    run_id: run_id.clone(),
                    path: path.map(|p| p.display().to_string()),
                },
            ),
            Self::Io(error) => CallError::new(
                &RUN_STATE_UNAVAILABLE,
                format!("The trace of the Run `{run_id}` could not be read: {error}"),
                &RunDetails {
                    run_id: run_id.clone(),
                    path: path.map(|p| p.display().to_string()),
                },
            ),
        }
    }
}

/// Computes the canonical SHA-256 hex digest over sorted `(path, sha256, bytes)`
/// tuples, used for both `trace_meta.mask_map_digest` and
/// `RunTraceManifest.masking.mapping_digest`.
#[must_use]
pub fn canonical_mapping_digest<'a>(
    entries: impl IntoIterator<Item = (&'a str, &'a str, u64)>,
) -> String {
    let mut rows: Vec<(&'a str, &'a str, u64)> = entries.into_iter().collect();
    rows.sort_by(|left, right| left.0.cmp(right.0));
    let mut hasher = Sha256::new();
    for (path, sha256, bytes) in rows {
        hasher.update(path.as_bytes());
        hasher.update([0]);
        hasher.update(sha256.as_bytes());
        hasher.update([0]);
        hasher.update(bytes.to_string().as_bytes());
        hasher.update(b"\n");
    }
    HEXLOWER.encode(&hasher.finalize())
}

/// Computes [`canonical_mapping_digest`] over a slice of [`TraceMaskEntry`].
#[must_use]
pub fn mapping_digest_for_entries(entries: &[TraceMaskEntry]) -> String {
    canonical_mapping_digest(
        entries
            .iter()
            .map(|entry| (entry.path.as_str(), entry.sha256.as_str(), entry.bytes)),
    )
}

/// Computes [`canonical_mapping_digest`] over a slice of [`TraceArchiveFile`].
#[must_use]
pub fn mapping_digest_for_files(files: &[TraceArchiveFile]) -> String {
    canonical_mapping_digest(
        files
            .iter()
            .map(|file| (file.path.as_str(), file.digest.as_str(), file.size)),
    )
}

/// Returns whether a relative POSIX file path under `trace/` may hold masked
/// Run evidence and therefore MUST carry a durable `trace_mask_map` attestation
/// after restart.
///
/// Only fixed non-secret engine metadata files (`stopped.json`, `calls.jsonl`,
/// `cdp-commands.jsonl`, `manifest.json`) and hidden `.partial` temporary files
/// are excluded; every other file (including unknown files) requires an entry
/// so verification fails closed.
#[must_use]
pub fn is_secret_bearing_trace_file(relative_posix_path: &str) -> bool {
    if relative_posix_path.is_empty()
        || relative_posix_path
            .split('/')
            .any(|segment| segment.starts_with('.'))
    {
        return false;
    }
    !matches!(
        relative_posix_path,
        "stopped.json" | "calls.jsonl" | "cdp-commands.jsonl" | TRACE_MANIFEST_FILE
    )
}

/// Computes the lowercase SHA-256 hex digest and exact byte length of a file on
/// disk by streaming in 64 KiB chunks.
#[expect(
    clippy::disallowed_methods,
    reason = "runs under the engine or Run writer blocking policy"
)]
fn hash_file(path: &Path) -> io::Result<(String, u64)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut size: u64 = 0;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size = size.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
    }
    Ok((HEXLOWER.encode(&hasher.finalize()), size))
}

/// Recursively collects regular files under `dir` as sorted
/// `(relative_posix_path, absolute_path)` pairs.
#[expect(
    clippy::disallowed_methods,
    reason = "runs under the engine or Run writer blocking policy"
)]
pub fn collect_trace_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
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
    out.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(())
}

/// Scans `<run_folder>/trace/` and builds sorted [`TraceMaskEntry`] rows for
/// every secret-bearing regular file currently on disk.
///
/// # Errors
///
/// Returns an I/O error if listing or hashing a trace file fails.
pub fn collect_mask_map_entries(
    run_folder: &Path,
    redaction_enabled: bool,
) -> io::Result<Vec<TraceMaskEntry>> {
    let trace_dir = run_folder.join("trace");
    let mut files = Vec::new();
    collect_trace_files(&trace_dir, &trace_dir, &mut files)?;
    let (masking_status, scope) = if redaction_enabled {
        (
            TraceMaskingStatus::CaptureMasked,
            MASK_SCOPE_KEPT_OUTPUT.to_owned(),
        )
    } else {
        (
            TraceMaskingStatus::UnmaskedRaw,
            MASK_SCOPE_UNMASKED.to_owned(),
        )
    };
    let mut entries = Vec::new();
    for (relative, path) in files {
        if !is_secret_bearing_trace_file(&relative) {
            continue;
        }
        let (sha256, bytes) = hash_file(&path)?;
        entries.push(TraceMaskEntry {
            path: relative,
            masking_status,
            sha256,
            bytes,
            scope: scope.clone(),
        });
    }
    entries.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(entries)
}

/// Durable masking state read from either a live Run or committed `run.sqlite`
/// prior to serving any trace bytes or Timeline steps.
#[derive(Clone, Debug)]
pub struct RunTraceMaskingState {
    /// Active redaction setting if the Run is currently live in this engine;
    /// `None` once the Run ended or after an engine restart.
    pub live_redaction: Option<Redaction>,
    /// Whether the Run's committed lifecycle is no longer `running`
    /// (`finished`, `stopped`, `paused`, `failed`).
    pub lifecycle_ended: bool,
    /// Committed `trace_meta` row, if present.
    pub meta: Option<TraceMetaRecord>,
    /// Committed `trace_mask_map` rows.
    pub mask_map: Vec<TraceMaskEntry>,
}

/// Fails closed unless the Run's trace on disk is proven capture-masked
/// (`security.redaction = true`) and, after Run end or restart, every
/// secret-bearing regular file under `<run_folder>/trace/` matches a durable
/// `trace_mask_map` attestation and `trace_meta.mask_map_digest`.
///
/// # Errors
///
/// Returns [`TraceArchiveError::MaskingUnverified`] if durable masking cannot
/// be verified, or [`TraceArchiveError::Io`] if reading the trace directory
/// fails unexpectedly.
pub fn verify_run_trace_masking(
    run_folder: &Path,
    state: &RunTraceMaskingState,
) -> Result<(), TraceArchiveError> {
    if let Some(redaction) = state.live_redaction {
        return match redaction {
            Redaction::On => Ok(()),
            Redaction::Off => Err(TraceArchiveError::MaskingUnverified {
                reason: "security.redaction is disabled for this Run".to_owned(),
            }),
        };
    }

    let Some(meta) = &state.meta else {
        return Err(TraceArchiveError::MaskingUnverified {
            reason: "durable trace masking metadata (`trace_meta`) is missing after restart"
                .to_owned(),
        });
    };
    if !meta.redaction_enabled {
        return Err(TraceArchiveError::MaskingUnverified {
            reason:
                "the Run ran with security.redaction disabled and its trace is not proven masked"
                    .to_owned(),
        });
    }

    let trace_dir = run_folder.join("trace");
    let mut disk_files = Vec::new();
    collect_trace_files(&trace_dir, &trace_dir, &mut disk_files)?;
    let secret_files: Vec<(String, PathBuf)> = disk_files
        .into_iter()
        .filter(|(rel, _)| is_secret_bearing_trace_file(rel))
        .collect();

    // Uncleanly crashed mid-Run (`lifecycle == running`): `trace_meta` was
    // recorded at start with `redaction_enabled = true`; end-of-Run
    // `trace_mask_map` has not yet been written unless a prior epoch ended.
    if !state.lifecycle_ended {
        for entry in &state.mask_map {
            if entry.masking_status != TraceMaskingStatus::CaptureMasked {
                return Err(TraceArchiveError::MaskingUnverified {
                    reason: format!(
                        "trace file `{}` is recorded as `{}` rather than `capture_masked`",
                        entry.path,
                        entry.masking_status.as_str()
                    ),
                });
            }
        }
        return Ok(());
    }

    let Some(expected_digest) = meta.mask_map_digest.as_deref() else {
        return Err(TraceArchiveError::MaskingUnverified {
            reason: "durable trace mask-mapping digest is missing after restart".to_owned(),
        });
    };
    let actual_digest = mapping_digest_for_entries(&state.mask_map);
    if actual_digest != expected_digest {
        return Err(TraceArchiveError::MaskingUnverified {
            reason: "durable trace mask-mapping digest does not match `trace_mask_map`".to_owned(),
        });
    }

    let mut mapped: BTreeMap<&str, &TraceMaskEntry> = BTreeMap::new();
    for entry in &state.mask_map {
        if entry.masking_status != TraceMaskingStatus::CaptureMasked {
            return Err(TraceArchiveError::MaskingUnverified {
                reason: format!(
                    "trace file `{}` is recorded as `{}` rather than `capture_masked`",
                    entry.path,
                    entry.masking_status.as_str()
                ),
            });
        }
        mapped.insert(entry.path.as_str(), entry);
    }

    for (relative, path) in &secret_files {
        let Some(entry) = mapped.remove(relative.as_str()) else {
            return Err(TraceArchiveError::MaskingUnverified {
                reason: format!(
                    "missing durable mask mapping for trace file `trace/{relative}` after restart"
                ),
            });
        };
        let (actual_sha256, actual_bytes) = hash_file(path)?;
        if actual_bytes != entry.bytes || actual_sha256 != entry.sha256 {
            return Err(TraceArchiveError::MaskingUnverified {
                reason: format!(
                    "trace file `trace/{relative}` no longer matches its attested mask-mapping digest"
                ),
            });
        }
    }

    if let Some((missing_path, _)) = mapped.into_iter().next() {
        return Err(TraceArchiveError::MaskingUnverified {
            reason: format!(
                "attested trace file `trace/{missing_path}` is missing from disk after restart"
            ),
        });
    }

    Ok(())
}

/// Validates that an archive member path is a clean relative POSIX path with no
/// traversal, leading slash, backslash, or NUL byte.
fn is_safe_archive_path(path: &str) -> bool {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') || path.contains('\0') {
        return false;
    }
    path.split('/')
        .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// Summarizes one `segment-NNNNNN.jsonl` member's bytes into its
/// [`TraceSegmentEntry`] manifest row.
fn summarize_segment_bytes(
    segment_id: u64,
    file: String,
    bytes: &[u8],
    digest: String,
) -> Option<TraceSegmentEntry> {
    let mut first_seq: Option<u64> = None;
    let mut last_seq: u64 = 0;
    let mut entry_count: u64 = 0;
    let mut has_frames = false;
    for line in BufReader::new(Cursor::new(bytes)).lines() {
        let Ok(line) = line else {
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<TimelineRecord>(&line) else {
            continue;
        };
        first_seq = Some(first_seq.map_or(record.seq, |cur| cur.min(record.seq)));
        last_seq = last_seq.max(record.seq);
        entry_count = entry_count.saturating_add(1);
        if record.kind == TimelineKind::Frame || record.frame.is_some() {
            has_frames = true;
        }
    }
    let first_seq = first_seq?;
    Some(TraceSegmentEntry {
        segment_id,
        file,
        first_seq,
        last_seq,
        entry_count,
        bytes: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
        digest,
        has_frames,
    })
}

/// Inputs for building one deterministic registered `run-trace` ZIP archive.
pub struct ArchiveBuildInput {
    /// Owning Run ID.
    pub run_id: RunId,
    /// Whether the Run had ended when this archive was produced.
    pub ended: bool,
    /// Whether this archive carries only required Plan evidence (`plan.json`).
    pub plan_only: bool,
    /// Capture-time masking status of the archived evidence.
    pub masking_status: TraceMaskingStatus,
    /// Whether `security.redaction` was enabled across the Run.
    pub redaction_enabled: bool,
    /// Normalized declared Timeline gaps.
    pub gaps: Vec<TraceGap>,
    /// Optional `no_trace` stop mark.
    pub no_trace: Option<NoTraceMark>,
    /// Archive-relative member `(path, bytes)` pairs (excluding `manifest.json`).
    pub members: Vec<(String, Vec<u8>)>,
}

/// Encodes one deterministic registered `run-trace` ZIP archive (`manifest.json`
/// plus sorted member files) and returns `(zip_bytes, manifest)`.
///
/// # Errors
///
/// Returns [`TraceArchiveError::Malformed`] if member paths are unsafe or
/// duplicated, or [`TraceArchiveError::Io`] if serialization fails.
pub fn build_trace_archive(
    input: ArchiveBuildInput,
) -> Result<(Vec<u8>, RunTraceManifest), TraceArchiveError> {
    let ArchiveBuildInput {
        run_id,
        ended,
        plan_only,
        masking_status,
        redaction_enabled,
        gaps,
        no_trace,
        mut members,
    } = input;

    let normalized_gaps = if plan_only {
        Vec::new()
    } else {
        super::normalize_gaps(gaps)
    };
    let has_gaps_file = members.iter().any(|(name, _)| name == "gaps.json");
    if !plan_only && !has_gaps_file && !normalized_gaps.is_empty() {
        let gaps_bytes = serde_json::to_vec_pretty(&normalized_gaps).map_err(io::Error::other)?;
        members.push(("gaps.json".to_owned(), gaps_bytes));
    }

    members.sort_by(|left, right| left.0.cmp(&right.0));
    let mut seen = BTreeSet::new();
    let mut files = Vec::with_capacity(members.len());
    let mut segments = Vec::new();
    let mut har_file = None;
    let mut requests_file = None;

    for (path, bytes) in &members {
        if path == TRACE_MANIFEST_FILE || !is_safe_archive_path(path) {
            return Err(TraceArchiveError::Malformed {
                reason: format!("invalid trace archive member path `{path}`"),
            });
        }
        if !seen.insert(path.as_str()) {
            return Err(TraceArchiveError::Malformed {
                reason: format!("duplicate trace archive member path `{path}`"),
            });
        }
        let digest = HEXLOWER.encode(&Sha256::digest(bytes));
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        files.push(TraceArchiveFile {
            path: path.clone(),
            size,
            digest: digest.clone(),
        });
        if path == "trace.har" {
            har_file = Some(path.clone());
        } else if path == "requests.jsonl" {
            requests_file = Some(path.clone());
        } else if !plan_only
            && let Some(segment_id) = parse_segment_id(path)
            && segment_id > 0
            && let Some(seg) = summarize_segment_bytes(segment_id, path.clone(), bytes, digest)
        {
            segments.push(seg);
        }
    }
    segments.sort_by_key(|seg| seg.segment_id);

    let mapping_digest = (masking_status == TraceMaskingStatus::CaptureMasked && redaction_enabled)
        .then(|| mapping_digest_for_files(&files));

    let manifest = RunTraceManifest {
        format_version: RUN_TRACE_FORMAT_VERSION,
        run_id,
        masking: TraceMasking {
            status: masking_status,
            redaction_enabled,
            mapping_digest,
        },
        ended,
        plan_only,
        segments,
        files,
        gaps: normalized_gaps,
        no_trace,
        har_file,
        requests_file,
    };

    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(io::Error::other)?;
    let mut buffer = Cursor::new(Vec::new());
    {
        let mut archive = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .last_modified_time(zip::DateTime::default());
        archive
            .start_file(TRACE_MANIFEST_FILE, options)
            .map_err(|error| TraceArchiveError::Malformed {
                reason: format!("could not write `{TRACE_MANIFEST_FILE}`: {error}"),
            })?;
        archive.write_all(&manifest_bytes)?;
        for (path, bytes) in members {
            archive
                .start_file(path, options)
                .map_err(|error| TraceArchiveError::Malformed {
                    reason: format!("could not write trace archive member: {error}"),
                })?;
            archive.write_all(&bytes)?;
        }
        archive
            .finish()
            .map_err(|error| TraceArchiveError::Malformed {
                reason: format!("could not finish trace archive: {error}"),
            })?;
    }
    Ok((buffer.into_inner(), manifest))
}

/// Verified, opened registered `run-trace` archive held in memory.
struct VerifiedArchive {
    manifest: RunTraceManifest,
    members: BTreeMap<String, Vec<u8>>,
}

/// Verifies `manifest.json` version (before full decode), masking provenance,
/// and every member's size and SHA-256 digest in `bytes`.
fn verify_and_open_archive(
    bytes: &[u8],
    expected_run_id: Option<&RunId>,
) -> Result<VerifiedArchive, TraceArchiveError> {
    let mut archive =
        ZipArchive::new(Cursor::new(bytes)).map_err(|error| TraceArchiveError::Malformed {
            reason: format!("trace archive is not a valid ZIP: {error}"),
        })?;

    // Check member path safety and uniqueness across the entire ZIP first.
    let mut seen_names = BTreeSet::new();
    let mut has_manifest = false;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|error| TraceArchiveError::Malformed {
                reason: format!("could not inspect archive member #{index}: {error}"),
            })?;
        let name = entry
            .name()
            .map_err(|error| TraceArchiveError::Malformed {
                reason: format!("invalid archive member name at #{index}: {error}"),
            })?
            .into_owned();
        if !is_safe_archive_path(&name) {
            return Err(TraceArchiveError::Malformed {
                reason: format!("unsafe archive member path `{name}`"),
            });
        }
        if !seen_names.insert(name.clone()) {
            return Err(TraceArchiveError::Malformed {
                reason: format!("duplicate archive member `{name}`"),
            });
        }
        if name == TRACE_MANIFEST_FILE {
            has_manifest = true;
        }
    }
    if !has_manifest {
        return Err(TraceArchiveError::Malformed {
            reason: format!("trace archive is missing `{TRACE_MANIFEST_FILE}`"),
        });
    }

    let manifest_bytes = {
        let entry =
            archive
                .by_name(TRACE_MANIFEST_FILE)
                .map_err(|error| TraceArchiveError::Malformed {
                    reason: format!("could not read `{TRACE_MANIFEST_FILE}`: {error}"),
                })?;
        let mut buf = Vec::new();
        entry
            .take(MAX_MANIFEST_BYTES.saturating_add(1))
            .read_to_end(&mut buf)?;
        if u64::try_from(buf.len()).unwrap_or(u64::MAX) > MAX_MANIFEST_BYTES {
            return Err(TraceArchiveError::Malformed {
                reason: format!("`{TRACE_MANIFEST_FILE}` exceeds maximum allowed size"),
            });
        }
        buf
    };

    // ADR 0030 / 0066: settle `format_version` BEFORE full manifest decode so
    // newer versions with extra fields still refuse with
    // `format_version_unsupported`.
    let found_version = RunTraceManifest::version_of(&manifest_bytes).map_err(|error| {
        TraceArchiveError::Malformed {
            reason: format!("`{TRACE_MANIFEST_FILE}` lacks a valid `format_version`: {error}"),
        }
    })?;
    let compatibility = RUN_TRACE
        .rule
        .compatibility(found_version, RUN_TRACE.version);
    if compatibility != Compatibility::Compatible {
        return Err(TraceArchiveError::UnsupportedVersion {
            found: found_version.to_string(),
            compatibility,
        });
    }

    let manifest: RunTraceManifest =
        serde_json::from_slice(&manifest_bytes).map_err(|error| TraceArchiveError::Malformed {
            reason: format!("`{TRACE_MANIFEST_FILE}` is malformed: {error}"),
        })?;

    if let Some(expected) = expected_run_id
        && &manifest.run_id != expected
    {
        return Err(TraceArchiveError::Malformed {
            reason: format!(
                "trace archive belongs to Run `{}` rather than `{expected}`",
                manifest.run_id
            ),
        });
    }

    if manifest.masking.status != TraceMaskingStatus::CaptureMasked
        || !manifest.masking.redaction_enabled
    {
        return Err(TraceArchiveError::MaskingUnverified {
            reason: "trace archive manifest is not attested as capture-masked".to_owned(),
        });
    }
    let expected_mapping = mapping_digest_for_files(&manifest.files);
    if manifest.masking.mapping_digest.as_deref() != Some(expected_mapping.as_str()) {
        return Err(TraceArchiveError::MaskingUnverified {
            reason: "trace archive mask-mapping digest is missing or does not match `files`"
                .to_owned(),
        });
    }

    let non_manifest_count = seen_names.len().saturating_sub(1);
    if non_manifest_count != manifest.files.len() {
        return Err(TraceArchiveError::Malformed {
            reason: format!(
                "trace archive lists {} files in `{TRACE_MANIFEST_FILE}` but holds {non_manifest_count} members",
                manifest.files.len()
            ),
        });
    }

    let mut members = BTreeMap::new();
    for declared in &manifest.files {
        if !is_safe_archive_path(&declared.path) || declared.path == TRACE_MANIFEST_FILE {
            return Err(TraceArchiveError::Malformed {
                reason: format!("invalid declared file path `{}`", declared.path),
            });
        }
        let entry =
            archive
                .by_name(&declared.path)
                .map_err(|error| TraceArchiveError::Malformed {
                    reason: format!("declared member `{}` is missing: {error}", declared.path),
                })?;
        let mut data = Vec::with_capacity(usize::try_from(declared.size).unwrap_or(0));
        entry
            .take(declared.size.saturating_add(1))
            .read_to_end(&mut data)?;
        let actual_size = u64::try_from(data.len()).unwrap_or(u64::MAX);
        if actual_size != declared.size {
            return Err(TraceArchiveError::Malformed {
                reason: format!(
                    "member `{}` size mismatch: declared {}, found {actual_size}",
                    declared.path, declared.size
                ),
            });
        }
        let actual_digest = HEXLOWER.encode(&Sha256::digest(&data));
        if actual_digest != declared.digest {
            return Err(TraceArchiveError::Malformed {
                reason: format!("member `{}` SHA-256 digest mismatch", declared.path),
            });
        }
        if members.insert(declared.path.clone(), data).is_some() {
            return Err(TraceArchiveError::Malformed {
                reason: format!("duplicate declared file `{}`", declared.path),
            });
        }
    }

    for seg in &manifest.segments {
        if seg.segment_id == 0 {
            return Err(TraceArchiveError::Malformed {
                reason: "segment entry has invalid segment_id 0".to_owned(),
            });
        }
        let Some(declared) = manifest.files.iter().find(|file| file.path == seg.file) else {
            return Err(TraceArchiveError::Malformed {
                reason: format!("manifest segment `{}` is not listed in `files`", seg.file),
            });
        };
        if declared.size != seg.bytes || declared.digest != seg.digest {
            return Err(TraceArchiveError::Malformed {
                reason: format!(
                    "manifest segment `{}` metadata does not match `files`",
                    seg.file
                ),
            });
        }
    }
    if let Some(ref har_path) = manifest.har_file
        && !members.contains_key(har_path)
    {
        return Err(TraceArchiveError::Malformed {
            reason: format!("manifest `har_file` `{har_path}` is missing from `files`"),
        });
    }
    if let Some(ref req_path) = manifest.requests_file
        && !members.contains_key(req_path)
    {
        return Err(TraceArchiveError::Malformed {
            reason: format!("manifest `requests_file` `{req_path}` is missing from `files`"),
        });
    }

    Ok(VerifiedArchive { manifest, members })
}

/// Verifies a registered `run-trace` archive in memory and returns its
/// [`RunTraceManifest`].
///
/// # Errors
///
/// Returns [`TraceArchiveError::UnsupportedVersion`] for incompatible format
/// versions, [`TraceArchiveError::MaskingUnverified`] if masking provenance is
/// absent or invalid, or [`TraceArchiveError::Malformed`] if the archive fails
/// integrity checks.
pub fn read_archive_manifest(bytes: &[u8]) -> Result<RunTraceManifest, TraceArchiveError> {
    verify_and_open_archive(bytes, None).map(|opened| opened.manifest)
}

/// Verifies a registered `run-trace` archive file on disk for `expected_run_id`
/// and returns `(manifest, file_size)`.
///
/// # Errors
///
/// Returns [`TraceArchiveError`] if the file cannot be read, declares an
/// unsupported format version, fails masking verification, belongs to a
/// different Run, or has corrupted/unlisted members.
#[expect(
    clippy::disallowed_methods,
    reason = "runs under the engine TaskOwner blocking policy"
)]
pub fn verify_archive_file(
    path: &Path,
    expected_run_id: &RunId,
) -> Result<(RunTraceManifest, u64), TraceArchiveError> {
    let bytes = fs::read(path)?;
    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let opened = verify_and_open_archive(&bytes, Some(expected_run_id))?;
    Ok((opened.manifest, size))
}

/// Verifies a kept `trace-copies/<sha256>` archive file for `expected_run_id`:
/// returns `Ok(None)` when `file` does not exist on disk (so callers can report
/// `InvalidParams` for an unknown location), otherwise fails closed unless BOTH
/// the Run's durable masking state (`verify_run_trace_masking`) AND the archive
/// file itself (`verify_archive_file`) verify cleanly.
///
/// # Errors
///
/// Returns [`TraceArchiveError`] before any bytes are streamed or any
/// destination file is touched.
#[expect(
    clippy::disallowed_methods,
    reason = "runs under the engine TaskOwner blocking policy"
)]
pub fn verify_kept_trace_copy(
    run_folder: &Path,
    file: &Path,
    expected_run_id: &RunId,
    masking_state: &RunTraceMaskingState,
) -> Result<Option<u64>, TraceArchiveError> {
    if !file.is_file() {
        return Ok(None);
    }
    verify_run_trace_masking(run_folder, masking_state)?;
    let (_manifest, size) = verify_archive_file(file, expected_run_id)?;
    Ok(Some(size))
}

/// Pagination and kind-filter options for [`read_archive_timeline`].
#[derive(Clone, Copy, Debug, Default)]
pub struct ArchiveTimelineRead<'a> {
    /// Return steps strictly after this position.
    pub after: Option<u64>,
    /// Optional page size bound.
    pub limit: Option<u32>,
    /// Optional step kind filter.
    pub kinds: Option<&'a [TimelineKind]>,
}

/// Verifies a registered `run-trace` archive and reads one paged slice of its
/// Timeline through the same merge/gap/handle engine as direct Run-folder
/// `run.timeline` reads.
///
/// # Errors
///
/// Returns [`TraceArchiveError`] if version, masking, or member verification
/// fails before delivering any steps.
pub fn read_archive_timeline(
    bytes: &[u8],
    options: ArchiveTimelineRead<'_>,
) -> Result<RunTimelineResult, TraceArchiveError> {
    let mut opened = verify_and_open_archive(bytes, None)?;
    let mut segments = opened.manifest.segments.clone();
    segments.sort_by_key(|seg| seg.segment_id);
    let max_indexed_segment_seq = segments.iter().map(|s| s.last_seq).max().unwrap_or(0);
    let mut segment_sources = Vec::with_capacity(segments.len());
    for seg in segments {
        if let Some(seg_bytes) = opened.members.remove(&seg.file) {
            segment_sources.push((seg.segment_id, SegmentSource::Memory(seg_bytes)));
        }
    }
    let request_bytes = opened
        .manifest
        .requests_file
        .as_ref()
        .and_then(|path| opened.members.remove(path));
    let no_trace = opened.manifest.no_trace.clone().or_else(|| {
        opened
            .members
            .get("stopped.json")
            .and_then(|raw| serde_json::from_slice::<TraceStopped>(raw).ok())
            .map(|stopped| stopped.to_no_trace_mark())
    });
    let result = read_timeline_core(TimelineCoreArgs {
        segment_sources,
        request_log: RequestLogReader::from_bytes(request_bytes),
        max_indexed_segment_seq,
        indexed_gaps: &opened.manifest.gaps,
        no_trace,
        run_ended: opened.manifest.ended,
        after: options.after,
        limit: options.limit,
        kinds: options.kinds,
    })?;
    Ok(result)
}

/// Verifies a registered `run-trace` archive and resolves one content-bound
/// step artifact (`handle_id`, `expected_digest`), returning
/// `Ok(Some((content_type, bytes, digest)))` when found and verified or
/// `Ok(None)` when absent or digest-mismatched.
///
/// # Errors
///
/// Returns [`TraceArchiveError`] if archive version, masking, or member
/// integrity verification fails before delivering any bytes.
pub fn read_archive_step_artifact(
    bytes: &[u8],
    handle_id: &str,
    expected_digest: &str,
) -> Result<Option<(String, Vec<u8>, String)>, TraceArchiveError> {
    let opened = verify_and_open_archive(bytes, None)?;
    let Some(parsed) = parse_handle(handle_id) else {
        return Ok(None);
    };
    let Some(seg) = opened
        .manifest
        .segments
        .iter()
        .find(|entry| entry.segment_id == parsed.segment_id)
    else {
        return Ok(None);
    };
    let Some(seg_bytes) = opened.members.get(&seg.file) else {
        return Ok(None);
    };
    let resolved = read_step_artifact_from_reader(
        BufReader::new(Cursor::new(seg_bytes.as_slice())),
        parsed,
        expected_digest,
    )?;
    Ok(resolved)
}
