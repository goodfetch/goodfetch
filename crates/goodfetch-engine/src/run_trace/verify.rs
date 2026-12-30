//! Capture-time masking scope proof verification for Run trace files,
//! Browser-host mirrored lines, and kept trace copy ZIP archives (ADRs 0031
//! and 0092, issue #1044).
//!
//! Every file under `<run_folder>/trace/` and inside a kept trace archive must
//! belong to the closed allowlist of canonical Goodfetch trace files and pass
//! per-record capture-time scope verification against the Run's required scope.
//! Unknown files (including an unverified on-disk `trace/trace.har`),
//! unstamped lines, and spoofed `run_trace.stopped` lines fail closed with
//! [`TraceReadError::MaskingUnproven`].

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::TraceStopped;
use super::segments::{TimelineRecord, TraceMaskingScope, parse_segment_id};

/// Failure reading or verifying a Run trace output.
#[derive(Debug)]
pub enum TraceReadError {
    /// Underlying filesystem I/O failure.
    Io(io::Error),
    /// Capture-time masking could not be proven for the required scope:
    /// readers and exporters refuse to release any bytes (ADR 0031, ADR 0092).
    MaskingUnproven(String),
}

impl fmt::Display for TraceReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::MaskingUnproven(reason) => write!(f, "{reason}"),
        }
    }
}

impl std::error::Error for TraceReadError {}

impl From<io::Error> for TraceReadError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub(super) fn check_record_scope(
    record_scope: Option<TraceMaskingScope>,
    required: TraceMaskingScope,
    source: &str,
) -> Result<(), TraceReadError> {
    let Some(actual) = record_scope else {
        return Err(TraceReadError::MaskingUnproven(format!(
            "{source} lacks capture-time masking scope proof"
        )));
    };
    if !actual.satisfies(required) {
        return Err(TraceReadError::MaskingUnproven(format!(
            "{source} was captured with `{}` but `{}` output is required",
            actual.as_str(),
            required.as_str()
        )));
    }
    Ok(())
}

/// Validates a `run_trace.stopped` marker line strictly: only its canonical
/// metadata fields (`event`, `mark`, `reason`, `folder`, `stopped_at`,
/// `masking_scope`) are permitted, `mark == "no_trace"`, and its
/// `masking_scope` MUST satisfy `required`.
fn verify_stop_marker_object(
    obj: &serde_json::Map<String, Value>,
    required: TraceMaskingScope,
    source: &str,
) -> Result<(), TraceReadError> {
    const ALLOWED_KEYS: &[&str] = &[
        "event",
        "mark",
        "reason",
        "folder",
        "stopped_at",
        "masking_scope",
    ];
    for (k, v) in obj {
        if !ALLOWED_KEYS.contains(&k.as_str()) || !v.is_string() {
            return Err(TraceReadError::MaskingUnproven(format!(
                "{source} contains unexpected field `{k}` in run_trace.stopped marker"
            )));
        }
    }
    if obj.get("mark").and_then(Value::as_str) != Some("no_trace") {
        return Err(TraceReadError::MaskingUnproven(format!(
            "{source} has invalid run_trace.stopped mark"
        )));
    }
    let scope = obj
        .get("masking_scope")
        .and_then(Value::as_str)
        .and_then(TraceMaskingScope::parse);
    check_record_scope(scope, required, source)
}

/// Validates one JSONL line from a scoped trace log (`requests.jsonl`,
/// `provenance.jsonl`, `pauses.jsonl`, `settings.jsonl`, `plugin-calls.jsonl`,
/// `plugin-streams.jsonl`, `notifications.jsonl`) against `required`.
pub(super) fn verify_scoped_jsonl_line(
    line: &str,
    required: TraceMaskingScope,
    source: &str,
) -> Result<Value, TraceReadError> {
    let value: Value = serde_json::from_str(line).map_err(|_| {
        TraceReadError::MaskingUnproven(format!(
            "malformed JSON line in {source} cannot prove capture-time masking"
        ))
    })?;
    let Some(obj) = value.as_object() else {
        return Err(TraceReadError::MaskingUnproven(format!(
            "non-object JSON line in {source} cannot prove capture-time masking"
        )));
    };
    if obj.get("event").and_then(Value::as_str) == Some("run_trace.stopped") {
        verify_stop_marker_object(obj, required, source)?;
        return Ok(value);
    }
    let scope = obj
        .get("masking_scope")
        .and_then(Value::as_str)
        .and_then(TraceMaskingScope::parse);
    check_record_scope(scope, required, source)?;
    Ok(value)
}

/// Parses one JSONL line as a JSON object and validates any `run_trace.stopped`
/// marker; returns `Ok(None)` when the line was a verified stop marker, or
/// `Ok(Some(value))` for caller-specific schema validation.
fn parse_trace_jsonl_object(
    line: &str,
    required: TraceMaskingScope,
    source: &str,
) -> Result<Option<Value>, TraceReadError> {
    let value: Value = serde_json::from_str(line).map_err(|_| {
        TraceReadError::MaskingUnproven(format!(
            "malformed JSON line in {source} cannot prove capture-time masking"
        ))
    })?;
    let Some(obj) = value.as_object() else {
        return Err(TraceReadError::MaskingUnproven(format!(
            "non-object JSON line in {source} cannot prove capture-time masking"
        )));
    };
    if obj.get("event").and_then(Value::as_str) == Some("run_trace.stopped") {
        verify_stop_marker_object(obj, required, source)?;
        return Ok(None);
    }
    Ok(Some(value))
}

