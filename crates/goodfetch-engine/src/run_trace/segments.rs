//! Append-only Run trace Timeline segments (ADR 0031, ADR 0140's E5):
//! frames, DOM snapshots, actions, Effects, console messages, and completed
//! network entries multiplex into `trace/segment-NNNNNN.jsonl` directly inside
//! `trace/` (never a nested subfolder, preserving `E5.run_file_opens <= 4` and
//! strace accounting).

use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write as _};
use std::path::Path;

use data_encoding::{BASE64, HEXLOWER};
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::home::RUN_TRACE_SEGMENT_PREFIX;
use goodfetch_protocol::run_trace::{TimelineArtifact, TimelineKind, TimelineStep};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::{BUFFER, opening};

/// Maximum size in bytes of one append-only Timeline segment before rollover
/// (16 MiB).
pub const SEGMENT_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Relative path inside a Run folder for segment `segment_id`
/// (`trace/segment-000001.jsonl`).
#[must_use]
pub fn segment_filename(segment_id: u64) -> String {
    format!("{RUN_TRACE_SEGMENT_PREFIX}{segment_id:06}.jsonl")
}

/// Parses a segment number from either `trace/segment-000001.jsonl` or
/// `segment-000001.jsonl`.
#[must_use]
pub fn parse_segment_id(name: &str) -> Option<u64> {
    let bare = name.strip_prefix("trace/").unwrap_or(name);
    let rest = bare.strip_prefix("segment-")?;
    let digits = rest.strip_suffix(".jsonl")?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Metadata for one append-only segment, indexed into run state's
/// `trace_segments` table on rollover and Run end (never per action; E5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentMeta {
    /// 1-based monotonic segment number.
    pub segment_id: u64,
    /// Relative path inside the Run folder (`trace/segment-000001.jsonl`).
    pub filename: String,
    /// First Timeline sequence number in this segment.
    pub first_seq: u64,
    /// Last Timeline sequence number in this segment.
    pub last_seq: u64,
    /// Number of entries written to this segment.
    pub entry_count: u64,
    /// Byte length written to this segment.
    pub bytes: u64,
    /// Whether this segment has been closed/rolled over.
    pub closed: bool,
    /// Whether this segment contains any visual frame records or artifacts
    /// (used by video-first `trace.max_size` eviction).
    pub has_frames: bool,
}

/// Binary or JSON artifact stored inline inside a Timeline segment entry so
/// frames and DOM snapshots open zero extra files (`E5.file_opens == 0`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredArtifact {
    /// MIME media type (e.g. `image/jpeg`, `application/json`).
    pub content_type: String,
    /// Exact decoded byte length.
    pub size: u64,
    /// Lowercase SHA-256 hex digest of the decoded bytes.
    pub digest: String,
    /// Standard Base64 encoding of the artifact bytes.
    pub data_base64: String,
}

impl StoredArtifact {
    /// Builds a [`StoredArtifact`] from raw bytes.
    #[must_use]
    pub fn from_bytes(content_type: impl Into<String>, bytes: &[u8]) -> Self {
        let digest = HEXLOWER.encode(&Sha256::digest(bytes));
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        Self {
            content_type: content_type.into(),
            size,
            digest,
            data_base64: BASE64.encode(bytes),
        }
    }

    /// Builds a [`StoredArtifact`] from already-Base64-encoded bytes (such as
    /// CDP `Page.captureScreenshot` or `Page.screencastFrame` JPEG payloads).
    #[must_use]
    pub fn from_base64(content_type: impl Into<String>, data_base64: String) -> Option<Self> {
        let decoded = BASE64.decode(data_base64.as_bytes()).ok()?;
        let digest = HEXLOWER.encode(&Sha256::digest(&decoded));
        let size = u64::try_from(decoded.len()).unwrap_or(u64::MAX);
        Some(Self {
            content_type: content_type.into(),
            size,
            digest,
            data_base64,
        })
    }

