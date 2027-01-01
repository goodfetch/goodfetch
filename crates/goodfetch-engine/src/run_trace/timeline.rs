//! Timeline reader and content-bound step artifact resolver (ADR 0031,
//! ADR 0140): merges append-only `trace/segment-NNNNNN.jsonl` segments with
//! `trace/requests.jsonl` on read so `requests.jsonl` never duplicates entries
//! and `run.timeline` pages deterministically by position.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead as _, BufReader};
use std::path::{Path, PathBuf};

use goodfetch_protocol::home::{RUN_TRACE_REQUESTS, RUN_TRACE_STOPPED};
use goodfetch_protocol::page::SERVICE_WORKER_REQUEST;
use goodfetch_protocol::run_trace::{
    NoTraceMark, RunTimelineResult, TIMELINE_PAGE_DEFAULT, TIMELINE_PAGE_MAX, TimelineKind,
    TimelineStep,
};
use serde_json::Value;

use super::segments::{
    SegmentMeta, StoredArtifact, TimelineRecord, parse_segment_id, segment_filename,
};
use super::{TRANSPORT_RESEND, TraceStopped};

/// Fallback timestamp used only for legacy `trace/requests.jsonl` lines
/// written without a `timestamp` field.
pub(super) const FALLBACK_TIMESTAMP: &str = "1970-01-01T00:00:00Z";

/// One parsed network-relevant entry from `trace/requests.jsonl`, shared
/// between [`read_timeline`] and [`super::har::build_har`] (ADR 0140).
pub(super) struct ParsedRequestLogEntry {
    pub(super) seq: Option<u64>,
    pub(super) timestamp: String,
    pub(super) event: String,
    pub(super) url: Option<String>,
    pub(super) method: Option<String>,
    pub(super) page_id: Option<String>,
    pub(super) session_id: Option<String>,
    pub(super) failure: Option<String>,
    pub(super) is_failure: bool,
    pub(super) is_service_worker: bool,
}

impl ParsedRequestLogEntry {
    fn into_step(self, step_id: u64) -> TimelineStep {
        let outcome = self
            .failure
            .or_else(|| (!self.is_failure).then(|| "ok".to_owned()));
        TimelineStep {
            step_id,
            kind: TimelineKind::Network,
            timestamp: self.timestamp,
            page_id: self.page_id,
            name: Some(self.event),
            operation: None,
            client_form: None,
            session_id: self.session_id,
            target: None,
            url: self.url,
            duration_ms: None,
            outcome,
            cancelled: None,
            call_cancelled: None,
            pause_ended: None,
            exception: None,
            stage: None,
            layer: None,
            reason: None,
            actor: None,
            navigated_to: None,
            ungated: None,
            service_worker: self.is_service_worker.then_some(true),
            status: None,
            method: self.method,
            level: self.is_service_worker.then(|| "service_worker".to_owned()),
            message: None,
            frame: None,
            dom_snapshot: None,
        }
    }
}

