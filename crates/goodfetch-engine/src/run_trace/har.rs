//! HAR 1.2 synthesis on read/export (ADR 0031, ADR 0140's E5):
//! derives `trace.har` from the Run's single `trace/requests.jsonl` and
//! multiplexed `trace/segment-*.jsonl` network records without ever writing a
//! second per-request entry while the Run executes.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead as _, BufReader, Cursor, Read as _};
use std::path::Path;

use data_encoding::HEXLOWER;
use goodfetch_protocol::run_trace::TimelineKind;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use url::Url;

use super::segments::{TimelineRecord, TraceMaskingScope, parse_segment_id};
use super::timeline::{
    ParsedRequestLogEntry, RequestLogReader, collect_segment_files, parse_request_log_value,
};
use super::verify::{TraceReadError, verify_scoped_jsonl_line, verify_trace_file_bytes};

/// Synthesizes a HAR 1.2 JSON document from `run_folder`'s trace segments and
/// `trace/requests.jsonl`, verifying capture-time masking against
/// `required_scope` before releasing bytes. Returns `Ok(None)` when no network
/// entries exist.
///
/// # Errors
///
/// Returns [`TraceReadError::MaskingUnproven`] when capture-time masking
/// cannot be proven for `required_scope`, or [`TraceReadError::Io`] on I/O
/// failure.
#[expect(
    clippy::disallowed_methods,
    reason = "runs on the Runs TaskOwner blocking policy during trace copy export"
)]
pub fn build_har(
    run_folder: &Path,
    required_scope: Option<TraceMaskingScope>,
) -> Result<Option<Vec<u8>>, TraceReadError> {
    let segment_files = collect_segment_files(run_folder, &[])?;
    let mut request_log = RequestLogReader::open(run_folder);
    if segment_files.is_empty() && !request_log.has_file() {
        return Ok(None);
    }
    let required = required_scope.ok_or_else(|| {
        TraceReadError::MaskingUnproven(
            "HAR export refused: run lacks persisted capture-time masking scope proof".to_owned(),
        )
    })?;

    let mut entries: Vec<Value> = Vec::new();

    for (segment_id, path) in segment_files {
        let Ok(file) = File::open(&path) else {
            continue;
        };
        let reader = BufReader::new(file);
        for line in reader.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            push_verified_segment_har_entry(&line, segment_id, required, &mut entries)?;
        }
    }

    while let Some(entry) = request_log.next_entry(required)? {
        if let Some(har_entry) = request_log_to_har(&entry) {
            entries.push(har_entry);
        }
    }

    encode_har_entries(&entries)
}

/// Synthesizes the canonical HAR 1.2 bytes from already-read segment and
/// request-log buffers (used to verify `trace.har` inside a kept trace copy
/// ZIP against the archive's verified source logs).
///
/// # Errors
///
/// Returns [`TraceReadError::MaskingUnproven`] if any entry fails capture-time
/// scope verification.
pub(super) fn build_har_from_bytes(
    segments: &[(u64, &[u8])],
    requests_bytes: Option<&[u8]>,
    required: TraceMaskingScope,
) -> Result<Option<Vec<u8>>, TraceReadError> {
    let mut entries: Vec<Value> = Vec::new();
    for &(segment_id, bytes) in segments {
        let text = std::str::from_utf8(bytes).map_err(|_| {
            TraceReadError::MaskingUnproven(format!(
                "non-UTF-8 timeline segment {segment_id} cannot prove capture-time masking"
            ))
        })?;
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            push_verified_segment_har_entry(line, segment_id, required, &mut entries)?;
        }
    }
    if let Some(req_bytes) = requests_bytes {
        let text = std::str::from_utf8(req_bytes).map_err(|_| {
            TraceReadError::MaskingUnproven(
                "non-UTF-8 trace/requests.jsonl cannot prove capture-time masking".to_owned(),
            )
        })?;
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let value = verify_scoped_jsonl_line(line, required, "trace/requests.jsonl entry")?;
            if let Some(entry) = parse_request_log_value(&value)
                && let Some(har_entry) = request_log_to_har(&entry)
            {
                entries.push(har_entry);
            }
        }
    }
    encode_har_entries(&entries)
}