    /// Projects this stored artifact into its wire [`TimelineArtifact`] handle.
    #[must_use]
    pub fn to_handle(&self, segment_id: u64, seq: u64, kind: &str) -> TimelineArtifact {
        TimelineArtifact {
            handle_id: format!("seg-{segment_id:06}:{seq}:{kind}"),
            kind: kind.to_owned(),
            content_type: self.content_type.clone(),
            size: self.size,
            digest: self.digest.clone(),
        }
    }

    /// Decodes the stored artifact bytes and verifies their SHA-256 digest.
    #[must_use]
    pub fn decode_verified(&self, expected_digest: &str) -> Option<Vec<u8>> {
        if self.digest != expected_digest {
            return None;
        }
        let bytes = BASE64.decode(self.data_base64.as_bytes()).ok()?;
        let actual = HEXLOWER.encode(&Sha256::digest(&bytes));
        (actual == expected_digest).then_some(bytes)
    }
}

/// Extra network metadata kept on `TimelineKind::Network` records so HAR 1.2
/// can be synthesized on read/export without writing a second per-request log.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkTraceDetail {
    /// Resource type (e.g. `document`, `xhr`, `fetch`, `script`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_type: Option<String>,
    /// Response MIME content type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// Decoded or wire response body size in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_size: Option<u64>,
    /// Fetch tier (`browser`, `http`, `light_browser`, etc.) for ADR 0093.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    /// Request headers `(name, value)` if recorded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub request_headers: Vec<(String, String)>,
    /// Response headers `(name, value)` if recorded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub response_headers: Vec<(String, String)>,
}

/// One JSONL record written into `trace/segment-NNNNNN.jsonl`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineRecord {
    /// Monotonic 1-based sequence number across the Run's trace.
    pub seq: u64,
    /// Step kind.
    pub kind: TimelineKind,
    /// RFC 3339 UTC timestamp.
    pub timestamp: String,
    /// Optional page ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_id: Option<String>,
    /// Optional action, effect, or event name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Optional URL associated with this step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Optional duration in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Optional outcome or error code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// Optional HTTP status code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// Optional HTTP method.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    /// Optional console level or fetch tier label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<String>,
    /// Optional concise text or console message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Optional network metadata for HAR synthesis on read/export.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkTraceDetail>,
    /// Optional captured visual frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<StoredArtifact>,
    /// Optional captured DOM snapshot (`DOMSnapshot.captureSnapshot`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dom_snapshot: Option<StoredArtifact>,
}

impl TimelineRecord {
    /// Creates an empty [`TimelineRecord`] of `kind` ready for field
    /// overrides via struct update syntax (`seq: 0` and empty `timestamp` are
    /// filled by [`super::RunTrace::timeline_append`] / `timeline_enqueue`).
    #[must_use]
    pub const fn new(kind: TimelineKind) -> Self {
        Self {
            seq: 0,
            kind,
            timestamp: String::new(),
            page_id: None,
            name: None,
            url: None,
            duration_ms: None,
            outcome: None,
            status: None,
            method: None,
            level: None,
            message: None,
            network: None,
            frame: None,
            dom_snapshot: None,
        }
    }

    /// Converts this stored record into a wire [`TimelineStep`], replacing raw
    /// artifact payloads with content-bound handles.
    #[must_use]
    pub fn to_step(&self, segment_id: u64, step_id: u64) -> TimelineStep {
        TimelineStep {
            step_id,
            kind: self.kind.clone(),
            timestamp: self.timestamp.clone(),
            page_id: self.page_id.clone(),
            name: self.name.clone(),
            url: self.url.clone(),
            duration_ms: self.duration_ms,
            outcome: self.outcome.clone(),
            status: self.status,
            method: self.method.clone(),
            level: self.level.clone(),
            message: self.message.clone(),
            frame: self
                .frame
                .as_ref()
                .map(|art| art.to_handle(segment_id, self.seq, "frame")),
            dom_snapshot: self
                .dom_snapshot
                .as_ref()
                .map(|art| art.to_handle(segment_id, self.seq, "dom_snapshot")),
        }
    }
}

struct OpenSegment {
    meta: SegmentMeta,
    flushed_meta: Option<SegmentMeta>,
    writer: BufWriter<File>,
}