/// Parses one JSON line from `trace/requests.jsonl` into a network-relevant
/// entry, filtering out non-network diagnostic notes (`run_trace.stopped`,
/// `fetch.transport_resend`, `crawl.retry_after_unparsable`).
pub(super) fn parse_request_log_value(value: &Value) -> Option<ParsedRequestLogEntry> {
    let event = value.get("event").and_then(Value::as_str)?;
    if matches!(
        event,
        "run_trace.stopped" | TRANSPORT_RESEND | "crawl.retry_after_unparsable"
    ) {
        return None;
    }
    let data = value.get("data")?;
    let seq = value.get("seq").and_then(Value::as_u64).filter(|&s| s > 0);
    let timestamp = value
        .get("timestamp")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(FALLBACK_TIMESTAMP)
        .to_owned();
    let url = data.get("url").and_then(Value::as_str).map(str::to_owned);
    let method = data
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let page_id = data
        .get("page_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let session_id = data
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let failure = data
        .pointer("/failure/error/code")
        .and_then(Value::as_str)
        .or_else(|| data.pointer("/failure/error_text").and_then(Value::as_str))
        .or_else(|| data.get("error_text").and_then(Value::as_str))
        .or_else(|| data.get("reason").and_then(Value::as_str))
        .map(str::to_owned);
    let is_failure = event == "page.request_failed" || failure.is_some();
    let is_service_worker = event == SERVICE_WORKER_REQUEST;
    Some(ParsedRequestLogEntry {
        seq,
        timestamp,
        event: event.to_owned(),
        url,
        method,
        page_id,
        session_id,
        failure,
        is_failure,
        is_service_worker,
    })
}

/// Streaming reader over `trace/requests.jsonl`, yielding network-relevant
/// entries line-by-line without materializing the file in memory.
pub(super) struct RequestLogReader {
    lines: Option<io::Lines<BufReader<File>>>,
}

impl RequestLogReader {
    #[expect(
        clippy::disallowed_methods,
        reason = "runs on the engine TaskOwner blocking policy"
    )]
    pub(super) fn open(run_folder: &Path) -> Self {
        let lines = File::open(run_folder.join(RUN_TRACE_REQUESTS))
            .ok()
            .map(|file| BufReader::new(file).lines());
        Self { lines }
    }

    pub(super) fn next_entry(&mut self) -> io::Result<Option<ParsedRequestLogEntry>> {
        let Some(lines) = self.lines.as_mut() else {
            return Ok(None);
        };
        for line in lines {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if let Some(entry) = parse_request_log_value(&value) {
                return Ok(Some(entry));
            }
        }
        self.lines = None;
        Ok(None)
    }
}

/// Streaming reader over ordered `trace/segment-NNNNNN.jsonl` files, yielding
/// `(segment_id, record)` pairs lazily line-by-line.
struct SegmentReader {
    files: std::vec::IntoIter<(u64, PathBuf)>,
    current: Option<(u64, io::Lines<BufReader<File>>)>,
}

impl SegmentReader {
    fn new(files: Vec<(u64, PathBuf)>) -> Self {
        Self {
            files: files.into_iter(),
            current: None,
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "runs on the engine TaskOwner blocking policy"
    )]
    fn next_record(&mut self) -> io::Result<Option<(u64, TimelineRecord)>> {
        loop {
            if let Some((segment_id, lines)) = self.current.as_mut() {
                for line in lines {
                    let line = line?;
                    if line.trim().is_empty() {
                        continue;
                    }
                    let Ok(record) = serde_json::from_str::<TimelineRecord>(&line) else {
                        continue;
                    };
                    return Ok(Some((*segment_id, record)));
                }
                self.current = None;
            }
            let Some((segment_id, path)) = self.files.next() else {
                return Ok(None);
            };
            if let Ok(file) = File::open(&path) {
                self.current = Some((segment_id, BufReader::new(file).lines()));
            }
        }
    }
}

/// Which artifact slot a handle addresses on a [`TimelineRecord`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArtifactSlot {
    /// Visual frame image (`frame`).
    Frame,
    /// DOM snapshot JSON (`dom_snapshot`).
    DomSnapshot,
}

/// Parsed content-bound artifact handle (`seg-000001:42:frame`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedHandle {
    /// 1-based segment number.
    pub segment_id: u64,
    /// Monotonic record sequence number inside that segment.
    pub seq: u64,
    /// Artifact slot on that record.
    pub slot: ArtifactSlot,
}

/// Parses a handle returned by `run.timeline` (`seg-000001:42:frame` or
/// `seg-000001:42:dom_snapshot`).
#[must_use]
pub fn parse_handle(handle_id: &str) -> Option<ParsedHandle> {
    let mut parts = handle_id.split(':');
    let segment_part = parts.next()?;
    let seq_part = parts.next()?;
    let kind_part = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let segment_digits = segment_part.strip_prefix("seg-")?;
    if segment_digits.is_empty() || !segment_digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let segment_id = segment_digits.parse().ok()?;
    let seq = seq_part.parse().ok()?;
    let slot = match kind_part {
        "frame" => ArtifactSlot::Frame,
        "dom_snapshot" => ArtifactSlot::DomSnapshot,
        _ => return None,
    };
    Some(ParsedHandle {
        segment_id,
        seq,
        slot,
    })
}

