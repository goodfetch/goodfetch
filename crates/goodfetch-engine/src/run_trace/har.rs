//! HAR 1.2 synthesis on read/export (ADR 0031, ADR 0140's E5):
//! derives `trace.har` from the Run's single `trace/requests.jsonl` and
//! multiplexed `trace/segment-*.jsonl` network records without ever writing a
//! second per-request entry while the Run executes.

use std::fs::File;
use std::io::{self, BufRead as _, BufReader};
use std::path::Path;

use goodfetch_protocol::run_trace::TimelineKind;
use serde_json::{Value, json};
use url::Url;

use super::segments::{TimelineRecord, TraceMaskingScope};
use super::timeline::{
    ParsedRequestLogEntry, RequestLogReader, TraceReadError, collect_segment_files,
};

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
            let record: TimelineRecord = serde_json::from_str(&line).map_err(|_| {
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
            if record.kind != TimelineKind::Network {
                continue;
            }
            entries.push(timeline_network_to_har(&record));
        }
    }

    while let Some(entry) = request_log.next_entry(required)? {
        if let Some(har_entry) = request_log_to_har(&entry) {
            entries.push(har_entry);
        }
    }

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