/// How [`SegmentWriter`] initializes segment numbering on a Run.
pub(super) enum SegmentResumeMode {
    /// Fresh Run: starts at segment 1 with zero directory scans (`E5`).
    Fresh,
    /// Resumed Run without pre-scanned disk metadata: scans `<run_folder>/trace/`
    /// for all surviving `segment-*.jsonl` files on first write or end finalization.
    ScanOnFirstWrite { min_next_segment_id: u64 },
    /// Resumed Run whose disk segments were already scanned once during open.
    Preloaded {
        completed: Vec<SegmentMeta>,
        min_next_segment_id: u64,
        last_written_seq: u64,
    },
}

/// Single buffered segment writer owned by the Run trace actor (`Files`).
pub(super) struct SegmentWriter {
    next_segment_id: u64,
    segment_max_bytes: u64,
    initialized: bool,
    first_open_tried: bool,
    current: Option<OpenSegment>,
    completed: Vec<SegmentMeta>,
    last_written_seq: u64,
    total_lines: u64,
}

impl SegmentWriter {
    pub(super) fn new(segment_max_bytes: u64, mode: SegmentResumeMode) -> Self {
        match mode {
            SegmentResumeMode::Fresh => Self {
                next_segment_id: 1,
                segment_max_bytes,
                initialized: true,
                first_open_tried: false,
                current: None,
                completed: Vec::new(),
                last_written_seq: 0,
                total_lines: 0,
            },
            SegmentResumeMode::ScanOnFirstWrite {
                min_next_segment_id,
            } => Self {
                next_segment_id: min_next_segment_id.max(1),
                segment_max_bytes,
                initialized: false,
                first_open_tried: false,
                current: None,
                completed: Vec::new(),
                last_written_seq: 0,
                total_lines: 0,
            },
            SegmentResumeMode::Preloaded {
                mut completed,
                min_next_segment_id,
                last_written_seq,
            } => {
                completed.retain(|seg| seg.entry_count > 0);
                let disk_next = completed
                    .iter()
                    .map(|seg| seg.segment_id)
                    .max()
                    .map_or(1, |id| id.saturating_add(1));
                let disk_last_seq = completed.iter().map(|seg| seg.last_seq).max().unwrap_or(0);
                Self {
                    next_segment_id: min_next_segment_id.max(disk_next).max(1),
                    segment_max_bytes,
                    initialized: true,
                    first_open_tried: false,
                    current: None,
                    completed,
                    last_written_seq: last_written_seq.max(disk_last_seq),
                    total_lines: 0,
                }
            }
        }
    }

    pub(super) fn completed(&self) -> &[SegmentMeta] {
        &self.completed
    }

    pub(super) fn completed_mut(&mut self) -> &mut Vec<SegmentMeta> {
        &mut self.completed
    }

    pub(super) fn active_bytes(&self) -> u64 {
        self.current.as_ref().map_or(0, |open| open.meta.bytes)
    }

    pub(super) fn active_segment_id(&self) -> Option<u64> {
        self.current.as_ref().map(|open| open.meta.segment_id)
    }

    pub(super) fn next_segment_id(&self) -> u64 {
        self.next_segment_id
    }

    pub(super) fn observe_disk_segment_id(&mut self, segment_id: u64) {
        self.next_segment_id = self.next_segment_id.max(segment_id.saturating_add(1));
    }

    pub(super) fn active_has_frames(&self) -> bool {
        self.current
            .as_ref()
            .is_some_and(|open| open.meta.has_frames)
    }

    pub(super) fn last_seq(&self) -> u64 {
        let active = self.current.as_ref().map_or(0, |open| open.meta.last_seq);
        let closed = self
            .completed
            .iter()
            .map(|seg| seg.last_seq)
            .max()
            .unwrap_or(0);
        self.last_written_seq.max(active).max(closed)
    }