/// Inputs for reading one page of a Run's Timeline.
pub struct TimelineRead<'a> {
    /// Run folder on disk.
    pub run_folder: &'a Path,
    /// Segments already indexed in `trace_segments`.
    pub indexed_segments: &'a [SegmentMeta],
    /// Optional `no_trace` mark from `trace_meta` or live `RunTrace`.
    pub no_trace: Option<NoTraceMark>,
    /// Whether the Run has ended (or has no live writer).
    pub run_ended: bool,
    /// Return steps strictly after this position.
    pub after: Option<u64>,
    /// Optional page size bound.
    pub limit: Option<u32>,
    /// Optional step kind filter.
    pub kinds: Option<&'a [TimelineKind]>,
}

/// Reads one paged slice of the Run's Timeline from segments + `requests.jsonl`.
///
/// # Errors
///
/// Returns an I/O error if reading trace files fails unexpectedly.
pub fn read_timeline(args: TimelineRead<'_>) -> io::Result<RunTimelineResult> {
    let no_trace = args.no_trace.or_else(|| read_stopped_mark(args.run_folder));
    if let Some(mark) = &no_trace
        && mark.reason == "never"
    {
        return Ok(RunTimelineResult {
            no_trace: Some(mark.clone()),
            steps: Vec::new(),
            next_after: None,
            ended: true,
        });
    }

    let limit = usize::try_from(
        args.limit
            .unwrap_or(TIMELINE_PAGE_DEFAULT)
            .clamp(1, TIMELINE_PAGE_MAX),
    )
    .unwrap_or(100);
    let after = args.after.unwrap_or(0);

    let segment_files = collect_segment_files(args.run_folder, args.indexed_segments)?;
    let mut seg_reader = SegmentReader::new(segment_files);
    let mut req_reader = RequestLogReader::open(args.run_folder);

    let mut next_seg = seg_reader.next_record()?;
    let mut next_req = req_reader.next_entry()?;
    // Track highest assigned `step_id` so legacy unstamped `requests.jsonl`
    // lines (or synthetic `seq == 0` fixtures) still get strictly increasing
    // positions without ever shifting stamped entries.
    let mut last_step_id = 0_u64;
    let mut matched: Vec<TimelineStep> = Vec::with_capacity(limit.saturating_add(1));

    while matched.len() <= limit {
        let take_seg = match (&next_seg, &next_req) {
            (None, None) => break,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (Some((_, seg_rec)), Some(req_entry)) => match req_entry.seq {
                Some(req_seq) => seg_rec.seq <= req_seq,
                None => true,
            },
        };
        let step = if take_seg {
            let (segment_id, record) = next_seg.take().expect("invariant: checked Some above");
            next_seg = seg_reader.next_record()?;
            let step_id = if record.seq > last_step_id {
                record.seq
            } else {
                last_step_id.saturating_add(1)
            };
            last_step_id = step_id;
            record.to_step(segment_id, step_id)
        } else {
            let entry = next_req.take().expect("invariant: checked Some above");
            next_req = req_reader.next_entry()?;
            let step_id = match entry.seq {
                Some(seq) if seq > last_step_id => seq,
                _ => last_step_id.saturating_add(1),
            };
            last_step_id = step_id;
            entry.into_step(step_id)
        };

        if step.step_id <= after {
            continue;
        }
        if args
            .kinds
            .is_some_and(|kinds| !kinds.is_empty() && !kinds.contains(&step.kind))
        {
            continue;
        }
        matched.push(step);
    }

    let has_more = matched.len() > limit;
    matched.truncate(limit);
    let next_after = if has_more {
        matched.last().map(|step| step.step_id)
    } else {
        None
    };
    let ended = !has_more && args.run_ended;

    Ok(RunTimelineResult {
        no_trace,
        steps: matched,
        next_after,
        ended,
    })
}

