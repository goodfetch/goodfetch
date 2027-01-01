//! Timeline reader and content-bound step artifact resolver (ADR 0031,
//! ADR 0140): merges append-only `trace/segment-NNNNNN.jsonl` segments with
//! `trace/requests.jsonl` on read so `requests.jsonl` never duplicates entries
//! and `run.timeline` pages deterministically by position.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead as _, BufReader, Cursor};
use std::path::{Path, PathBuf};

use goodfetch_protocol::home::{RUN_TRACE_REQUESTS, RUN_TRACE_STOPPED};
use goodfetch_protocol::run_trace::{
    NoTraceMark, RunTimelineResult, TIMELINE_PAGE_DEFAULT, TIMELINE_PAGE_MAX, TimelineKind,
    TimelineStep, TraceGap, TraceGapReason,
};
use serde_json::Value;

use super::segments::{SegmentMeta, TimelineRecord, parse_segment_id, segment_filename};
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
    pub(super) failure: Option<String>,
    pub(super) is_failure: bool,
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
            url: self.url,
            duration_ms: None,
            outcome,
            status: None,
            method: self.method,
            level: None,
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
    let failure = data
        .pointer("/failure/error/code")
        .and_then(Value::as_str)
        .or_else(|| data.pointer("/failure/error_text").and_then(Value::as_str))
        .or_else(|| data.get("error_text").and_then(Value::as_str))
        .or_else(|| data.get("reason").and_then(Value::as_str))
        .map(str::to_owned);
    let is_failure = event == "page.request_failed" || failure.is_some();
    Some(ParsedRequestLogEntry {
        seq,
        timestamp,
        event: event.to_owned(),
        url,
        method,
        page_id,
        failure,
        is_failure,
    })
}

enum LineSource {
    File(io::Lines<BufReader<File>>),
    Memory(io::Lines<BufReader<Cursor<Vec<u8>>>>),
}

impl LineSource {
    fn next_line(&mut self) -> Option<io::Result<String>> {
        match self {
            Self::File(lines) => lines.next(),
            Self::Memory(lines) => lines.next(),
        }
    }
}

/// Streaming reader over `trace/requests.jsonl` (from disk or archive bytes),
/// yielding network-relevant entries line-by-line without duplicating parse logic.
pub(super) struct RequestLogReader {
    lines: Option<LineSource>,
}