    /// Scans `<run_folder>/trace/` once on a resumed Run that was not preloaded,
    /// discovering all surviving `segment-*.jsonl` files (even when
    /// `segment-000001.jsonl` was already evicted by `trace.max_size`).
    /// Fresh Runs are already `initialized` and perform zero filesystem calls
    /// (`E5` strace accounting).
    pub(super) fn ensure_initialized(&mut self, run_folder: &Path) {
        if self.initialized {
            return;
        }
        self.initialized = true;
        let scan = scan_disk_segments(run_folder);
        if scan.max_segment_id > 0 {
            self.next_segment_id = self
                .next_segment_id
                .max(scan.max_segment_id.saturating_add(1));
        }
        self.last_written_seq = self.last_written_seq.max(scan.max_seq);
        self.completed = scan.segments;
    }

    /// Appends one masked JSONL `line` for `seq`, rolling over to a new
    /// segment when the active segment would exceed `self.segment_max_bytes`.
    /// Returns `Some(closed_meta)` if a segment rolled over and closed.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal writer helper avoiding temporary state structs on hot append path"
    )]
    pub(super) fn append(
        &mut self,
        run_folder: &Path,
        work: &CountedWork,
        made_dir: &mut bool,
        dir_tried: &mut bool,
        seq: u64,
        line: &[u8],
        has_frames: bool,
    ) -> io::Result<Option<SegmentMeta>> {
        let mut rolled = None;
        let line_len = u64::try_from(line.len()).unwrap_or(u64::MAX);
        if let Some(open) = self.current.as_mut()
            && open.meta.entry_count > 0
            && open.meta.bytes.saturating_add(line_len) > self.segment_max_bytes
        {
            open.writer.flush()?;
            let mut old = self.current.take().expect("invariant: checked Some above");
            old.meta.closed = true;
            self.last_written_seq = self.last_written_seq.max(old.meta.last_seq);
            self.completed.push(old.meta.clone());
            rolled = Some(old.meta);
        }

        if self.current.is_none() {
            self.ensure_initialized(run_folder);
            let segment_id = self.next_segment_id;
            self.next_segment_id = self.next_segment_id.saturating_add(1);
            let filename = segment_filename(segment_id);
            let path = run_folder.join(&filename);
            if !*made_dir {
                if let Some(folder) = path.parent() {
                    work.create_dir_all(opening(dir_tried), folder)?;
                }
                *made_dir = true;
            }
            let row = if self.first_open_tried {
                Row::RunTraceFileOpens
            } else {
                self.first_open_tried = true;
                Row::RunTraceRunFileOpens
            };
            let file = work.open_file(row, OpenOptions::new().create(true).append(true), &path)?;
            self.current = Some(OpenSegment {
                meta: SegmentMeta {
                    segment_id,
                    filename,
                    first_seq: seq,
                    last_seq: seq,
                    entry_count: 0,
                    bytes: 0,
                    closed: false,
                    has_frames: false,
                },
                flushed_meta: None,
                writer: BufWriter::with_capacity(BUFFER, file),
            });
        }

        let open = self
            .current
            .as_mut()
            .expect("invariant: current segment was just opened");
        open.writer.write_all(line)?;
        if open.meta.entry_count == 0 {
            open.meta.first_seq = seq;
        }
        open.meta.last_seq = seq;
        open.meta.entry_count = open.meta.entry_count.saturating_add(1);
        open.meta.bytes = open.meta.bytes.saturating_add(line_len);
        open.meta.has_frames |= has_frames;
        self.total_lines = self.total_lines.saturating_add(1);
        Ok(rolled)
    }

    /// Flushes and closes the active segment into `completed` (used at Run end
    /// and when active-segment frames must be stripped before evicting
    /// non-video segments).
    pub(super) fn close_active_for_end(&mut self) -> io::Result<Option<SegmentMeta>> {
        if let Some(open) = self.current.as_mut() {
            open.writer.flush()?;
            let mut open = self.current.take().expect("invariant: checked Some above");
            if open.meta.entry_count > 0 {
                open.meta.closed = true;
                self.last_written_seq = self.last_written_seq.max(open.meta.last_seq);
                let closed = open.meta.clone();
                self.completed.push(open.meta);
                return Ok(Some(closed));
            }
        }
        Ok(None)
    }

    pub(super) fn flush(&mut self) -> io::Result<()> {
        if let Some(open) = &mut self.current {
            open.writer.flush()?;
            if open.meta.entry_count > 0 {
                open.flushed_meta = Some(open.meta.clone());
                self.last_written_seq = self.last_written_seq.max(open.meta.last_seq);
            }
        }
        Ok(())
    }

    /// Discards the active buffered writer without flushing unwritten bytes
    /// after an I/O failure, while preserving any previously flushed non-empty
    /// segment metadata and `last_written_seq`.
    pub(super) fn discard_current(&mut self) {
        if let Some(open) = self.current.take() {
            if let Some(mut flushed) = open.flushed_meta {
                self.last_written_seq = self.last_written_seq.max(flushed.last_seq);
                if flushed.entry_count > 0 {
                    flushed.closed = true;
                    self.completed.push(flushed);
                }
            }
            drop(open.writer.into_parts());
        }
    }

    /// Flushes and closes the active segment on a diagnostic trace stop
    /// (`storage_critical` or `write_failed`), moving any flushed non-empty
    /// metadata into `completed` so SQLite indexing and stop-gap sequence
    /// numbers stay accurate.
    pub(super) fn stop_and_close(&mut self) -> Option<(String, u64)> {
        let mut open = self.current.take()?;
        if open.writer.flush().is_ok() {
            if open.meta.entry_count > 0 {
                let name = open.meta.filename.clone();
                let count = open.meta.entry_count;
                open.meta.closed = true;
                self.last_written_seq = self.last_written_seq.max(open.meta.last_seq);
                self.completed.push(open.meta);
                return Some((name, count));
            }
            return None;
        }
        drop(open.writer.into_parts());
        if let Some(mut flushed) = open.flushed_meta {
            self.last_written_seq = self.last_written_seq.max(flushed.last_seq);
            if flushed.entry_count > 0 {
                let name = flushed.filename.clone();
                let count = flushed.entry_count;
                flushed.closed = true;
                self.completed.push(flushed);
                return Some((name, count));
            }
        }
        None
    }

    /// Flushes the active segment and returns metadata for all completed plus
    /// active segments written by this actor.
    pub(super) fn snapshot_metas(&mut self) -> io::Result<Vec<SegmentMeta>> {
        self.flush()?;
        let mut out = self.completed.clone();
        if let Some(open) = &self.current
            && open.meta.entry_count > 0
        {
            out.push(open.meta.clone());
        }
        Ok(out)
    }
}

