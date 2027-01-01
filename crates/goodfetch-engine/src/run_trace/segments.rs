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
use goodfetch_protocol::catalog::Form;
use goodfetch_protocol::connection::CallCancelledDetails;
use goodfetch_protocol::home::RUN_TRACE_SEGMENT_PREFIX;
use goodfetch_protocol::run_trace::{
    TimelineArtifact, TimelineException, TimelineKind, TimelinePauseEnded, TimelineStep,
};
use goodfetch_protocol::settings::SettingsLayer;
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
    /// Canonical catalog operation name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    /// Client form in which `name` is spelled (ADR 0099).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_form: Option<Form>,
    /// Optional session ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Optional canonical target (e.g. canonical locator or crawl Label).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Optional URL associated with this step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Optional duration in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Optional outcome or error code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// True when cancelled by the program's own `$/cancel` (ADR 0080).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancelled: Option<bool>,
    /// Details when ended by `call_cancelled` (ADR 0113).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_cancelled: Option<CallCancelledDetails>,
    /// How a Human pause ended (ADRs 0102 and 0113).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_ended: Option<TimelinePauseEnded>,
    /// Program exception type and message on handler, Hook, Agent tool, or Success check failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exception: Option<TimelineException>,
    /// Hook stage name (ADR 0104).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    /// Settings layer for a setting changed on resume (ADR 0102).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<SettingsLayer>,
    /// Reason for a Lent page end, refused command, pause, or consent decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Person or Decision provider acting on this step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    /// Destination URL of a navigation beside `page_navigated_during_call` (ADR 0114).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub navigated_to: Option<String>,
    /// True when a network request bypassed the page's Fetch gate (ADR 0089).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ungated: Option<bool>,
    /// True when a network request came from a service worker (ADR 0121).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_worker: Option<bool>,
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
            operation: None,
            client_form: None,
            session_id: None,
            target: None,
            url: None,
            duration_ms: None,
            outcome: None,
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
            service_worker: None,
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
            operation: self.operation.clone(),
            client_form: self.client_form,
            session_id: self.session_id.clone(),
            target: self.target.clone(),
            url: self.url.clone(),
            duration_ms: self.duration_ms,
            outcome: self.outcome.clone(),
            cancelled: self.cancelled,
            call_cancelled: self.call_cancelled.clone(),
            pause_ended: self.pause_ended.clone(),
            exception: self.exception.clone(),
            stage: self.stage.clone(),
            layer: self.layer,
            reason: self.reason.clone(),
            actor: self.actor.clone(),
            navigated_to: self.navigated_to.clone(),
            ungated: self.ungated,
            service_worker: self.service_worker,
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
    writer: BufWriter<File>,
}

/// Single buffered segment writer owned by the Run trace actor (`Files`).
pub(super) struct SegmentWriter {
    next_segment_id: u64,
    initialized: bool,
    first_open_tried: bool,
    current: Option<OpenSegment>,
    completed: Vec<SegmentMeta>,
    total_lines: u64,
}

impl SegmentWriter {
    pub(super) const fn new() -> Self {
        Self {
            next_segment_id: 1,
            initialized: false,
            first_open_tried: false,
            current: None,
            completed: Vec::new(),
            total_lines: 0,
        }
    }

    /// Scans `<run_folder>/trace/` once on first write so a resumed Run opens
    /// the next segment number rather than overwriting an earlier segment.
    #[expect(
        clippy::disallowed_methods,
        reason = "runs on the RunTrace blocking actor thread once on first segment open"
    )]
    fn discover_next_segment(&mut self, run_folder: &Path) {
        if self.initialized {
            return;
        }
        self.initialized = true;
        // Fast path for fresh Runs: checking `segment-000001.jsonl` via `stat`
        // avoids opening the `trace/` directory (`E5` strace accounting).
        if !run_folder.join(segment_filename(1)).exists() {
            return;
        }
        let trace_dir = run_folder.join("trace");
        if let Ok(entries) = std::fs::read_dir(&trace_dir) {
            let mut max_id = 0_u64;
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str()
                    && let Some(id) = parse_segment_id(name)
                {
                    max_id = max_id.max(id);
                }
            }
            if max_id > 0 {
                self.next_segment_id = max_id.saturating_add(1);
            }
        }
    }

    /// Appends one masked JSONL `line` for `seq`, rolling over to a new
    /// segment when the active segment would exceed [`SEGMENT_MAX_BYTES`].
    /// Returns `Some(closed_meta)` if a segment rolled over and closed.
    pub(super) fn append(
        &mut self,
        run_folder: &Path,
        work: &CountedWork,
        made_dir: &mut bool,
        dir_tried: &mut bool,
        seq: u64,
        line: &[u8],
    ) -> io::Result<Option<SegmentMeta>> {
        let mut rolled = None;
        let line_len = u64::try_from(line.len()).unwrap_or(u64::MAX);
        if let Some(open) = &self.current
            && open.meta.entry_count > 0
            && open.meta.bytes.saturating_add(line_len) > SEGMENT_MAX_BYTES
        {
            let mut old = self.current.take().expect("invariant: checked Some above");
            old.writer.flush()?;
            old.meta.closed = true;
            self.completed.push(old.meta.clone());
            rolled = Some(old.meta);
        }

        if self.current.is_none() {
            self.discover_next_segment(run_folder);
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
                },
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
        self.total_lines = self.total_lines.saturating_add(1);
        Ok(rolled)
    }

    pub(super) fn flush(&mut self) -> io::Result<()> {
        if let Some(open) = &mut self.current {
            open.writer.flush()?;
        }
        Ok(())
    }

    pub(super) fn discard_current(&mut self) {
        if let Some(open) = self.current.take() {
            drop(open.writer.into_parts());
        }
    }

    pub(super) fn stop_and_close(&mut self) -> Option<(String, u64)> {
        let open = self.current.take()?;
        let name = open.meta.filename;
        let count = open.meta.entry_count;
        let mut writer = open.writer;
        let _ = writer.flush();
        (count > 0).then_some((name, count))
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