impl RequestLogReader {
    #[expect(
        clippy::disallowed_methods,
        reason = "runs on the engine TaskOwner blocking policy"
    )]
    pub(super) fn open(run_folder: &Path) -> Self {
        let lines = File::open(run_folder.join(RUN_TRACE_REQUESTS))
            .ok()
            .map(|file| LineSource::File(BufReader::new(file).lines()));
        Self { lines }
    }

    pub(super) fn from_bytes(bytes: Option<Vec<u8>>) -> Self {
        let lines = bytes.map(|data| LineSource::Memory(BufReader::new(Cursor::new(data)).lines()));
        Self { lines }
    }

    pub(super) fn next_entry(&mut self) -> io::Result<Option<ParsedRequestLogEntry>> {
        let Some(lines) = self.lines.as_mut() else {
            return Ok(None);
        };
        while let Some(line) = lines.next_line() {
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

/// Backing storage for one ordered Timeline segment stream.
pub(super) enum SegmentSource {
    Disk(PathBuf),
    Memory(Vec<u8>),
}

/// Streaming reader over ordered `trace/segment-NNNNNN.jsonl` sources, yielding
/// `(segment_id, record)` pairs lazily line-by-line.
struct SegmentReader {
    sources: std::vec::IntoIter<(u64, SegmentSource)>,
    current: Option<(u64, LineSource)>,
}

impl SegmentReader {
    fn new(sources: Vec<(u64, SegmentSource)>) -> Self {
        Self {
            sources: sources.into_iter(),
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
                while let Some(line) = lines.next_line() {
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
            let Some((segment_id, source)) = self.sources.next() else {
                return Ok(None);
            };
            match source {
                SegmentSource::Disk(path) => {
                    if let Ok(file) = File::open(&path) {
                        self.current =
                            Some((segment_id, LineSource::File(BufReader::new(file).lines())));
                    }
                }
                SegmentSource::Memory(bytes) => {
                    self.current = Some((
                        segment_id,
                        LineSource::Memory(BufReader::new(Cursor::new(bytes)).lines()),
                    ));
                }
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
    /// Gaps already indexed in `trace_gaps` or observed on the live Run.
    pub indexed_gaps: &'a [TraceGap],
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

/// Maximum number of gap entries retained in `GapState` so long Continuous
/// crawls or repeated evictions keep gap memory and SQLite rows bounded
/// (`STYLE.md`).
pub(super) const MAX_TRACE_GAPS: usize = 256;

const fn is_coalescible_gap_reason(reason: &TraceGapReason) -> bool {
    matches!(
        reason,
        TraceGapReason::FramesEvicted
            | TraceGapReason::SegmentsEvicted
            | TraceGapReason::OversizedEntry
            | TraceGapReason::LowStorage
    )
}

fn sum_opt(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    match (left, right) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (a, b) => a.or(b),
    }
}

fn max_opt(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    match (left, right) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

fn merge_spanning_gap(left: &mut TraceGap, right: TraceGap) {
    left.from_seq = left.from_seq.min(right.from_seq);
    left.to_seq = left.to_seq.max(right.to_seq);
    left.dropped_entries = sum_opt(left.dropped_entries, right.dropped_entries);
    left.evicted_bytes = sum_opt(left.evicted_bytes, right.evicted_bytes);
    if right.recorded_at.is_some() {
        left.recorded_at = right.recorded_at;
    }
}

/// Sorts, deduplicates, coalesces contiguous/overlapping same-reason gaps
/// (`FramesEvicted`, `SegmentsEvicted`, `OversizedEntry`, `LowStorage`), and
/// enforces [`MAX_TRACE_GAPS`] in canonical sequence order. Contained
/// sub-ranges of the same coalescible reason are folded without
/// double-counting when merging SQLite rows with live `GapState` snapshots.
#[must_use]
pub(crate) fn normalize_gaps(mut gaps: Vec<TraceGap>) -> Vec<TraceGap> {
    if gaps.len() <= 1 {
        return gaps;
    }
    gaps.sort_by(|left, right| {
        left.reason
            .cmp(&right.reason)
            .then_with(|| left.from_seq.cmp(&right.from_seq))
            .then_with(|| right.to_seq.cmp(&left.to_seq))
    });
    let mut merged: Vec<TraceGap> = Vec::with_capacity(gaps.len());
    for gap in gaps {
        if let Some(prev) = merged.last_mut()
            && prev.reason == gap.reason
        {
            if prev.from_seq == gap.from_seq && prev.to_seq == gap.to_seq {
                prev.dropped_entries = max_opt(prev.dropped_entries, gap.dropped_entries);
                prev.evicted_bytes = max_opt(prev.evicted_bytes, gap.evicted_bytes);
                if prev.recorded_at.is_none() {
                    prev.recorded_at = gap.recorded_at;
                }
                continue;
            }
            if is_coalescible_gap_reason(&gap.reason) {
                if gap.to_seq <= prev.to_seq {
                    prev.dropped_entries = max_opt(prev.dropped_entries, gap.dropped_entries);
                    prev.evicted_bytes = max_opt(prev.evicted_bytes, gap.evicted_bytes);
                    prev.recorded_at = prev.recorded_at.take().or(gap.recorded_at);
                    continue;
                }
                if gap.from_seq == prev.to_seq.saturating_add(1) {
                    merge_spanning_gap(prev, gap);
                    continue;
                }
                if gap.from_seq <= prev.to_seq {
                    prev.to_seq = prev.to_seq.max(gap.to_seq);
                    prev.dropped_entries = max_opt(prev.dropped_entries, gap.dropped_entries);
                    prev.evicted_bytes = max_opt(prev.evicted_bytes, gap.evicted_bytes);
                    if gap.recorded_at.is_some() {
                        prev.recorded_at = gap.recorded_at;
                    }
                    continue;
                }
            }
        }
        merged.push(gap);
    }
    sort_gaps_canonical(&mut merged);
    bound_gaps(&mut merged);
    merged
}

fn sort_gaps_canonical(gaps: &mut [TraceGap]) {
    gaps.sort_by(|left, right| {
        left.from_seq
            .cmp(&right.from_seq)
            .then_with(|| left.to_seq.cmp(&right.to_seq))
            .then_with(|| left.reason.cmp(&right.reason))
    });
}

fn bound_gaps(gaps: &mut Vec<TraceGap>) {
    if gaps.len() <= MAX_TRACE_GAPS {
        return;
    }
    while gaps.len() > MAX_TRACE_GAPS {
        let Some((first_idx, second_idx)) = find_oldest_coalescible_pair(gaps) else {
            break;
        };
        let second = gaps.remove(second_idx);
        merge_spanning_gap(&mut gaps[first_idx], second);
    }
    sort_gaps_canonical(gaps);
}

/// Inserts `incoming` into `gaps`, coalescing contiguous/overlapping
/// same-reason eviction/bounding/low-storage gaps and enforcing
/// [`MAX_TRACE_GAPS`] by folding the two oldest gaps of a coalescible reason
/// when exceeded.
pub(super) fn coalesce_gap_into_list(gaps: &mut Vec<TraceGap>, incoming: TraceGap) {
    if is_coalescible_gap_reason(&incoming.reason) {
        if let Some(last) = gaps.last_mut()
            && last.reason == incoming.reason
            && incoming.from_seq == last.to_seq.saturating_add(1)
        {
            merge_spanning_gap(last, incoming);
            return;
        }
        gaps.push(incoming);
        *gaps = normalize_gaps(std::mem::take(gaps));
        return;
    }
    gaps.push(incoming);
    bound_gaps(gaps);
}

fn find_oldest_coalescible_pair(gaps: &[TraceGap]) -> Option<(usize, usize)> {
    for first in 0..gaps.len() {
        let reason = &gaps[first].reason;
        if !is_coalescible_gap_reason(reason) {
            continue;
        }
        for (offset, candidate) in gaps[(first + 1)..].iter().enumerate() {
            if &candidate.reason == reason {
                return Some((first, first + 1 + offset));
            }
        }
    }
    None
}

fn merge_gaps(
    indexed: &[TraceGap],
    no_trace: Option<&NoTraceMark>,
    last_step_id: u64,
) -> Vec<TraceGap> {
    let mut gaps: Vec<TraceGap> = indexed.to_vec();
    if let Some(mark) = no_trace
        && let Some(reason) = super::stop_gap_reason(&mark.reason)
        && !gaps.iter().any(|g| g.reason == reason)
    {
        let non_stop_gap_max = gaps
            .iter()
            .filter(|g| {
                !matches!(
                    g.reason,
                    TraceGapReason::CriticalStorage | TraceGapReason::WriteFailed
                )
            })
            .map(|g| g.to_seq)
            .max()
            .unwrap_or(0);
        let at = last_step_id.max(non_stop_gap_max).saturating_add(1);
        gaps.push(TraceGap {
            from_seq: at,
            to_seq: at,
            reason,
            dropped_entries: None,
            evicted_bytes: None,
            recorded_at: mark.stopped_at.clone(),
        });
    }
    normalize_gaps(gaps)
}

struct TimelineMerge {
    seg_reader: SegmentReader,
    req_reader: RequestLogReader,
    next_seg: Option<(u64, TimelineRecord)>,
    next_req: Option<ParsedRequestLogEntry>,
    last_step_id: u64,
}

impl TimelineMerge {
    fn from_sources(
        segment_sources: Vec<(u64, SegmentSource)>,
        mut req_reader: RequestLogReader,
    ) -> io::Result<Self> {
        let mut seg_reader = SegmentReader::new(segment_sources);
        let next_seg = seg_reader.next_record()?;
        let next_req = req_reader.next_entry()?;
        Ok(Self {
            seg_reader,
            req_reader,
            next_seg,
            next_req,
            last_step_id: 0,
        })
    }

    fn next_step(&mut self) -> io::Result<Option<TimelineStep>> {
        let take_seg = match (&self.next_seg, &self.next_req) {
            (None, None) => return Ok(None),
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (Some((_, seg_rec)), Some(req_entry)) => match req_entry.seq {
                Some(req_seq) => seg_rec.seq <= req_seq,
                None => true,
            },
        };
        if take_seg {
            let (segment_id, record) = self.next_seg.take().expect("invariant: checked Some above");
            self.next_seg = self.seg_reader.next_record()?;
            let step_id = if record.seq > self.last_step_id {
                record.seq
            } else {
                self.last_step_id.saturating_add(1)
            };
            self.last_step_id = step_id;
            Ok(Some(record.to_step(segment_id, step_id)))
        } else {
            let entry = self.next_req.take().expect("invariant: checked Some above");
            self.next_req = self.req_reader.next_entry()?;
            let step_id = match entry.seq {
                Some(seq) if seq > self.last_step_id => seq,
                _ => self.last_step_id.saturating_add(1),
            };
            self.last_step_id = step_id;
            Ok(Some(entry.into_step(step_id)))
        }
    }

    fn drain_max_step_id(&mut self) -> io::Result<u64> {
        while self.next_step()?.is_some() {}
        Ok(self.last_step_id)
    }
}

/// Source-independent inputs for [`read_timeline_core`], shared between direct
/// Run-folder reads and registered `run-trace` archive reads.
pub(super) struct TimelineCoreArgs<'a> {
    pub(super) segment_sources: Vec<(u64, SegmentSource)>,
    pub(super) request_log: RequestLogReader,
    pub(super) max_indexed_segment_seq: u64,
    pub(super) indexed_gaps: &'a [TraceGap],
    pub(super) no_trace: Option<NoTraceMark>,
    pub(super) run_ended: bool,
    pub(super) after: Option<u64>,
    pub(super) limit: Option<u32>,
    pub(super) kinds: Option<&'a [TimelineKind]>,
}

/// Core Timeline merge, pagination, kind filtering, and gap-synthesis engine
/// shared by direct folder reads and registered `run-trace` archive reads.
pub(super) fn read_timeline_core(args: TimelineCoreArgs<'_>) -> io::Result<RunTimelineResult> {
    if let Some(mark) = &args.no_trace
        && matches!(mark.reason.as_str(), "never" | "not_needed")
    {
        return Ok(RunTimelineResult {
            no_trace: Some(mark.clone()),
            steps: Vec::new(),
            gaps: Vec::new(),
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

    let mut merge = TimelineMerge::from_sources(args.segment_sources, args.request_log)?;
    let mut matched: Vec<TimelineStep> = Vec::with_capacity(limit.saturating_add(1));

    while matched.len() <= limit {
        let Some(step) = merge.next_step()? else {
            break;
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
    let missing_stop_gap = args
        .no_trace
        .as_ref()
        .and_then(|mark| super::stop_gap_reason(&mark.reason))
        .is_some_and(|reason| !args.indexed_gaps.iter().any(|g| g.reason == reason));
    let mut stop_fallback_seq = merge.last_step_id;
    if missing_stop_gap {
        if has_more {
            stop_fallback_seq = merge.drain_max_step_id()?;
        }
        stop_fallback_seq = stop_fallback_seq.max(args.max_indexed_segment_seq);
    }
    let gaps = merge_gaps(args.indexed_gaps, args.no_trace.as_ref(), stop_fallback_seq);

    Ok(RunTimelineResult {
        no_trace: args.no_trace,
        steps: matched,
        gaps,
        next_after,
        ended,
    })
}

/// Reads one paged slice of the Run's Timeline from segments + `requests.jsonl`.
///
/// # Errors
///
/// Returns an I/O error if reading trace files fails unexpectedly.
pub fn read_timeline(args: TimelineRead<'_>) -> io::Result<RunTimelineResult> {
    let no_trace = args.no_trace.or_else(|| read_stopped_mark(args.run_folder));
    if let Some(mark) = &no_trace
        && matches!(mark.reason.as_str(), "never" | "not_needed")
    {
        return Ok(RunTimelineResult {
            no_trace: Some(mark.clone()),
            steps: Vec::new(),
            gaps: Vec::new(),
            next_after: None,
            ended: true,
        });
    }
    let segment_sources = collect_segment_files(args.run_folder, args.indexed_segments)?
        .into_iter()
        .map(|(id, path)| (id, SegmentSource::Disk(path)))
        .collect();
    let max_indexed_segment_seq = args
        .indexed_segments
        .iter()
        .map(|s| s.last_seq)
        .max()
        .unwrap_or(0);
    read_timeline_core(TimelineCoreArgs {
        segment_sources,
        request_log: RequestLogReader::open(args.run_folder),
        max_indexed_segment_seq,
        indexed_gaps: args.indexed_gaps,
        no_trace,
        run_ended: args.run_ended,
        after: args.after,
        limit: args.limit,
        kinds: args.kinds,
    })
}

/// Resolves and verifies one content-bound step artifact from any buffered
/// JSONL segment reader. Shared between direct folder reads and registered
/// `run-trace` archive reads.
pub(super) fn read_step_artifact_from_reader<R: io::BufRead>(
    reader: R,
    parsed: ParsedHandle,
    expected_digest: &str,
) -> io::Result<Option<(String, Vec<u8>, String)>> {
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
    read_step_artifact_from_reader(BufReader::new(file), parsed, expected_digest)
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
pub(super) fn read_stopped_file(run_folder: &Path) -> Option<TraceStopped> {
    let bytes = std::fs::read(run_folder.join(RUN_TRACE_STOPPED)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn read_stopped_mark(run_folder: &Path) -> Option<NoTraceMark> {
    let stopped = read_stopped_file(run_folder)?;
    Some(stopped.to_no_trace_mark())
}