/// Validates one JSONL line from `trace/calls.jsonl` (strict fixed schema with
/// zero free-form payload fields, or a verified `run_trace.stopped` marker).
fn verify_calls_jsonl_line(
    line: &str,
    required: TraceMaskingScope,
    source: &str,
) -> Result<(), TraceReadError> {
    const ALLOWED_KEYS: &[&str] = &["operation", "raw", "arrived_at", "ended"];
    let Some(value) = parse_trace_jsonl_object(line, required, source)? else {
        return Ok(());
    };
    let obj = value
        .as_object()
        .expect("invariant: parse_trace_jsonl_object verified a JSON object");
    if obj.len() != ALLOWED_KEYS.len() || !obj.keys().all(|k| ALLOWED_KEYS.contains(&k.as_str())) {
        return Err(TraceReadError::MaskingUnproven(format!(
            "{source} contains unexpected fields"
        )));
    }
    let ended_valid = match obj.get("ended") {
        Some(Value::String(s)) => s == "answered",
        Some(Value::Object(map)) => {
            map.len() == 1 && map.get("failed").is_some_and(Value::is_string)
        }
        _ => false,
    };
    if !obj.get("operation").is_some_and(Value::is_string)
        || !obj.get("raw").is_some_and(Value::is_boolean)
        || !obj.get("arrived_at").is_some_and(Value::is_string)
        || !ended_valid
    {
        return Err(TraceReadError::MaskingUnproven(format!(
            "{source} has invalid raw-call schema"
        )));
    }
    Ok(())
}

/// Validates one JSONL line from `trace/cdp-commands.jsonl` (strict
/// `{"method": ...}` schema or a verified `run_trace.stopped` marker).
fn verify_cdp_commands_jsonl_line(
    line: &str,
    required: TraceMaskingScope,
    source: &str,
) -> Result<(), TraceReadError> {
    let Some(value) = parse_trace_jsonl_object(line, required, source)? else {
        return Ok(());
    };
    let obj = value
        .as_object()
        .expect("invariant: parse_trace_jsonl_object verified a JSON object");
    if obj.len() != 1 || !obj.get("method").is_some_and(Value::is_string) {
        return Err(TraceReadError::MaskingUnproven(format!(
            "{source} contains unexpected fields"
        )));
    }
    Ok(())
}

/// Validates `trace/stopped.json` strictly (zero unexpected fields).
fn verify_stopped_json_bytes(bytes: &[u8]) -> Result<(), TraceReadError> {
    const ALLOWED_KEYS: &[&str] = &["mark", "reason", "folder", "stopped_at", "files"];
    let value: Value = serde_json::from_slice(bytes).map_err(|_| {
        TraceReadError::MaskingUnproven(
            "malformed trace/stopped.json cannot prove capture-time masking".to_owned(),
        )
    })?;
    let Some(obj) = value.as_object() else {
        return Err(TraceReadError::MaskingUnproven(
            "non-object trace/stopped.json cannot prove capture-time masking".to_owned(),
        ));
    };
    if !obj.keys().all(|k| ALLOWED_KEYS.contains(&k.as_str())) {
        return Err(TraceReadError::MaskingUnproven(
            "trace/stopped.json contains unexpected fields".to_owned(),
        ));
    }
    let stopped: TraceStopped = serde_json::from_value(value).map_err(|_| {
        TraceReadError::MaskingUnproven("trace/stopped.json failed schema validation".to_owned())
    })?;
    if stopped.mark != "no_trace" {
        return Err(TraceReadError::MaskingUnproven(
            "trace/stopped.json has invalid mark".to_owned(),
        ));
    }
    Ok(())
}

/// Validates one mirrored Timeline segment JSONL line before `append_mirrored`
/// writes it to disk.
pub(super) fn verify_mirrored_segment_line(
    line: &[u8],
    required: TraceMaskingScope,
) -> io::Result<()> {
    let text = std::str::from_utf8(line).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "non-UTF-8 mirrored segment line",
        )
    })?;
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid multi-line or empty mirrored segment line",
        ));
    }
    let record: TimelineRecord = serde_json::from_str(trimmed).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "malformed mirrored Timeline segment JSON",
        )
    })?;
    check_record_scope(record.masking_scope, required, "mirrored timeline record")
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))
}

/// Validates one mirrored trace log JSONL line before `append_mirrored` writes
/// it to disk.
pub(super) fn verify_mirrored_log_line(
    file: &str,
    line: &[u8],
    required: TraceMaskingScope,
) -> io::Result<()> {
    let text = std::str::from_utf8(line)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 mirrored log line"))?;
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid multi-line or empty mirrored log line",
        ));
    }
    let rel = file.strip_prefix("trace/").unwrap_or(file);
    verify_trace_file_bytes(rel, trimmed.as_bytes(), required)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))
}