/// Typed result of scanning `<run_folder>/trace/segment-*.jsonl` on disk.
#[derive(Clone, Debug, Default)]
pub(crate) struct DiskSegmentScan {
    /// Surviving non-empty closed segments (`entry_count > 0`) in ascending
    /// `segment_id` order.
    pub(crate) segments: Vec<SegmentMeta>,
    /// Highest `segment_id` across ALL `trace/segment-*.jsonl` files on disk,
    /// including 0-byte or truncated trailing files with `entry_count == 0`.
    pub(crate) max_segment_id: u64,
    /// Highest Timeline `seq` across all scanned non-empty segments (`0` if none).
    pub(crate) max_seq: u64,
}

/// Scans `<run_folder>/trace/` for all surviving `segment-*.jsonl` files in
/// ascending `segment_id` order (even when `segment-000001.jsonl` was already
/// evicted by `trace.max_size`), ignoring 0-byte or truncated files in
/// `segments` while preserving `max_segment_id` and `max_seq`.
#[expect(
    clippy::disallowed_methods,
    reason = "runs under the Run blocking policy or trace actor only on resumed Runs or dead-owner abort"
)]
pub(crate) fn scan_disk_segments(run_folder: &Path) -> DiskSegmentScan {
    let trace_dir = run_folder.join("trace");
    let Ok(entries) = std::fs::read_dir(&trace_dir) else {
        return DiskSegmentScan::default();
    };
    let mut prior: Vec<(u64, String, std::path::PathBuf, u64)> = Vec::new();
    let mut max_segment_id = 0_u64;
    for entry in entries.flatten() {
        if let Some(name) = entry.file_name().to_str()
            && let Some(id) = parse_segment_id(name)
        {
            max_segment_id = max_segment_id.max(id);
            let bytes = entry.metadata().map_or(0, |m| m.len());
            prior.push((id, segment_filename(id), entry.path(), bytes));
        }
    }
    prior.sort_by_key(|(id, _, _, _)| *id);
    let mut segments = Vec::with_capacity(prior.len());
    let mut max_seq = 0_u64;
    for (segment_id, filename, path, bytes) in prior {
        let meta = scan_closed_segment_meta(segment_id, filename, &path, bytes);
        if meta.entry_count > 0 {
            max_seq = max_seq.max(meta.last_seq);
            segments.push(meta);
        }
    }
    DiskSegmentScan {
        segments,
        max_segment_id,
        max_seq,
    }
}