/// Resolves and verifies one content-bound step artifact from its segment file.
/// Returns `Ok(Some((content_type, bytes, digest)))` when found and verified,
/// or `Ok(None)` when absent or digest-mismatched (fail closed).
///
/// # Errors
///
/// Returns an I/O error if reading the segment file fails.
#[expect(
    clippy::disallowed_methods,
    reason = "runs on the engine TaskOwner blocking policy"
)]
pub fn read_step_artifact(
    run_folder: &Path,
    handle_id: &str,
    expected_digest: &str,
) -> io::Result<Option<(String, Vec<u8>, String)>> {
    let Some(parsed) = parse_handle(handle_id) else {
        return Ok(None);
    };
    let path = run_folder.join(segment_filename(parsed.segment_id));
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let reader = BufReader::new(file);
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<TimelineRecord>(&line) else {
            continue;
        };
        if record.seq != parsed.seq {
            continue;
        }
        let artifact = match parsed.slot {
            ArtifactSlot::Frame => record.frame.as_ref(),
            ArtifactSlot::DomSnapshot => record.dom_snapshot.as_ref(),
        };
        let Some(artifact) = artifact else {
            return Ok(None);
        };
        let Some(bytes) = artifact.decode_verified(expected_digest) else {
            return Ok(None);
        };
        return Ok(Some((
            artifact.content_type.clone(),
            bytes,
            artifact.digest.clone(),
        )));
    }
    Ok(None)
}

/// Verification outcome for one inline artifact handle on a Timeline record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifiedArtifact {
    /// No artifact was recorded on this step.
    Absent,
    /// The artifact handle parsed cleanly and its Base64 bytes matched its
    /// SHA-256 digest (`parse_handle` + `decode_verified`).
    Verified(goodfetch_protocol::run_trace::TimelineArtifact),
    /// The stored artifact failed handle parsing or SHA-256 verification
    /// (fail closed).
    Corrupt,
}

/// One step produced by [`scan_timeline_steps`], aligned with
/// [`read_timeline`]'s `step_id` numbering and carrying verified artifact
/// status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScannedTimelineStep {
    /// Wire step with the exact `step_id` returned by `run.timeline`.
    pub step: TimelineStep,
    /// Underlying `TimelineRecord::seq` when read from a segment file.
    pub record_seq: Option<u64>,
    /// Verified frame artifact status.
    pub frame: VerifiedArtifact,
    /// Verified DOM snapshot artifact status.
    pub dom_snapshot: VerifiedArtifact,
}

/// Result of scanning a Run's surviving Timeline segments + `requests.jsonl`
/// for `error_group.list`.
#[derive(Clone, Debug)]
pub struct ScannedTimeline {
    /// `no_trace` mark if present on the Run or in `trace/stopped.json`.
    pub no_trace: Option<NoTraceMark>,
    /// Surviving steps with `step_id` aligned 1:1 with `run.timeline`.
    pub steps: Vec<ScannedTimelineStep>,
    /// Indexed segments whose files are no longer on disk (evicted by
    /// retention or the trace size cap).
    pub evicted_segments: Vec<SegmentMeta>,
    /// Whether `<run_folder>/trace` currently exists on disk.
    pub trace_dir_exists: bool,
}

fn verify_stored_artifact(
    artifact: Option<&StoredArtifact>,
    segment_id: u64,
    seq: u64,
    kind: &str,
) -> VerifiedArtifact {
    let Some(artifact) = artifact else {
        return VerifiedArtifact::Absent;
    };
    let handle = artifact.to_handle(segment_id, seq, kind);
    let Some(parsed) = parse_handle(&handle.handle_id) else {
        return VerifiedArtifact::Corrupt;
    };
    if parsed.segment_id != segment_id || parsed.seq != seq {
        return VerifiedArtifact::Corrupt;
    }
    match artifact.decode_verified(&handle.digest) {
        Some(_) => VerifiedArtifact::Verified(handle),
        None => VerifiedArtifact::Corrupt,
    }
}