/// Validates one file inside `trace/` against the closed allowlist of known
/// Goodfetch trace files and `required` capture-time masking scope.
pub(super) fn verify_trace_file_bytes(
    relative_name: &str,
    bytes: &[u8],
    required: TraceMaskingScope,
) -> Result<(), TraceReadError> {
    if let Some(segment_id) = parse_segment_id(relative_name)
        && !relative_name.contains('/')
    {
        let text = std::str::from_utf8(bytes).map_err(|_| {
            TraceReadError::MaskingUnproven(format!(
                "non-UTF-8 timeline segment {segment_id} cannot prove capture-time masking"
            ))
        })?;
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let record: TimelineRecord = serde_json::from_str(line).map_err(|_| {
                TraceReadError::MaskingUnproven(format!(
                    "malformed JSON line in segment {segment_id} cannot prove capture-time masking"
                ))
            })?;
            check_record_scope(
                record.masking_scope,
                required,
                &format!("timeline segment {segment_id} seq {}", record.seq),
            )?;
        }
        return Ok(());
    }
    match relative_name {
        "requests.jsonl"
        | "provenance.jsonl"
        | "pauses.jsonl"
        | "settings.jsonl"
        | "plugin-calls.jsonl"
        | "plugin-streams.jsonl"
        | "notifications.jsonl" => {
            let text = std::str::from_utf8(bytes).map_err(|_| {
                TraceReadError::MaskingUnproven(format!(
                    "non-UTF-8 trace/{relative_name} cannot prove capture-time masking"
                ))
            })?;
            let source = format!("trace/{relative_name} entry");
            for line in text.lines() {
                if line.trim().is_empty() {
                    continue;
                }
                let _ = verify_scoped_jsonl_line(line, required, &source)?;
            }
            Ok(())
        }
        "calls.jsonl" => {
            let text = std::str::from_utf8(bytes).map_err(|_| {
                TraceReadError::MaskingUnproven(
                    "non-UTF-8 trace/calls.jsonl cannot prove capture-time masking".to_owned(),
                )
            })?;
            for line in text.lines() {
                if line.trim().is_empty() {
                    continue;
                }
                verify_calls_jsonl_line(line, required, "trace/calls.jsonl entry")?;
            }
            Ok(())
        }
        "cdp-commands.jsonl" => {
            let text = std::str::from_utf8(bytes).map_err(|_| {
                TraceReadError::MaskingUnproven(
                    "non-UTF-8 trace/cdp-commands.jsonl cannot prove capture-time masking"
                        .to_owned(),
                )
            })?;
            for line in text.lines() {
                if line.trim().is_empty() {
                    continue;
                }
                verify_cdp_commands_jsonl_line(line, required, "trace/cdp-commands.jsonl entry")?;
            }
            Ok(())
        }
        "stopped.json" => verify_stopped_json_bytes(bytes),
        other => Err(TraceReadError::MaskingUnproven(format!(
            "unverified file `trace/{other}` cannot prove capture-time masking"
        ))),
    }
}

/// Verifies capture-time masking proof for every file under `<run_folder>/trace/`
/// before packaging or exporting a trace copy. Unknown files (including an
/// unverified on-disk `trace/trace.har`), unstamped lines, and spoofed
/// `run_trace.stopped` lines fail closed with [`TraceReadError::MaskingUnproven`].
///
/// # Errors
///
/// Returns [`TraceReadError::MaskingUnproven`] if `required_scope` is missing
/// while trace files exist, if any unknown file exists under `trace/`, or if
/// any record lacks a valid capture-time masking proof satisfying
/// `required_scope`.
#[expect(
    clippy::disallowed_methods,
    reason = "runs on the Runs TaskOwner blocking policy"
)]
pub fn verify_trace_files_masking(
    run_folder: &Path,
    required_scope: Option<TraceMaskingScope>,
    has_any_trace_files: bool,
) -> Result<(), TraceReadError> {
    let trace_dir = run_folder.join("trace");
    let mut trace_files = Vec::new();
    collect_all_trace_files(&trace_dir, &trace_dir, &mut trace_files)?;
    if !has_any_trace_files && trace_files.is_empty() {
        return Ok(());
    }
    let required = required_scope.ok_or_else(|| {
        TraceReadError::MaskingUnproven(
            "trace export refused: run lacks persisted capture-time masking scope proof".to_owned(),
        )
    })?;
    trace_files.sort_by(|(a, _), (b, _)| a.cmp(b));
    for (relative_name, path) in trace_files {
        let bytes = std::fs::read(&path)?;
        verify_trace_file_bytes(&relative_name, &bytes, required)?;
    }
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs on the Runs TaskOwner blocking policy"
)]
fn collect_all_trace_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            let relative = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            out.push((format!("symlink:{relative}"), path));
        } else if meta.is_dir() {
            collect_all_trace_files(root, &path, out)?;
        } else if meta.is_file() {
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