fn push_verified_segment_har_entry(
    line: &str,
    segment_id: u64,
    required: TraceMaskingScope,
    entries: &mut Vec<Value>,
) -> Result<(), TraceReadError> {
    let record: TimelineRecord = serde_json::from_str(line).map_err(|_| {
        TraceReadError::MaskingUnproven(format!(
            "malformed JSON line in segment {segment_id} cannot prove capture-time masking"
        ))
    })?;
    let Some(actual) = record.masking_scope else {
        return Err(TraceReadError::MaskingUnproven(format!(
            "timeline segment {segment_id} seq {} lacks capture-time masking scope proof",
            record.seq
        )));
    };
    if !actual.satisfies(required) {
        return Err(TraceReadError::MaskingUnproven(format!(
            "timeline segment {segment_id} seq {} was captured with `{}` but `{}` HAR output is required",
            record.seq,
            actual.as_str(),
            required.as_str()
        )));
    }
    if record.kind == TimelineKind::Network {
        entries.push(timeline_network_to_har(&record));
    }
    Ok(())
}

fn encode_har_entries(entries: &[Value]) -> Result<Option<Vec<u8>>, TraceReadError> {
    if entries.is_empty() {
        return Ok(None);
    }

    let har = json!({
        "log": {
            "version": "1.2",
            "creator": {
                "name": "goodfetch",
                "version": "0.1"
            },
            "entries": entries
        }
    });
    serde_json::to_vec_pretty(&har)
        .map(Some)
        .map_err(|error| TraceReadError::Io(io::Error::other(error)))
}

/// Verifies a kept trace copy ZIP archive (`<run_folder>/trace-copies/<sha256>`)
/// before `trace.save_as` or `trace.stream` releases any bytes: checks SHA-256
/// integrity against `expected_digest`, verifies every archived file against
/// the trace allowlist and `required_scope`, and verifies that any embedded
/// `trace.har` matches the HAR synthesized from the archive's own verified
/// segment and request-log records (B5).
///
/// # Errors
///
/// Returns [`TraceReadError::MaskingUnproven`] if the archive digest, entry
/// allowlist, capture-time scope proof, or `trace.har` consistency fails, or
/// [`TraceReadError::Io`] on I/O failure.
#[expect(
    clippy::disallowed_methods,
    reason = "runs on the engine TaskOwner blocking policy"
)]
pub fn verify_trace_archive_masking(
    archive_path: &Path,
    expected_digest: &str,
    required_scope: Option<TraceMaskingScope>,
) -> Result<(), TraceReadError> {
    let required = required_scope.ok_or_else(|| {
        TraceReadError::MaskingUnproven(
            "trace copy refused: run lacks persisted capture-time masking scope proof".to_owned(),
        )
    })?;
    let archive_bytes = std::fs::read(archive_path)?;
    let actual_digest = HEXLOWER.encode(&Sha256::digest(&archive_bytes));
    if actual_digest != expected_digest {
        return Err(TraceReadError::MaskingUnproven(
            "kept trace copy SHA-256 digest does not match its filename".to_owned(),
        ));
    }
    let mut archive = zip::ZipArchive::new(Cursor::new(archive_bytes)).map_err(|_| {
        TraceReadError::MaskingUnproven(
            "kept trace copy is not a valid ZIP archive and cannot prove capture-time masking"
                .to_owned(),
        )
    })?;
    let mut har_bytes: Option<Vec<u8>> = None;
    let mut segments: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
    let mut requests_bytes: Option<Vec<u8>> = None;

    for idx in 0..archive.len() {
        let mut entry = archive.by_index(idx).map_err(|_| {
            TraceReadError::MaskingUnproven(
                "unreadable entry in kept trace copy archive".to_owned(),
            )
        })?;
        let name = entry
            .name()
            .map_err(|_| {
                TraceReadError::MaskingUnproven(
                    "invalid entry name in kept trace copy archive".to_owned(),
                )
            })?
            .into_owned();
        if entry.is_dir() {
            return Err(TraceReadError::MaskingUnproven(format!(
                "unexpected directory `{name}` in kept trace copy archive"
            )));
        }
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf)?;
        if name == "trace.har" {
            if har_bytes.is_some() {
                return Err(TraceReadError::MaskingUnproven(
                    "duplicate trace.har entry in kept trace copy archive".to_owned(),
                ));
            }
            har_bytes = Some(buf);
            continue;
        }
        verify_trace_file_bytes(&name, &buf, required)?;
        if let Some(seg_id) = parse_segment_id(&name)
            && !name.contains('/')
        {
            if segments.insert(seg_id, buf).is_some() {
                return Err(TraceReadError::MaskingUnproven(format!(
                    "duplicate segment `{name}` in kept trace copy archive"
                )));
            }
        } else if name == "requests.jsonl" {
            if requests_bytes.is_some() {
                return Err(TraceReadError::MaskingUnproven(
                    "duplicate requests.jsonl in kept trace copy archive".to_owned(),
                ));
            }
            requests_bytes = Some(buf);
        }
    }

    if let Some(archived_har) = har_bytes {
        let seg_refs: Vec<(u64, &[u8])> = segments
            .iter()
            .map(|(&id, bytes)| (id, bytes.as_slice()))
            .collect();
        let expected_har = build_har_from_bytes(&seg_refs, requests_bytes.as_deref(), required)?;
        if expected_har.as_deref() != Some(archived_har.as_slice()) {
            return Err(TraceReadError::MaskingUnproven(
                "archived trace.har does not match verified capture-time trace logs".to_owned(),
            ));
        }
    }
    Ok(())
}