/// Scans all surviving Timeline steps of a Run in exact [`read_timeline`]
/// `step_id` order, verifying inline `frame` and `dom_snapshot` artifacts via
/// `parse_handle` + `decode_verified` and detecting retention-evicted segments.
///
/// # Errors
///
/// Returns an I/O error if reading trace files fails unexpectedly.
#[expect(
    clippy::disallowed_methods,
    reason = "runs on the engine TaskOwner blocking policy"
)]
pub fn scan_timeline_steps(
    run_folder: &Path,
    indexed_segments: &[SegmentMeta],
    no_trace: Option<NoTraceMark>,
) -> io::Result<ScannedTimeline> {
    let trace_dir_exists = run_folder.join("trace").is_dir();
    let no_trace = no_trace.or_else(|| read_stopped_mark(run_folder));
    let evicted_segments: Vec<SegmentMeta> = indexed_segments
        .iter()
        .filter(|seg| {
            seg.segment_id > 0
                && parse_segment_id(&seg.filename) == Some(seg.segment_id)
                && !run_folder.join(segment_filename(seg.segment_id)).exists()
        })
        .cloned()
        .collect();

    if no_trace.as_ref().is_some_and(|mark| mark.reason == "never") {
        return Ok(ScannedTimeline {
            no_trace,
            steps: Vec::new(),
            evicted_segments,
            trace_dir_exists,
        });
    }

    let segment_files = collect_segment_files(run_folder, indexed_segments)?;
    let mut seg_reader = SegmentReader::new(segment_files);
    let mut req_reader = RequestLogReader::open(run_folder);

    let mut next_seg = seg_reader.next_record()?;
    let mut next_req = req_reader.next_entry()?;
    let mut last_step_id = 0_u64;
    let mut steps = Vec::new();

    loop {
        let take_seg = match (&next_seg, &next_req) {
            (None, None) => break,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (Some((_, seg_rec)), Some(req_entry)) => match req_entry.seq {
                Some(req_seq) => seg_rec.seq <= req_seq,
                None => true,
            },
        };
        if take_seg {
            let (segment_id, record) = next_seg.take().expect("invariant: checked Some above");
            next_seg = seg_reader.next_record()?;
            let step_id = if record.seq > last_step_id {
                record.seq
            } else {
                last_step_id.saturating_add(1)
            };
            last_step_id = step_id;
            let frame =
                verify_stored_artifact(record.frame.as_ref(), segment_id, record.seq, "frame");
            let dom_snapshot = verify_stored_artifact(
                record.dom_snapshot.as_ref(),
                segment_id,
                record.seq,
                "dom_snapshot",
            );
            let record_seq = Some(record.seq);
            let step = record.to_step(segment_id, step_id);
            steps.push(ScannedTimelineStep {
                step,
                record_seq,
                frame,
                dom_snapshot,
            });
        } else {
            let entry = next_req.take().expect("invariant: checked Some above");
            next_req = req_reader.next_entry()?;
            let step_id = match entry.seq {
                Some(seq) if seq > last_step_id => seq,
                _ => last_step_id.saturating_add(1),
            };
            last_step_id = step_id;
            steps.push(ScannedTimelineStep {
                step: entry.into_step(step_id),
                record_seq: None,
                frame: VerifiedArtifact::Absent,
                dom_snapshot: VerifiedArtifact::Absent,
            });
        }
    }

    Ok(ScannedTimeline {
        no_trace,
        steps,
        evicted_segments,
        trace_dir_exists,
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs on the engine TaskOwner blocking policy"
)]
pub(super) fn collect_segment_files(
    run_folder: &Path,
    indexed: &[SegmentMeta],
) -> io::Result<Vec<(u64, PathBuf)>> {
    let mut map: BTreeMap<u64, PathBuf> = BTreeMap::new();
    for seg in indexed {
        // Derive canonical path from `segment_id` rather than trusting
        // arbitrary SQLite filename text verbatim (defense in depth).
        if seg.segment_id > 0 && parse_segment_id(&seg.filename) == Some(seg.segment_id) {
            map.insert(
                seg.segment_id,
                run_folder.join(segment_filename(seg.segment_id)),
            );
        }
    }
    let trace_dir = run_folder.join("trace");
    match std::fs::read_dir(&trace_dir) {
        Ok(entries) => {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str()
                    && let Some(id) = parse_segment_id(name)
                {
                    map.entry(id).or_insert_with(|| entry.path());
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(map.into_iter().collect())
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs on the engine TaskOwner blocking policy"
)]
fn read_stopped_mark(run_folder: &Path) -> Option<NoTraceMark> {
    let bytes = std::fs::read(run_folder.join(RUN_TRACE_STOPPED)).ok()?;
    let stopped: TraceStopped = serde_json::from_slice(&bytes).ok()?;
    Some(NoTraceMark {
        mark: stopped.mark,
        reason: stopped.reason,
        folder: Some(stopped.folder),
        stopped_at: (!stopped.stopped_at.is_empty()).then_some(stopped.stopped_at),
    })
}