/// Preserves SQLite-indexed non-empty closed segments whose path still exists
/// on disk (for example a corrupt/unreadable file or injected directory fault)
/// when [`scan_disk_segments`] could not decode records from them, so cap
/// enforcement fails closed with `write_failed` instead of silently hiding the
/// I/O error. Unindexed 0-byte or truncated trailing files are never added.
pub(crate) fn merge_unreadable_indexed_segments(
    run_folder: &Path,
    disk_segments: &mut Vec<SegmentMeta>,
    sqlite_segments: Vec<SegmentMeta>,
) {
    let mut added = false;
    for mut seg in sqlite_segments {
        if seg.entry_count == 0
            || seg.segment_id == 0
            || parse_segment_id(&seg.filename) != Some(seg.segment_id)
            || disk_segments
                .iter()
                .any(|existing| existing.segment_id == seg.segment_id)
        {
            continue;
        }
        seg.filename = segment_filename(seg.segment_id);
        if std::fs::symlink_metadata(run_folder.join(&seg.filename)).is_ok() {
            disk_segments.push(seg);
            added = true;
        }
    }
    if added {
        disk_segments.sort_by_key(|seg| seg.segment_id);
    }
}

/// Returns whether regular segment file `path` decodes zero valid
/// [`TimelineRecord`] entries (for example a crash-truncated partial line).
/// Returns `false` if `path` cannot be opened so unreadable files are never
/// mistaken for empty tails.
#[expect(
    clippy::disallowed_methods,
    reason = "runs on the RunTrace blocking actor thread during cap enforcement"
)]
pub(super) fn segment_has_zero_entries(path: &Path) -> bool {
    use std::io::{BufRead as _, BufReader};

    let Ok(file) = File::open(path) else {
        return false;
    };
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if line.trim().is_empty() {
            continue;
        }
        if serde_json::from_str::<TimelineRecord>(&line).is_ok() {
            return false;
        }
    }
    true
}

/// Scans an existing closed segment file discovered on Run resume so cap
/// eviction can strip frames or evict older epochs accurately.
#[expect(
    clippy::disallowed_methods,
    reason = "runs on the RunTrace blocking actor thread only on resumed Runs with prior segments"
)]
fn scan_closed_segment_meta(
    segment_id: u64,
    filename: String,
    path: &Path,
    bytes: u64,
) -> SegmentMeta {
    use std::io::{BufRead as _, BufReader};

    let mut first_seq = 0_u64;
    let mut last_seq = 0_u64;
    let mut entry_count = 0_u64;
    let mut has_frames = false;
    if let Ok(file) = File::open(path) {
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(record) = serde_json::from_str::<TimelineRecord>(&line) {
                if entry_count == 0 {
                    first_seq = record.seq;
                } else {
                    first_seq = first_seq.min(record.seq);
                }
                last_seq = last_seq.max(record.seq);
                entry_count = entry_count.saturating_add(1);
                has_frames |= record.kind == TimelineKind::Frame || record.frame.is_some();
            }
        }
    }
    SegmentMeta {
        segment_id,
        filename,
        first_seq,
        last_seq,
        entry_count,
        bytes,
        closed: true,
        has_frames,
    }
}