fn headers_json(headers: &[(String, String)]) -> Vec<Value> {
    headers
        .iter()
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect()
}

fn query_string_json(raw_url: &str) -> Vec<Value> {
    let Ok(parsed) = Url::parse(raw_url) else {
        return Vec::new();
    };
    parsed
        .query_pairs()
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect()
}

fn timeline_network_to_har(record: &TimelineRecord) -> Value {
    let method = record.method.as_deref().unwrap_or("GET");
    let url = record.url.as_deref().unwrap_or("");
    let status = record.status.unwrap_or(0);
    let duration_ms = record.duration_ms.unwrap_or(0);
    let detail = record.network.as_ref();
    let req_headers = detail.map_or_else(Vec::new, |d| headers_json(&d.request_headers));
    let resp_headers = detail.map_or_else(Vec::new, |d| headers_json(&d.response_headers));
    let query_string = query_string_json(url);
    let mime_type = detail
        .and_then(|d| d.mime_type.as_deref())
        .unwrap_or("application/octet-stream");
    let body_size = detail.and_then(|d| d.body_size).unwrap_or(0);
    json!({
        "startedDateTime": record.timestamp,
        "time": duration_ms,
        "request": {
            "method": method,
            "url": url,
            "httpVersion": "HTTP/1.1",
            "cookies": [],
            "headers": req_headers,
            "queryString": query_string,
            "headersSize": -1,
            "bodySize": -1
        },
        "response": {
            "status": status,
            "statusText": record.outcome.as_deref().unwrap_or(""),
            "httpVersion": "HTTP/1.1",
            "cookies": [],
            "headers": resp_headers,
            "content": {
                "size": body_size,
                "mimeType": mime_type
            },
            "redirectURL": "",
            "headersSize": -1,
            "bodySize": body_size
        },
        "cache": {},
        "timings": {
            "send": 0,
            "wait": duration_ms,
            "receive": 0
        }
    })
}

fn request_log_to_har(entry: &ParsedRequestLogEntry) -> Option<Value> {
    // Only failed request-log entries become synthetic `status: 0` HAR
    // failures; non-failure service-worker or informational notes are skipped.
    if !entry.is_failure {
        return None;
    }
    let url = entry.url.as_deref()?;
    let method = entry.method.as_deref().unwrap_or("GET");
    let error = entry.failure.as_deref().unwrap_or("failed");
    let query_string = query_string_json(url);
    Some(json!({
        "startedDateTime": entry.timestamp,
        "time": 0,
        "request": {
            "method": method,
            "url": url,
            "httpVersion": "HTTP/1.1",
            "cookies": [],
            "headers": [],
            "queryString": query_string,
            "headersSize": -1,
            "bodySize": -1
        },
        "response": {
            "status": 0,
            "statusText": error,
            "httpVersion": "HTTP/1.1",
            "cookies": [],
            "headers": [],
            "content": {
                "size": 0,
                "mimeType": "x-unknown"
            },
            "redirectURL": "",
            "headersSize": -1,
            "bodySize": 0
        },
        "cache": {},
        "timings": {
            "send": 0,
            "wait": 0,
            "receive": 0
        }
    }))
}
