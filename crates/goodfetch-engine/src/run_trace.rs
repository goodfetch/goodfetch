//! The Run trace (ADRs 0047, 0085 and 0093): what a Run records beside its
//! outcomes, written by one writer per Run (ADR 0140's E5), [`RunTrace`],
//! into the Run's `trace/` folder.
//!
//! Size: one concern, the per-Run trace writer actor, its log entry types,
//! critical-storage stopping, and atomic trace-folder copying.
//!
//! Its kinds of entry:
//!
//! - **The Provenance log** (ADR 0047), `trace/provenance.jsonl`: one entry
//!   per action a page or a fetch tier took for the Run, written only when
//!   the Run's `provenance.log` is on (ADR 0138).
//! - **The request log**, `trace/requests.jsonl`: one JSON line per request
//!   event the engine records for a Run, each the event's catalog name and
//!   its data, as the event stream would carry it. A request that failed
//!   while no call waited for it, such as one the egress policy refused, is
//!   recorded here as `page.request_failed`, so a refusal is never a
//!   timeout: a page's with its `PageRequest`, and one the engine's own HTTP
//!   client sent for the Run, which no page sent, with the URL, method and
//!   failure it knows (`RequestFailed`). A request a site's service worker
//!   sent itself, which belongs to no page, is recorded as
//!   `service_worker.request` whether it went on or was refused (ADR 0121).
//!   A note of the engine's own on a response, which no event reports,
//!   such as a crawl's `crawl.retry_after_unparsable` (ADR 0118), is a
//!   line of the same shape.
//! - **The CDP command log** (spec #577), `trace/cdp-commands.jsonl`, while
//!   the Run's `browser.cdp_command_log` is on: one JSON line per command the
//!   engine sends a browser, its method only.
//! - **The raw call log** (ADR 0099, G8), `trace/calls.jsonl`: one JSON
//!   line per call a program made through its SDK's raw `call`, the call
//!   whose `_meta` carries `raw: true`, marked raw, with its operation,
//!   when it arrived and how it ended. A generated member's call writes
//!   nothing here.
//! - **The settings log** (ADR 0102), `trace/settings.jsonl`: one JSON line
//!   per setting a resume changed, with its key, the layer that sets it
//!   from the resume on and the run epoch the resume began, never its
//!   value.
//! - **The Plugin call log** (ADR 0033), `trace/plugin-calls.jsonl`: one
//!   JSON line per call a Plugin kind's driver made into an implementation,
//!   with the implementation, the kind, the method, the class the engine
//!   gave the call, its time and the Error code it failed with, if it did.
//! - **The Notification failure log** (ADRs 0027 and 0129; issue 3892),
//!   `trace/notifications.jsonl`: one JSON line per failed Notification
//!   delivery attempt, with the channel name, the failure name, the event ID,
//!   the event name, the attempt number, whether the failure is transient, and
//!   the UTC timestamp — next to the delivery ledger's settled outcome.
//!
//! Every Provenance, request-log, settings-log and Plugin-call line passes
//! through the Run's `Mask` as a kept output (spec #564): no value a Run
//! resolved is written, unless the Run's `security.redaction` is off.
//!
//! The writer is an actor of the Run's owner, started at the Run's first
//! entry, the Run's work, once, counted on `E5.run_spawns`. It holds one
//! buffered handle per file, its folder created and the file opened at that
//! file's first entry, the Run's work too, counted on `E5.run_file_opens`: an
//! entry creates no folder, opens no file and spawns no task, unless it
//! starts again a writer whose start failed (`E5.spawns`). On a diagnostic
//! open, write, or flush failure, the failed handle is discarded without
//! flushing, diagnostic tracing stops permanently with `"no_trace"`
//! (`reason: "write_failed"`), and subsequent diagnostic entries neither
//! reopen nor format (`E5.file_opens == 0`, `E5.spawns == 0`,
//! `E5.formatting_off == 0`), while essential WARC output on the same actor
//! continues unaffected. It writes what its mailbox held at once, each file's
//! lines in one `write` with no sync, and its buffer past 64 KiB; an awaited
//! entry returns once its line is written, so a read straight after the Call
//! that wrote it sees it and a process killed then has written it. The Run's
//! end stops the writer once it wrote what its mailbox held.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use data_encoding::BASE64;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::catalog::Event;
use goodfetch_protocol::home::{
    RUN_TRACE_CALLS, RUN_TRACE_CDP_COMMANDS, RUN_TRACE_NOTIFICATIONS, RUN_TRACE_PAUSES,
    RUN_TRACE_PLAN, RUN_TRACE_PLUGIN_CALLS, RUN_TRACE_PLUGIN_STREAMS, RUN_TRACE_PROVENANCE,
    RUN_TRACE_REQUESTS, RUN_TRACE_SEGMENT_PREFIX, RUN_TRACE_SETTINGS, RUN_TRACE_STOPPED,
};
use goodfetch_protocol::page::events::PAGE_REQUEST_FAILED;
use goodfetch_protocol::page::{RequestFailed, SERVICE_WORKER_REQUEST, ServiceWorkerRequest};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::run_trace::{
    DEFAULT_TRACE_MAX_SIZE, NoTraceMark, TimelineKind, TraceGap, TraceGapReason, TraceKeep,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{OnceCell, mpsc, oneshot};

use crate::clock::Clock;
use crate::durable;
use crate::mask::{Mask, Masks, Scope};
use crate::response_recording::SanitizedExchange;
use crate::sync::{Arc as SyncArc, AtomicBool, AtomicU64, Ordering};
use crate::tasks::{TaskOwner, TaskStarter};
use crate::wire;

/// JSON-RPC notification method carrying one Run trace line from a Browser
/// host back to its engine's Run trace (ticket #753).
pub const RUN_TRACE_NOTIFICATION: &str = "$/run_trace";

type AttachedMirror = Option<(mpsc::Sender<wire::Line>, TaskStarter)>;

/// Forwards a Browser host's Run trace lines over its active JSON-RPC
/// connection so Provenance, request logs and CDP command logs land in the
/// engine's Run trace in strict happens-before order before each RPC reply.
#[derive(Clone, Default, Debug)]
pub(crate) struct TraceMirror(Arc<crate::sync::Mutex<AttachedMirror>>);

impl TraceMirror {
    pub(crate) fn attach(&self, outgoing: mpsc::Sender<wire::Line>, owner: TaskStarter) {
        *self.0.lock() = Some((outgoing, owner));
    }

    pub(crate) fn detach(&self) {
        *self.0.lock() = None;
    }

    pub(crate) async fn send_notification(&self, method: &'static str, payload: &impl Serialize) {
        let sender = self.0.lock().as_ref().map(|(s, _)| s.clone());
        if let Some(sender) = sender {
            let bytes = wire::notification_line(method, payload);
            let _ = sender.send(wire::Line::from(bytes)).await;
        }
    }

    pub(crate) fn try_send_notification(&self, method: &'static str, payload: &impl Serialize) {
        if let Some((sender, _)) = self.0.lock().as_ref() {
            let bytes = wire::notification_line(method, payload);
            let _ = sender.try_send(wire::Line::from(bytes));
        }
    }

    /// Sends a notification non-blockingly on the fast path, falling back to a
    /// tracked async send when the bounded outgoing channel is full so critical
    /// lifecycle notifications (such as `$/human_pause_ended`) are never lost.
    pub(crate) fn send_notification_reliable(
        &self,
        method: &'static str,
        payload: &impl Serialize,
    ) {
        let attached = self.0.lock().clone();
        if let Some((sender, owner)) = attached {
            let bytes = wire::notification_line(method, payload);
            match sender.try_send(wire::Line::from(bytes)) {
                Ok(()) | Err(TrySendError::Closed(_)) => {}
                Err(TrySendError::Full(line)) => {
                    owner.spawn(async move {
                        let _ = sender.send(line).await;
                    });
                }
            }
        }
    }

    async fn send(&self, file: &'static str, line: &[u8]) {
        let payload = serde_json::json!({
            "file": file,
            "line": String::from_utf8_lossy(line),
        });
        self.send_notification(RUN_TRACE_NOTIFICATION, &payload)
            .await;
    }

    fn try_send(&self, file: &'static str, line: &[u8]) {
        let payload = serde_json::json!({
            "file": file,
            "line": String::from_utf8_lossy(line),
        });
        self.try_send_notification(RUN_TRACE_NOTIFICATION, &payload);
    }
}

pub mod archive;
pub mod cap;
pub mod har;
pub mod index;
pub mod segments;
pub mod timeline;
mod warc;

pub use archive::{
    ArchiveBuildInput, ArchiveTimelineRead, RunTraceMaskingState, TRACE_MANIFEST_FILE,
    TraceArchiveError, build_trace_archive, collect_mask_map_entries, read_archive_manifest,
    read_archive_step_artifact, read_archive_timeline, verify_archive_file,
    verify_run_trace_masking,
};
pub use cap::{
    CapOutcome, prune_trace_copies_to_cap, prune_unretained_trace, total_diagnostic_trace_bytes,
};
pub use index::{TABLES, TraceMaskEntry, TraceMetaRecord};
pub use segments::{
    NetworkTraceDetail, SEGMENT_MAX_BYTES, SegmentMeta, StoredArtifact, TimelineRecord,
    parse_segment_id, segment_filename,
};
pub(crate) use timeline::normalize_gaps;
pub use timeline::{
    ArtifactSlot, ParsedHandle, TimelineRead, parse_handle, read_step_artifact, read_timeline,
};
pub use warc::{CommittedWarcFile, WarcOutputConfig, warc_filename};

/// How many entries wait for the writer before a sender waits.
const QUEUE: usize = 1024;

/// What each file's buffer holds before the writer writes it, whatever its
/// mailbox still holds (ADR 0140's E5).
const BUFFER: usize = 64 * 1024;

/// A Run's Run trace: the handle of its one writer, cloned by whoever
/// records an entry of the Run.
#[derive(Clone, Debug)]
pub struct RunTrace(Arc<Trace>);

/// What a stopped Run trace records in `trace/stopped.json` (and as a final
/// line in each already-opened trace log file) when its filesystem reaches the
/// `critical` storage level or a diagnostic trace write fails (ADRs 0031 and 0122).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceStopped {
    /// ADR 0031's "no trace" mark (`"no_trace"`).
    pub mark: String,
    /// Why the trace stopped (`"storage_critical"` or `"write_failed"`).
    pub reason: String,
    /// The trace folder where diagnostic tracing stopped.
    pub folder: String,
    /// When the trace stopped, as RFC 3339 UTC.
    pub stopped_at: String,
    /// Lines written to each trace file before stopping, keyed by relative
    /// trace path (e.g. `trace/requests.jsonl`).
    pub files: BTreeMap<String, u64>,
}

/// Maps a `no_trace` stop reason string to its corresponding
/// [`TraceGapReason`], if any.
pub(crate) fn stop_gap_reason(reason: &str) -> Option<TraceGapReason> {
    match reason {
        "storage_critical" => Some(TraceGapReason::CriticalStorage),
        "write_failed" => Some(TraceGapReason::WriteFailed),
        _ => None,
    }
}

/// Unified diagnostic stop lifecycle shared between [`RunTrace`] and its
/// [`Files`] writer actor (R2-B1).
#[derive(Clone, Debug)]
enum DiagnosticState {
    /// Diagnostic tracing is active (writer actor may or may not have started).
    Active,
    /// `mark_stopped_for_storage` claimed the storage-critical transition and
    /// synchronously blocked new writes (`stopped == true`), while flushing open
    /// handles and writing `trace/stopped.json` is still pending.
    StoppingForStorage { folder: PathBuf, stopped_at: String },
    /// Permanently finalized:
    /// - `TraceKeep::Never`: never writes `trace/stopped.json` or a stop gap.
    /// - Resumed `prior_stopped`: already stopped in a prior epoch; actor MUST
    ///   NOT overwrite `trace/stopped.json` or emit a new stop gap.
    /// - Completed live stop (`storage_critical` or `write_failed`): handles
    ///   closed, stop gap recorded, `trace/stopped.json` written, `stop_info`
    ///   populated.
    Stopped(TraceStopped),
}

/// Shared diagnostic stop gate eliminating disconnected `actor_state` /
/// `stopped` / `stop_info` fields (ADRs 0031, 0122, 0140).
#[derive(Clone)]
struct StopGate {
    /// Lock-free hot-path mirror: `true` iff state is `StoppingForStorage` or
    /// `Stopped`. Mutated ONLY while holding `state`.
    stopped: SyncArc<AtomicBool>,
    state: Arc<crate::sync::Mutex<DiagnosticState>>,
    /// Immutable read-through cache for `&TraceStopped` (`stopped_info()`),
    /// populated ONLY when transitioning to `DiagnosticState::Stopped`.
    stop_info: Arc<OnceLock<TraceStopped>>,
}

impl StopGate {
    fn active() -> Self {
        Self {
            stopped: SyncArc::new(AtomicBool::new(false)),
            state: Arc::new(crate::sync::Mutex::new(DiagnosticState::Active)),
            stop_info: Arc::new(OnceLock::new()),
        }
    }

    fn pre_stopped(info: TraceStopped) -> Self {
        let stop_info = OnceLock::new();
        let _ = stop_info.set(info.clone());
        Self {
            stopped: SyncArc::new(AtomicBool::new(true)),
            state: Arc::new(crate::sync::Mutex::new(DiagnosticState::Stopped(info))),
            stop_info: Arc::new(stop_info),
        }
    }

    fn begin_storage_stop(&self, folder: PathBuf, stopped_at: String) -> bool {
        let mut guard = self.state.lock();
        if !matches!(*guard, DiagnosticState::Active) {
            return false;
        }
        *guard = DiagnosticState::StoppingForStorage { folder, stopped_at };
        self.stopped.store(true, Ordering::Release);
        true
    }

    fn complete_stop(&self, info: TraceStopped) -> (TraceStopped, bool) {
        let (final_info, won) = self.complete_stop_with(info, || ());
        (final_info, won.is_some())
    }

    fn complete_stop_with<R>(
        &self,
        info: TraceStopped,
        on_win: impl FnOnce() -> R,
    ) -> (TraceStopped, Option<R>) {
        let mut guard = self.state.lock();
        if let DiagnosticState::Stopped(existing) = &*guard {
            return (existing.clone(), None);
        }
        let result = on_win();
        let _ = self.stop_info.set(info.clone());
        *guard = DiagnosticState::Stopped(info.clone());
        self.stopped.store(true, Ordering::Release);
        (info, Some(result))
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    fn is_finalized(&self) -> bool {
        matches!(*self.state.lock(), DiagnosticState::Stopped(_))
    }

    fn state_snapshot(&self) -> DiagnosticState {
        self.state.lock().clone()
    }

    fn info(&self) -> Option<&TraceStopped> {
        self.stop_info.get()
    }

    fn info_snapshot(&self) -> Option<TraceStopped> {
        if let Some(info) = self.stop_info.get() {
            return Some(info.clone());
        }
        if !self.is_stopped() {
            return None;
        }
        match &*self.state.lock() {
            DiagnosticState::Stopped(info) => Some(info.clone()),
            DiagnosticState::StoppingForStorage { folder, stopped_at } => {
                Some(TraceStopped::storage_critical(folder, stopped_at.clone()))
            }
            DiagnosticState::Active => None,
        }
    }
}

impl TraceStopped {
    /// Constructs a `"storage_critical"` stop record for `folder` at
    /// `stopped_at` with no flushed files yet.
    pub(crate) fn storage_critical(folder: &Path, stopped_at: String) -> Self {
        Self {
            mark: "no_trace".to_owned(),
            reason: "storage_critical".to_owned(),
            folder: folder.display().to_string(),
            stopped_at,
            files: BTreeMap::new(),
        }
    }

    /// Stop record for a Run configured with `trace.keep: never` (ADR 0031):
    /// records zero files and emits `"no_trace"` with reason `"never"` on the
    /// Run report and Timeline without opening any trace file.
    pub(crate) fn kept_never(folder: &Path) -> Self {
        Self {
            mark: "no_trace".to_owned(),
            reason: "never".to_owned(),
            folder: folder.display().to_string(),
            stopped_at: String::new(),
            files: BTreeMap::new(),
        }
    }

    /// Reconstructs a [`TraceStopped`] record from a persisted [`NoTraceMark`].
    pub(crate) fn from_no_trace_mark(mark: &NoTraceMark, default_folder: &Path) -> Self {
        Self {
            mark: mark.mark.clone(),
            reason: mark.reason.clone(),
            folder: mark
                .folder
                .clone()
                .unwrap_or_else(|| default_folder.display().to_string()),
            stopped_at: mark.stopped_at.clone().unwrap_or_default(),
            files: BTreeMap::new(),
        }
    }

    /// Projects this stop record into the wire [`NoTraceMark`].
    #[must_use]
    pub fn to_no_trace_mark(&self) -> NoTraceMark {
        NoTraceMark {
            mark: self.mark.clone(),
            reason: self.reason.clone(),
            folder: Some(self.folder.clone()),
            stopped_at: (!self.stopped_at.is_empty()).then(|| self.stopped_at.clone()),
        }
    }
}

/// One failed Notification delivery attempt recorded in the Run trace
/// (`trace/notifications.jsonl`, ADRs 0027 and 0129; issue 3892).
///
/// Each failed attempt appends one JSON line carrying the channel name, the
/// bounded failure name, the delivery ledger's event ID, the Notification
/// event name, the zero-based attempt number, whether the failure is
/// transient, and the UTC timestamp — never the party's raw error text or any
/// resolved Secret value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationFailure {
    /// The configured Notification channel's name.
    pub channel: String,
    /// The failure's bounded name (`unreachable`, `timeout`, `rate_limited`,
    /// `server_error`, `unauthorized`, `gone`, `rejected`, `unrecognized`).
    pub failure: String,
    /// The Notification event's ID in the delivery ledger.
    pub event_id: String,
    /// The Notification event's catalog name (for example `run_failed`).
    pub event: String,
    /// The zero-based attempt number that failed.
    pub attempt: u32,
    /// Whether the failure is transient and eligible for retry.
    pub transient: bool,
    /// When the failed attempt ended, as RFC 3339 UTC.
    #[serde(with = "goodfetch_protocol::point_in_time")]
    pub occurred_at: SystemTime,
}

/// Callback invoked once when diagnostic tracing stops due to a write failure.
#[derive(Clone)]
pub(crate) struct OnTraceStopped(Arc<dyn Fn(TraceStopped, Option<TraceGap>) + Send + Sync>);

impl OnTraceStopped {
    pub(crate) fn new(f: impl Fn(TraceStopped, Option<TraceGap>) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    fn call(&self, info: TraceStopped, stop_gap: Option<TraceGap>) {
        (self.0)(info, stop_gap);
    }
}

/// Final segment and gap state produced at Run end after closing the active
/// segment and enforcing `trace.max_size`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EndTraceSnapshot {
    /// Surviving closed Timeline segments on disk.
    pub segments: Vec<SegmentMeta>,
    /// All recorded eviction, oversized-entry, low/critical storage, and
    /// write-failure gaps.
    pub gaps: Vec<TraceGap>,
    /// Whether cap eviction rewrote or deleted any segment during this epoch.
    pub cap_mutated: bool,
}

type TakeoverFuture = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// Callback invoked once when a person takes over a Live view page so
/// `trace_meta.had_takeover` is persisted durably in run state (ADR 0031).
#[derive(Clone)]
pub(crate) struct OnTakeover(Arc<dyn Fn() -> TakeoverFuture + Send + Sync>);

impl OnTakeover {
    pub(crate) fn new<F>(f: impl Fn() -> F + Send + Sync + 'static) -> Self
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        Self(Arc::new(move || Box::pin(f())))
    }

    fn call(&self) -> TakeoverFuture {
        (self.0)()
    }
}

/// Segment-rollover update forwarded to run state so `trace_segments` and
/// `trace_gaps` stay current without per-entry SQLite writes (ADR 0031,
/// ADR 0140).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SegmentUpdate {
    pub(crate) upserted: Vec<SegmentMeta>,
    pub(crate) removed_ids: Vec<u64>,
    pub(crate) gaps: Vec<TraceGap>,
    pub(crate) replace_gaps: bool,
}

/// Callback invoked when a Timeline segment rolls over and closes (and after
/// any segment-boundary cap eviction runs) so run state indexes segments and
/// gaps without per-action transactions (ADR 0031, ADR 0140).
#[derive(Clone)]
pub(crate) struct OnSegmentClosed(Arc<dyn Fn(SegmentUpdate) + Send + Sync>);

impl OnSegmentClosed {
    pub(crate) fn new(f: impl Fn(SegmentUpdate) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    fn call(&self, update: SegmentUpdate) {
        (self.0)(update);
    }
}

/// On-disk trace state scanned once during Run resume or dead-owner abort.
#[derive(Clone, Debug, Default)]
pub(crate) struct DiskResumeState {
    /// Surviving non-empty closed Timeline segments on disk in ascending
    /// `segment_id` order.
    pub(crate) segments: Vec<SegmentMeta>,
    /// Highest `segment_id` across ALL `trace/segment-*.jsonl` files on disk,
    /// including 0-byte or truncated trailing files.
    pub(crate) max_segment_id: u64,
    /// Highest Timeline `seq` present in on-disk segments or `trace/requests.jsonl`.
    pub(crate) max_seq: u64,
    /// Total bytes of non-segment ancillary diagnostic files in `<run_folder>/trace/`.
    pub(crate) ancillary_bytes: u64,
    /// Prior stop marker parsed from `<run_folder>/trace/stopped.json`, if present.
    pub(crate) stopped: Option<TraceStopped>,
}

/// Scans `<run_folder>/trace/` once on Run resume or dead-owner abort to
/// recover surviving segments (even after `segment-000001.jsonl` eviction),
/// highest on-disk `seq`, prior ancillary bytes, and `trace/stopped.json`.
/// Must run under the Run's blocking policy; never called on fresh Runs (`E5`).
#[must_use]
pub(crate) fn scan_disk_resume_state(run_folder: &Path) -> DiskResumeState {
    let scan = segments::scan_disk_segments(run_folder);
    let mut max_seq = scan.max_seq;
    let mut req_reader = timeline::RequestLogReader::open(run_folder);
    while let Ok(Some(entry)) = req_reader.next_entry() {
        if let Some(seq) = entry.seq {
            max_seq = max_seq.max(seq);
        }
    }
    let ancillary_bytes = cap::ancillary_trace_bytes_on_disk(run_folder);
    let stopped = timeline::read_stopped_file(run_folder);
    DiskResumeState {
        segments: scan.segments,
        max_segment_id: scan.max_segment_id,
        max_seq,
        ancillary_bytes,
        stopped,
    }
}

/// Resume initialization carried from prior Run epochs into [`RunTrace::new_for_run`].
#[derive(Clone, Debug, Default)]
pub(crate) struct TraceResumeInit {
    /// Pre-scanned surviving disk segments (`None` asks the actor to scan on
    /// first write/finalize).
    pub(crate) segments: Option<Vec<SegmentMeta>>,
    /// Minimum `segment_id` for the next newly opened segment (`max(sqlite, disk) + 1`).
    pub(crate) min_next_segment_id: u64,
    /// Highest `seq` already written in prior epochs.
    pub(crate) last_written_seq: u64,
    /// Pre-computed ancillary diagnostic bytes (`None` seeds from disk on actor init).
    pub(crate) ancillary_bytes: Option<u64>,
    /// Prior-epoch gaps from SQLite `trace_gaps`.
    pub(crate) prior_gaps: Vec<TraceGap>,
    /// Permanent mid-Run stop (`storage_critical` or `write_failed`) from a prior epoch.
    pub(crate) prior_stopped: Option<TraceStopped>,
    /// Whether a prior epoch recorded a Live view takeover.
    pub(crate) had_takeover: bool,
    /// Whether a prior epoch recorded a declared Effect.
    pub(crate) had_effect: bool,
}

/// Construction arguments for [`RunTrace::new_for_run`].
pub(crate) struct RunTraceParts<'a> {
    pub(crate) owner: Arc<TaskOwner>,
    pub(crate) run_folder: &'a Path,
    pub(crate) mask: Mask,
    pub(crate) work: CountedWork,
    pub(crate) logs_provenance: bool,
    pub(crate) trace_keep: TraceKeep,
    pub(crate) max_size: u64,
    pub(crate) frame_interval: Duration,
    pub(crate) initial_seq: u64,
    pub(crate) mirror: Option<TraceMirror>,
    pub(crate) clock: Clock,
    pub(crate) on_stopped: Option<OnTraceStopped>,
    pub(crate) on_segment_closed: Option<OnSegmentClosed>,
    pub(crate) on_takeover: Option<OnTakeover>,
    pub(crate) resume: Option<TraceResumeInit>,
}

/// Shared gap ledger updated by oversized-entry bounding, low-storage frame
/// suppression, segment-boundary cap eviction, and trace stops.
#[derive(Default)]
struct GapState {
    gaps: Vec<TraceGap>,
    open_low_storage: Option<TraceGap>,
}

impl GapState {
    fn from_prior(prior: Vec<TraceGap>) -> Self {
        let mut state = Self::default();
        for gap in timeline::normalize_gaps(prior) {
            state.push(gap);
        }
        state
    }

    fn push(&mut self, gap: TraceGap) {
        timeline::coalesce_gap_into_list(&mut self.gaps, gap);
    }

    fn extend(&mut self, gaps: impl IntoIterator<Item = TraceGap>) {
        for gap in gaps {
            self.push(gap);
        }
    }

    fn record_stop_gap(
        &mut self,
        at_seq: u64,
        reason: TraceGapReason,
        recorded_at: String,
    ) -> TraceGap {
        self.close_low_storage();
        if let Some(existing) = self.gaps.iter().find(|existing| existing.reason == reason) {
            return existing.clone();
        }
        let at = at_seq.max(1);
        let gap = TraceGap {
            from_seq: at,
            to_seq: at,
            reason,
            dropped_entries: None,
            evicted_bytes: None,
            recorded_at: (!recorded_at.is_empty()).then_some(recorded_at),
        };
        self.push(gap.clone());
        gap
    }

    fn note_low_storage_skipped(&mut self, at_seq: u64, recorded_at: String) {
        let seq = at_seq.max(1);
        match &mut self.open_low_storage {
            Some(gap) => {
                gap.from_seq = gap.from_seq.min(seq);
                gap.to_seq = gap.to_seq.max(seq);
                gap.dropped_entries = Some(gap.dropped_entries.unwrap_or(0).saturating_add(1));
            }
            None => {
                self.open_low_storage = Some(TraceGap {
                    from_seq: seq,
                    to_seq: seq,
                    reason: TraceGapReason::LowStorage,
                    dropped_entries: Some(1),
                    evicted_bytes: None,
                    recorded_at: (!recorded_at.is_empty()).then_some(recorded_at),
                });
            }
        }
    }

    fn close_low_storage(&mut self) {
        if let Some(gap) = self.open_low_storage.take() {
            self.push(gap);
        }
    }

    fn snapshot(&self) -> Vec<TraceGap> {
        let mut out = self.gaps.clone();
        if let Some(open) = &self.open_low_storage {
            out.push(open.clone());
        }
        timeline::normalize_gaps(out)
    }

    fn find_by_reason(&self, reason: &TraceGapReason) -> Option<TraceGap> {
        self.gaps.iter().find(|g| &g.reason == reason).cloned()
    }

    fn max_non_stop_to_seq(&self) -> u64 {
        self.gaps
            .iter()
            .chain(self.open_low_storage.iter())
            .filter(|g| {
                !matches!(
                    g.reason,
                    TraceGapReason::CriticalStorage | TraceGapReason::WriteFailed
                )
            })
            .map(|g| g.to_seq)
            .max()
            .unwrap_or(0)
    }
}

/// Resume state handed to the `Files` writer actor if/when it starts.
#[derive(Clone, Debug)]
struct ActorResumeInit {
    segments: Option<Vec<SegmentMeta>>,
    min_next_segment_id: u64,
    last_written_seq: u64,
    ancillary_bytes: Option<u64>,
}

/// What every handle of a Run's Run trace shares.
struct Trace {
    /// The Run's folder, which the trace's folder is in.
    folder: PathBuf,
    /// The Run's owner, which runs the writer and stops it at the Run's end.
    owner: Arc<TaskOwner>,
    /// The Run's, which every Provenance and request-log line passes.
    mask: Mask,
    /// Where the writer counts its work.
    work: CountedWork,
    /// Whether the Run writes its Provenance log (`provenance.log`).
    logs_provenance: bool,
    /// Retention policy (`trace.keep`).
    keep: TraceKeep,
    /// Diagnostic size cap (`trace.max_size`).
    max_size: u64,
    /// Effective per-entry byte bound derived from `max_size`.
    entry_max_bytes: u64,
    /// Periodic visual frame interval (`trace.frame_interval`, zero disables).
    frame_interval: Duration,
    /// Monotonic 1-based sequence number for Timeline segment records.
    next_seq: AtomicU64,
    /// The writer's mailbox, once the Run's first entry started it.
    writer: OnceCell<mpsc::Sender<Entry>>,
    /// Whether an entry tried to start the writer: the first try is the
    /// Run's, and one after it failed is the entry's that tries again.
    tried: AtomicBool,
    /// Optional Browser-host mirror forwarding Run trace lines to the engine.
    mirror: Option<TraceMirror>,
    /// Clock used to timestamp Timeline entries and write-failure stops.
    clock: Clock,
    /// Optional hook fired once when diagnostic tracing stops on write failure.
    on_stopped: Option<OnTraceStopped>,
    /// Optional hook fired when a Timeline segment rolls over.
    on_segment_closed: Option<OnSegmentClosed>,
    /// Optional hook fired once when a Live view takeover occurs.
    on_takeover: Option<OnTakeover>,
    /// Ensures `trace_meta.had_takeover = 1` is persisted durably once per Run.
    takeover_durable: OnceCell<()>,
    /// Optional resume state passed once to the `Files` actor on start.
    actor_resume: crate::sync::Mutex<Option<ActorResumeInit>>,
    /// Unified diagnostic stop gate shared with the `Files` actor
    /// (ADRs 0031 and 0122).
    stop_gate: StopGate,
    /// Whether visual frames are paused because trace storage is at `low`
    /// while DOM snapshots and network logs keep recording (ADRs 0031, 0122).
    frames_stopped_low_storage: AtomicBool,
    /// Whether a Live view takeover occurred on this Run.
    had_takeover: AtomicBool,
    /// Whether a declared Effect occurred on this Run.
    had_effect: AtomicBool,
    /// Shared gap ledger between `RunTrace` callers and the `Files` actor.
    gap_state: Arc<crate::sync::Mutex<GapState>>,
}

impl std::fmt::Debug for Trace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Trace")
            .field("folder", &self.folder)
            .field("logs_provenance", &self.logs_provenance)
            .field("stopped", &self.stop_gate.is_stopped())
            .finish_non_exhaustive()
    }
}

/// One message to the Run trace's writer actor.
#[derive(Debug)]
enum Entry {
    /// Append `line` to `log`, optionally notifying `written`.
    Append {
        log: Log,
        seq: Option<u64>,
        line: Vec<u8>,
        written: Option<oneshot::Sender<io::Result<()>>>,
    },
    /// Append one masked JSONL record into the active Timeline segment.
    TimelineAppend {
        seq: u64,
        line: Vec<u8>,
        has_frames: bool,
        written: Option<oneshot::Sender<io::Result<()>>>,
    },
    /// Flush the active Timeline segment and snapshot all segment metadata.
    FlushSegments {
        done: oneshot::Sender<io::Result<Vec<SegmentMeta>>>,
    },
    /// Flush and close the active Timeline segment at Run end, enforce
    /// `trace.max_size` across closed diagnostic segments, and return the
    /// final segments, gaps, and any I/O error encountered.
    FinalizeForEnd {
        done: oneshot::Sender<(EndTraceSnapshot, Option<io::Error>)>,
    },
    /// Stop tracing at `critical` storage, write the stop mark into every open
    /// log file and `trace/stopped.json`, and close all handles (ADR 0122).
    Stop {
        folder: PathBuf,
        stopped_at: String,
        done: oneshot::Sender<(TraceStopped, Option<TraceGap>)>,
    },
    /// Configure the Run's WARC 1.1 output writer on this actor (ADRs 0105,
    /// 0122 and 0140 D9).
    WarcConfigure {
        config: WarcOutputConfig,
        done: oneshot::Sender<io::Result<()>>,
    },
    /// Append sanitized HTTP exchanges as WARC 1.1 records on this actor,
    /// returning the updated committed lengths (ADRs 0105, 0122 and 0140 D9).
    WarcAppend {
        exchanges: Vec<SanitizedExchange>,
        done: oneshot::Sender<io::Result<Vec<CommittedWarcFile>>>,
    },
    /// Roll back the immediately preceding uncommitted WARC append when its
    /// SQLite transaction failed, lost its lease, or was refused (ADR 0122).
    WarcRollback {
        done: oneshot::Sender<io::Result<()>>,
    },
}

/// One of the Run trace's files.
#[derive(Clone, Copy, Debug)]
enum Log {
    Provenance,
    Requests,
    CdpCommands,
    Calls,
    Settings,
    PluginCalls,
    PluginStreams,
    Pauses,
    Notifications,
}

impl Log {
    const ALL: [Self; 9] = [
        Self::Provenance,
        Self::Requests,
        Self::CdpCommands,
        Self::Calls,
        Self::Settings,
        Self::PluginCalls,
        Self::PluginStreams,
        Self::Pauses,
        Self::Notifications,
    ];

    /// How many files the writer holds.
    const COUNT: usize = Self::ALL.len();

    /// Its place among the writer's handles.
    const fn at(self) -> usize {
        match self {
            Self::Provenance => 0,
            Self::Requests => 1,
            Self::CdpCommands => 2,
            Self::Calls => 3,
            Self::Settings => 4,
            Self::PluginCalls => 5,
            Self::PluginStreams => 6,
            Self::Pauses => 7,
            Self::Notifications => 8,
        }
    }

    /// Its file in the Run's folder.
    fn file(self) -> &'static str {
        match self {
            Self::Provenance => RUN_TRACE_PROVENANCE,
            Self::Requests => RUN_TRACE_REQUESTS,
            Self::CdpCommands => RUN_TRACE_CDP_COMMANDS,
            Self::Calls => RUN_TRACE_CALLS,
            Self::Settings => RUN_TRACE_SETTINGS,
            Self::PluginCalls => RUN_TRACE_PLUGIN_CALLS,
            Self::PluginStreams => RUN_TRACE_PLUGIN_STREAMS,
            Self::Pauses => RUN_TRACE_PAUSES,
            Self::Notifications => RUN_TRACE_NOTIFICATIONS,
        }
    }

    /// Resolves a trace file name back to its [`Log`] variant.
    fn from_file(file: &str) -> Option<Self> {
        match file {
            RUN_TRACE_PROVENANCE => Some(Self::Provenance),
            RUN_TRACE_REQUESTS => Some(Self::Requests),
            RUN_TRACE_CDP_COMMANDS => Some(Self::CdpCommands),
            RUN_TRACE_CALLS => Some(Self::Calls),
            RUN_TRACE_SETTINGS => Some(Self::Settings),
            RUN_TRACE_PLUGIN_CALLS => Some(Self::PluginCalls),
            RUN_TRACE_PLUGIN_STREAMS => Some(Self::PluginStreams),
            RUN_TRACE_PAUSES => Some(Self::Pauses),
            RUN_TRACE_NOTIFICATIONS => Some(Self::Notifications),
            _ => None,
        }
    }
}

// Each log's place is its index in `Log::ALL`, which every log is in.
const _: () = {
    let mut at = 0;
    while at < Log::COUNT {
        assert!(Log::ALL[at].at() == at);
        at += 1;
    }
};

impl RunTrace {
    /// The Run trace of the Run whose folder is `run_folder`, written by an
    /// actor of `owner`, the Run's, masked by `mask`, the Run's, counting on
    /// `work`; it writes Provenance entries when `logs_provenance`, the Run's
    /// `provenance.log`. Nothing starts or opens until its first entry.
    pub fn new(
        owner: Arc<TaskOwner>,
        run_folder: &Path,
        mask: Mask,
        work: CountedWork,
        logs_provenance: bool,
    ) -> Self {
        Self::new_for_run(RunTraceParts {
            owner,
            run_folder,
            mask,
            work,
            logs_provenance,
            trace_keep: TraceKeep::WhenNeeded,
            max_size: DEFAULT_TRACE_MAX_SIZE,
            frame_interval: Duration::from_secs(1),
            initial_seq: 1,
            mirror: None,
            clock: Clock::system(),
            on_stopped: None,
            on_segment_closed: None,
            on_takeover: None,
            resume: None,
        })
    }

    /// As [`Self::new`], wiring Browser-host mirroring, `trace.keep` /
    /// `trace.max_size` / `trace.frame_interval`, the engine's `clock`,
    /// `on_stopped`, `on_segment_closed`, `on_takeover`, and resume state
    /// (#1026, #1038, #4902; ADRs 0031 and 0122).
    pub(crate) fn new_for_run(parts: RunTraceParts<'_>) -> Self {
        let never = parts.trace_keep == TraceKeep::Never;
        let mut had_takeover = false;
        let mut had_effect = false;
        let mut gap_state = GapState::default();
        let mut actor_resume = None;
        let mut stop_gate = if never {
            StopGate::pre_stopped(TraceStopped::kept_never(&parts.run_folder.join("trace")))
        } else {
            StopGate::active()
        };

        if let Some(resume) = parts.resume {
            had_takeover = resume.had_takeover;
            had_effect = resume.had_effect;
            gap_state = GapState::from_prior(resume.prior_gaps);
            if !never && let Some(prior_stopped) = resume.prior_stopped {
                if let Some(reason) = stop_gap_reason(&prior_stopped.reason) {
                    let at_seq = resume
                        .last_written_seq
                        .max(parts.initial_seq.saturating_sub(1))
                        .saturating_add(1);
                    let _ =
                        gap_state.record_stop_gap(at_seq, reason, prior_stopped.stopped_at.clone());
                }
                stop_gate = StopGate::pre_stopped(prior_stopped);
            }
            actor_resume = Some(ActorResumeInit {
                segments: resume.segments,
                min_next_segment_id: resume.min_next_segment_id,
                last_written_seq: resume.last_written_seq,
                ancillary_bytes: resume.ancillary_bytes,
            });
        }
        let takeover_durable = if had_takeover {
            OnceCell::new_with(Some(()))
        } else {
            OnceCell::new()
        };
        Self(Arc::new(Trace {
            folder: parts.run_folder.to_owned(),
            owner: parts.owner,
            mask: parts.mask,
            work: parts.work,
            logs_provenance: parts.logs_provenance,
            keep: parts.trace_keep,
            max_size: parts.max_size,
            entry_max_bytes: cap::effective_entry_max_bytes(parts.max_size),
            frame_interval: parts.frame_interval,
            next_seq: AtomicU64::new(parts.initial_seq.max(1)),
            writer: OnceCell::new(),
            tried: AtomicBool::new(false),
            mirror: parts.mirror,
            clock: parts.clock,
            on_stopped: parts.on_stopped,
            on_segment_closed: parts.on_segment_closed,
            on_takeover: parts.on_takeover,
            takeover_durable,
            actor_resume: crate::sync::Mutex::new(actor_resume),
            stop_gate,
            frames_stopped_low_storage: AtomicBool::new(false),
            had_takeover: AtomicBool::new(had_takeover),
            had_effect: AtomicBool::new(had_effect),
            gap_state: Arc::new(crate::sync::Mutex::new(gap_state)),
        }))
    }

    /// Retention policy (`trace.keep`) configured for this Run.
    #[must_use]
    pub fn keep(&self) -> TraceKeep {
        self.0.keep
    }

    /// Whether `security.redaction` is enabled on this Run's `Mask`.
    #[must_use]
    pub fn redaction(&self) -> crate::mask::Redaction {
        self.0.mask.redaction()
    }

    /// Diagnostic size cap (`trace.max_size`) configured for this Run.
    #[must_use]
    pub fn max_size(&self) -> u64 {
        self.0.max_size
    }

    /// Periodic frame capture interval (`trace.frame_interval`, 0 disables).
    #[must_use]
    pub fn frame_interval(&self) -> Duration {
        self.0.frame_interval
    }

    /// Whether Timeline recording is active (`trace.keep != never` and
    /// diagnostic tracing has not stopped). Callers check this before sending
    /// capture commands or formatting entries (`E5.formatting_off == 0`,
    /// `C3.commands` 0 when off).
    #[must_use]
    pub fn is_timeline_active(&self) -> bool {
        self.0.keep != TraceKeep::Never && !self.is_stopped()
    }

    /// Whether visual frame capture is currently active (`is_timeline_active()`
    /// and trace storage is not at `low`). At `low` storage, frames stop while
    /// DOM snapshots and network logs keep recording (ADRs 0031 and 0122).
    #[must_use]
    pub fn is_frames_active(&self) -> bool {
        self.is_timeline_active() && !self.0.frames_stopped_low_storage.load(Ordering::Acquire)
    }

    /// Updates whether visual frames are paused due to `low` trace storage
    /// (ADRs 0031 and 0122). Purely in-memory atomic toggle; closes any open
    /// [`TraceGapReason::LowStorage`] span when storage recovers.
    pub fn set_frames_stopped_for_low_storage(&self, stopped: bool) {
        let was = self
            .0
            .frames_stopped_low_storage
            .swap(stopped, Ordering::AcqRel);
        if was && !stopped {
            self.0.gap_state.lock().close_low_storage();
        }
    }

    /// Records that a visual frame was skipped because trace storage is at
    /// `low`, coalescing consecutive skips into one [`TraceGapReason::LowStorage`]
    /// gap span.
    pub fn note_low_storage_frame_skipped(&self, seq_hint: Option<u64>) {
        if !self.is_timeline_active() || !self.0.frames_stopped_low_storage.load(Ordering::Acquire)
        {
            return;
        }
        let at_seq = seq_hint.unwrap_or_else(|| self.0.next_seq.load(Ordering::Relaxed));
        let recorded_at = self.timestamp_now();
        self.0
            .gap_state
            .lock()
            .note_low_storage_skipped(at_seq, recorded_at);
    }

    /// Marks that a person took over a Live view page during this Run and
    /// awaits durable persistence of `trace_meta.had_takeover = 1` in run
    /// state so crash + resume + clean `verified` finish under
    /// `trace.keep: when_needed` still retains the trace (ADR 0031).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting; if the run-state write has not yet
    /// completed, a subsequent call re-drives durable persistence.
    pub async fn mark_takeover(&self) {
        self.0.had_takeover.store(true, Ordering::Release);
        self.0
            .takeover_durable
            .get_or_init(|| async {
                if let Some(on_takeover) = &self.0.on_takeover {
                    on_takeover.call().await;
                }
            })
            .await;
    }

    /// Whether a Live view takeover was observed on this Run.
    #[must_use]
    pub fn had_takeover(&self) -> bool {
        self.0.had_takeover.load(Ordering::Acquire)
    }

    /// Marks that a declared Effect occurred during this Run, which causes
    /// `trace.keep: when_needed` to retain the Run's trace (ADR 0031).
    pub fn mark_effect(&self) {
        self.0.had_effect.store(true, Ordering::Release);
    }

    /// Whether a declared Effect was observed on this Run.
    #[must_use]
    pub fn had_effect(&self) -> bool {
        self.0.had_effect.load(Ordering::Acquire)
    }

    /// Returns a snapshot of all gaps currently recorded on this Run.
    #[must_use]
    pub fn gaps_snapshot(&self) -> Vec<TraceGap> {
        self.0.gap_state.lock().snapshot()
    }

    /// Writes required Plan-only evidence (`trace/plan.json`, masked under
    /// `Scope::KeptOutput`) independently of `trace.keep: never` and
    /// `trace.max_size` (ADR 0031).
    ///
    /// # Errors
    ///
    /// Returns an I/O error if serializing or atomically writing `trace/plan.json`
    /// fails.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting; an atomic write already dispatched
    /// finishes cleanly.
    pub async fn record_plan(&self, plan: &serde_json::Value) -> io::Result<()> {
        let mut masked = plan.clone();
        self.0
            .mask
            .masks()
            .apply_value(&mut masked, Scope::KeptOutput);
        let bytes = serde_json::to_vec_pretty(&masked).map_err(io::Error::other)?;
        let path = self.0.folder.join(RUN_TRACE_PLAN);
        self.0
            .owner
            .blocking(move || {
                if let Some(parent) = path.parent() {
                    durable::create_folder(parent)?;
                }
                durable::replace(&path, &bytes)
            })
            .await
    }

    /// The wire [`NoTraceMark`] if this Run kept no trace or stopped tracing.
    #[must_use]
    pub fn no_trace_mark(&self) -> Option<NoTraceMark> {
        self.0
            .stop_gate
            .info_snapshot()
            .map(|info| info.to_no_trace_mark())
    }

    /// Current RFC 3339 UTC timestamp from the engine's clock.
    #[must_use]
    pub fn timestamp_now(&self) -> String {
        self.0.clock.timestamp().to_string()
    }

    /// Allocates the next monotonic 1-based Timeline sequence number.
    #[must_use]
    pub fn next_timeline_seq(&self) -> u64 {
        self.0.next_seq.fetch_add(1, Ordering::Relaxed)
    }

    /// Appends a pre-formatted line mirrored from a Browser host into `file`
    /// and waits until it is written on disk.
    ///
    /// # Errors
    ///
    /// When the writer cannot start or the file cannot be written.
    pub async fn append_mirrored(&self, file: &str, mut line: Vec<u8>) -> io::Result<()> {
        if self.is_stopped() {
            return Ok(());
        }
        if file == RUN_TRACE_SEGMENT_PREFIX {
            if !self.is_timeline_active() {
                return Ok(());
            }
            if let Ok(mut record) = serde_json::from_slice::<TimelineRecord>(&line) {
                record.seq = 0;
                return self.timeline_append(record).await;
            }
            let seq = self.next_timeline_seq();
            if self.0.max_size == 0 {
                let evicted_bytes = u64::try_from(line.len()).unwrap_or(u64::MAX);
                self.0.gap_state.lock().push(TraceGap {
                    from_seq: seq,
                    to_seq: seq,
                    reason: TraceGapReason::OversizedEntry,
                    dropped_entries: Some(1),
                    evicted_bytes: Some(evicted_bytes),
                    recorded_at: Some(self.timestamp_now()),
                });
                return Ok(());
            }
            let line = rewrite_mirrored_seq(line, seq);
            return self.write_timeline_line(seq, line, false, true).await;
        }
        if self.skips_ancillary_logs() {
            return Ok(());
        }
        let Some(log) = Log::from_file(file) else {
            return Ok(());
        };
        if matches!(log, Log::Provenance) && !self.0.logs_provenance {
            return Ok(());
        }
        let seq = if matches!(log, Log::Requests) {
            let seq = self.next_timeline_seq();
            line = rewrite_mirrored_seq(line, seq);
            Some(seq)
        } else {
            if !line.ends_with(b"\n") {
                line.push(b'\n');
            }
            None
        };
        self.written(log, seq, line).await
    }

    /// Encodes and masks `record`, writes it to the active Timeline segment,
    /// and waits until it is flushed to disk so an immediate `run.timeline`
    /// read observes it. Does nothing when [`Self::is_timeline_active`] is
    /// false (`E5.formatting_off == 0`).
    ///
    /// # Errors
    ///
    /// Returns an I/O error if encoding, starting the writer, or writing the
    /// segment fails.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting; a line already sent to the writer
    /// still finishes writing.
    pub async fn timeline_append(&self, record: TimelineRecord) -> io::Result<()> {
        if !self.is_timeline_active() {
            return Ok(());
        }
        let Some((seq, line, has_frames)) = self.prepare_timeline_record(record)? else {
            return Ok(());
        };
        self.write_timeline_line(seq, line, has_frames, true).await
    }

    /// Encodes and masks `record` and sends it to the Timeline segment writer
    /// without waiting for a flush (for streaming console, network, and
    /// periodic frame events). Does nothing when [`Self::is_timeline_active`]
    /// is false (`E5.formatting_off == 0`).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before the channel accepts the entry drops it.
    pub async fn timeline_enqueue(&self, record: TimelineRecord) {
        if !self.is_timeline_active() {
            return;
        }
        let (seq, line, has_frames) = match self.prepare_timeline_record(record) {
            Ok(Some(prepared)) => prepared,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%error, "a Timeline record of the Run trace cannot be encoded");
                return;
            }
        };
        if let Err(error) = self.write_timeline_line(seq, line, has_frames, false).await {
            tracing::warn!(%error, "the Run trace did not take a Timeline record");
        }
    }

    /// Flushes the active Timeline segment and returns metadata for all
    /// segments written by this Run's actor. Does not start the writer actor
    /// if no entry has been written yet (`E5.run_spawns`).
    ///
    /// # Errors
    ///
    /// Returns an I/O error if flushing the active segment fails.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting; the flush still completes on the
    /// actor.
    pub async fn flush_segments_snapshot(&self) -> io::Result<Vec<SegmentMeta>> {
        let Some(writer) = self.0.writer.get() else {
            return Ok(Vec::new());
        };
        let (done, rx) = oneshot::channel();
        if writer.send(Entry::FlushSegments { done }).await.is_err() {
            return Ok(Vec::new());
        }
        rx.await.unwrap_or_else(|_| Ok(Vec::new()))
    }

    /// Closes the active Timeline segment at Run end, enforces `trace.max_size`
    /// across closed segments, and returns final segments and gaps. Does not
    /// start the writer actor if no entry was ever written (`E5.run_spawns`).
    ///
    /// # Errors
    ///
    /// Returns an I/O error if flushing or cap enforcement fails (after
    /// preserving surviving segments/gaps and transitioning to `write_failed`).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting; the finalization still completes on
    /// the actor.
    pub async fn finalize_for_end(&self) -> io::Result<EndTraceSnapshot> {
        let (snapshot, error) = self.finalize_for_end_with_partial().await;
        match error {
            Some(error) => Err(error),
            None => Ok(snapshot),
        }
    }

    /// As [`Self::finalize_for_end`], always returning the surviving segments,
    /// gaps, and `cap_mutated` flag alongside any I/O error so Run end keeps
    /// SQLite in lockstep with disk and propagates `write_failed` stop state.
    pub(crate) async fn finalize_for_end_with_partial(
        &self,
    ) -> (EndTraceSnapshot, Option<io::Error>) {
        self.0.gap_state.lock().close_low_storage();
        let Some(writer) = self.0.writer.get() else {
            return self.finalize_unstarted_for_end().await;
        };
        let (done, rx) = oneshot::channel();
        if writer.send(Entry::FinalizeForEnd { done }).await.is_err() {
            return (
                EndTraceSnapshot {
                    segments: Vec::new(),
                    gaps: self.gaps_snapshot(),
                    cap_mutated: false,
                },
                None,
            );
        }
        rx.await.unwrap_or_else(|_| {
            (
                EndTraceSnapshot {
                    segments: Vec::new(),
                    gaps: self.gaps_snapshot(),
                    cap_mutated: false,
                },
                None,
            )
        })
    }

    async fn finalize_unstarted_for_end(&self) -> (EndTraceSnapshot, Option<io::Error>) {
        match self.0.stop_gate.state_snapshot() {
            DiagnosticState::StoppingForStorage { folder, stopped_at } => {
                let _ = self
                    .complete_unstarted_storage_stop(&folder, stopped_at)
                    .await;
                let (segments, _) = self.resolve_prior_resume_state().await;
                return (
                    EndTraceSnapshot {
                        segments,
                        gaps: self.gaps_snapshot(),
                        cap_mutated: false,
                    },
                    None,
                );
            }
            DiagnosticState::Stopped(info) => {
                let segments = if info.reason == "never" {
                    Vec::new()
                } else {
                    self.resolve_prior_resume_state().await.0
                };
                return (
                    EndTraceSnapshot {
                        segments,
                        gaps: self.gaps_snapshot(),
                        cap_mutated: false,
                    },
                    None,
                );
            }
            DiagnosticState::Active => {}
        }

        let Some(init) = self.0.actor_resume.lock().take() else {
            // Fresh unstarted Run: zero blocking calls, zero I/O, zero spawns (`E5`).
            return (
                EndTraceSnapshot {
                    segments: Vec::new(),
                    gaps: self.gaps_snapshot(),
                    cap_mutated: false,
                },
                None,
            );
        };

        if init.segments.as_ref().is_some_and(Vec::is_empty)
            && init.min_next_segment_id <= 1
            && self.0.max_size > 0
        {
            return (
                EndTraceSnapshot {
                    segments: Vec::new(),
                    gaps: self.gaps_snapshot(),
                    cap_mutated: false,
                },
                None,
            );
        }

        let folder = self.0.folder.clone();
        let max_size = self.0.max_size;
        let recorded_at = self.timestamp_now();
        let prior_last_seq = init.last_written_seq;
        let (segments, last_seq, cap_result) = self
            .0
            .owner
            .blocking(move || enforce_unstarted_resumed_cap(&folder, init, max_size, &recorded_at))
            .await;

        let outcome = cap_result.outcome;
        let cap_mutated =
            !outcome.updated_segments.is_empty() || !outcome.removed_segment_ids.is_empty();
        if !outcome.gaps.is_empty() {
            self.0.gap_state.lock().extend(outcome.gaps);
        }
        let io_error = if let Some(error) = cap_result.error {
            tracing::warn!(%error, "Run trace cap eviction failed at unstarted resumed Run end");
            self.stop_unstarted_write_failure(last_seq.max(prior_last_seq))
                .await;
            Some(error)
        } else {
            None
        };
        (
            EndTraceSnapshot {
                segments,
                gaps: self.gaps_snapshot(),
                cap_mutated,
            },
            io_error,
        )
    }

    /// Resolves prior-epoch segments and `last_written_seq` for an unstarted
    /// resumed Run, performing a single cached disk scan when lazily resumed
    /// (`segments: None`) and zero I/O for fresh or preloaded Runs (`E5`).
    async fn resolve_prior_resume_state(&self) -> (Vec<SegmentMeta>, u64) {
        {
            let guard = self.0.actor_resume.lock();
            let Some(init) = guard.as_ref() else {
                return (Vec::new(), 0);
            };
            if let Some(segments) = &init.segments {
                return (segments.clone(), init.last_written_seq);
            }
        }
        let folder = self.0.folder.clone();
        let disk = self
            .0
            .owner
            .blocking(move || scan_disk_resume_state(&folder))
            .await;
        let mut guard = self.0.actor_resume.lock();
        if let Some(init) = guard.as_mut() {
            if let Some(segments) = &init.segments {
                return (segments.clone(), init.last_written_seq);
            }
            init.segments = Some(disk.segments.clone());
            init.min_next_segment_id = init
                .min_next_segment_id
                .max(disk.max_segment_id.saturating_add(1));
            init.last_written_seq = init.last_written_seq.max(disk.max_seq);
            init.ancillary_bytes.get_or_insert(disk.ancillary_bytes);
            return (disk.segments, init.last_written_seq);
        }
        (disk.segments, disk.max_seq)
    }

    async fn stop_unstarted_write_failure(&self, last_seq: u64) {
        let stopped_at = self.timestamp_now();
        let trace_folder = self.0.folder.join("trace");
        let info = TraceStopped {
            mark: "no_trace".to_owned(),
            reason: "write_failed".to_owned(),
            folder: trace_folder.display().to_string(),
            stopped_at: stopped_at.clone(),
            files: BTreeMap::new(),
        };
        let (final_info, stop_gap) = self.0.stop_gate.complete_stop_with(info, || {
            let mut gap_state = self.0.gap_state.lock();
            let at = last_seq
                .max(gap_state.max_non_stop_to_seq())
                .saturating_add(1);
            gap_state.record_stop_gap(at, TraceGapReason::WriteFailed, stopped_at)
        });
        let Some(stop_gap) = stop_gap else {
            return;
        };
        let run_folder = self.0.folder.clone();
        let written = final_info.clone();
        self.0
            .owner
            .blocking(move || write_stopped_marker(&run_folder, &written))
            .await;
        if let Some(on_stopped) = &self.0.on_stopped {
            on_stopped.call(final_info, Some(stop_gap));
        }
    }

    fn prepare_timeline_record(
        &self,
        mut record: TimelineRecord,
    ) -> io::Result<Option<(u64, Vec<u8>, bool)>> {
        if !self.is_frames_active() {
            if record.kind == TimelineKind::Frame {
                let hint = (record.seq > 0).then_some(record.seq);
                self.note_low_storage_frame_skipped(hint);
                return Ok(None);
            }
            if record.frame.take().is_some() {
                if record.seq == 0 {
                    record.seq = self.next_timeline_seq();
                }
                self.note_low_storage_frame_skipped(Some(record.seq));
            }
        }
        if record.seq == 0 {
            record.seq = self.next_timeline_seq();
        }
        if record.timestamp.is_empty() {
            record.timestamp = self.timestamp_now();
        }
        mask_timeline_record(&mut record, self.0.mask.masks());
        let recorded_at = record.timestamp.clone();
        match cap::bound_timeline_record(&mut record, self.0.entry_max_bytes, &recorded_at)? {
            cap::BoundedRecord::Fit { line, has_frames } => {
                Ok(Some((record.seq, line, has_frames)))
            }
            cap::BoundedRecord::Trimmed {
                line,
                has_frames,
                gap,
            } => {
                self.0.gap_state.lock().push(gap);
                Ok(Some((record.seq, line, has_frames)))
            }
            cap::BoundedRecord::Dropped { gap } => {
                self.0.gap_state.lock().push(gap);
                Ok(None)
            }
        }
    }

    async fn write_timeline_line(
        &self,
        seq: u64,
        line: Vec<u8>,
        has_frames: bool,
        wait: bool,
    ) -> io::Result<()> {
        if !self.is_timeline_active() {
            return Ok(());
        }
        if let Some(mirror) = &self.0.mirror {
            if wait {
                mirror.send(RUN_TRACE_SEGMENT_PREFIX, &line).await;
            } else {
                mirror.try_send(RUN_TRACE_SEGMENT_PREFIX, &line);
            }
        }
        let writer = self.writer().await?;
        if wait {
            let (written, wrote) = oneshot::channel();
            writer
                .send(Entry::TimelineAppend {
                    seq,
                    line,
                    has_frames,
                    written: Some(written),
                })
                .await
                .map_err(|_| ended())?;
            wrote.await.unwrap_or_else(|_| Err(ended()))
        } else {
            writer
                .send(Entry::TimelineAppend {
                    seq,
                    line,
                    has_frames,
                    written: None,
                })
                .await
                .map_err(|_| ended())
        }
    }

    /// Whether diagnostic tracing has stopped (at the `critical` storage level
    /// or after a diagnostic write failure; ADRs 0031 and 0122).
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.0.stop_gate.is_stopped()
    }

    /// Details of why and where diagnostic tracing stopped, once finalized.
    #[must_use]
    pub fn stopped_info(&self) -> Option<&TraceStopped> {
        self.0.stop_gate.info()
    }

    /// Snapshot of why and where diagnostic tracing stopped, including a
    /// pending `StoppingForStorage` transition before its marker flushes.
    pub(crate) fn stopped_info_snapshot(&self) -> Option<TraceStopped> {
        self.0.stop_gate.info_snapshot()
    }

    /// Synchronously marks diagnostic tracing stopped for `StorageLevel::Critical`
    /// so no concurrent or immediate caller (such as `trace_changes` on resume
    /// or a Run's first step) can race past the stop before async marker
    /// flushing runs. Returns `Some(stopped_at)` to the single caller that
    /// flipped the gate, which must finish flushing via
    /// [`Self::finish_stop_for_storage`].
    pub(crate) fn mark_stopped_for_storage(&self, folder: &Path, at: SystemTime) -> Option<String> {
        let stopped_at = Timestamp::try_from(at)
            .map_or_else(|_| "1970-01-01T00:00:00Z".to_owned(), |ts| ts.to_string());
        self.0
            .stop_gate
            .begin_storage_stop(folder.to_owned(), stopped_at.clone())
            .then_some(stopped_at)
    }

    /// Completes the critical-storage stop begun by [`Self::mark_stopped_for_storage`]:
    /// closes open handles on the writer actor (if started), records the
    /// `CriticalStorage` gap, writes `trace/stopped.json`, and returns the
    /// final [`TraceStopped`] record alongside its stop [`TraceGap`].
    pub(crate) async fn finish_stop_for_storage(
        &self,
        folder: PathBuf,
        stopped_at: String,
    ) -> (TraceStopped, Option<TraceGap>) {
        if let Some(writer) = self.0.writer.get() {
            let (done, rx) = oneshot::channel();
            if writer
                .send(Entry::Stop {
                    folder: folder.clone(),
                    stopped_at: stopped_at.clone(),
                    done,
                })
                .await
                .is_ok()
                && let Ok(result) = rx.await
            {
                return result;
            }
        }
        self.complete_unstarted_storage_stop(&folder, stopped_at)
            .await
    }

    async fn complete_unstarted_storage_stop(
        &self,
        fallback_folder: &Path,
        fallback_stopped_at: String,
    ) -> (TraceStopped, Option<TraceGap>) {
        let (folder, stopped_at) = match self.0.stop_gate.state_snapshot() {
            DiagnosticState::Stopped(existing) => {
                let stop_gap = stop_gap_reason(&existing.reason)
                    .and_then(|reason| self.0.gap_state.lock().find_by_reason(&reason));
                return (existing, stop_gap);
            }
            DiagnosticState::StoppingForStorage { folder, stopped_at } => (folder, stopped_at),
            DiagnosticState::Active => (fallback_folder.to_owned(), fallback_stopped_at),
        };
        let (_, disk_last_seq) = self.resolve_prior_resume_state().await;
        let info = TraceStopped::storage_critical(&folder, stopped_at.clone());
        let (final_info, won_gap) = self.0.stop_gate.complete_stop_with(info, || {
            let mut gap_state = self.0.gap_state.lock();
            let at_seq = self
                .0
                .next_seq
                .load(Ordering::Acquire)
                .max(disk_last_seq.saturating_add(1))
                .max(gap_state.max_non_stop_to_seq().saturating_add(1))
                .max(1);
            gap_state.record_stop_gap(at_seq, TraceGapReason::CriticalStorage, stopped_at)
        });
        let Some(stop_gap) = won_gap else {
            let final_gap = stop_gap_reason(&final_info.reason)
                .and_then(|reason| self.0.gap_state.lock().find_by_reason(&reason));
            return (final_info, final_gap);
        };
        let run_folder = self.0.folder.clone();
        let written = final_info.clone();
        self.0
            .owner
            .blocking(move || write_stopped_marker(&run_folder, &written))
            .await;
        (final_info, Some(stop_gap))
    }

    /// Stops this Run's trace at the `critical` storage level (ADRs 0031 and
    /// 0122): records the `"no_trace"` stop mark into every open trace file
    /// and `trace/stopped.json`, closes open handles, and ignores all later
    /// entries. Idempotent: calling more than once is a no-op.
    ///
    /// # Cancel safety
    ///
    /// Once the stop flag is set, no later entry is written even if this
    /// future is dropped before the stop marker finishes flushing.
    pub async fn stop_for_storage(&self, folder: PathBuf, at: SystemTime) {
        let Some(stopped_at) = self.mark_stopped_for_storage(&folder, at) else {
            return;
        };
        let _ = self.finish_stop_for_storage(folder, stopped_at).await;
    }

    /// Appends one raw call line to `run_folder`'s `trace/calls.jsonl` and
    /// flushes it, for a dead-owner takeover where no live `RunTrace` actor is
    /// running (ADR 0099, issue 3183).
    ///
    /// # Errors
    ///
    /// Returns an I/O error if encoding, opening, appending, or flushing
    /// `trace/calls.jsonl` fails.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future only stops waiting; the blocking file write runs to
    /// completion once scheduled.
    pub(crate) async fn write_raw_call_once(
        owner: Arc<TaskOwner>,
        run_folder: &Path,
        work: CountedWork,
        operation: &str,
        arrived_at: Timestamp,
        ended: Result<(), &str>,
    ) -> io::Result<()> {
        let line = encode_raw_call_line(operation, arrived_at, ended).map_err(io::Error::other)?;
        let folder = run_folder.to_owned();
        owner
            .blocking(move || {
                let mut files = Files::new(&folder, work);
                files.append(Log::Calls, &line)?;
                files.flush(Log::Calls)
            })
            .await
    }

    /// Starts the writer, unless an entry already did: the Run's work, once,
    /// counted on `E5.run_spawns`, and an entry's on `E5.spawns` when it
    /// tries again after a start failed.
    ///
    /// # Errors
    ///
    /// When the OS refuses the writer's thread; the next entry tries again.
    pub async fn start(&self) -> io::Result<()> {
        self.writer().await.map(drop)
    }

    async fn writer(&self) -> io::Result<&mpsc::Sender<Entry>> {
        self.0
            .writer
            .get_or_try_init(|| async {
                let (entries, mailbox) = mpsc::channel(QUEUE);
                let resume = self.0.actor_resume.lock().take();
                let mut files = Files::new_shared(FilesParts {
                    run_folder: &self.0.folder,
                    work: self.0.work.clone(),
                    stop_gate: self.0.stop_gate.clone(),
                    gap_state: Arc::clone(&self.0.gap_state),
                    max_size: self.0.max_size,
                    clock: self.0.clock,
                    on_stopped: self.0.on_stopped.clone(),
                    on_segment_closed: self.0.on_segment_closed.clone(),
                    runtime: tokio::runtime::Handle::try_current().ok(),
                    resume,
                });
                // `get_or_try_init` runs one start at a time.
                let again = self.0.tried.swap(true, Ordering::Relaxed);
                self.0.work.count(if again {
                    Row::RunTraceSpawns
                } else {
                    Row::RunTraceRunSpawns
                });
                self.0
                    .owner
                    .actor("run trace", mailbox, move |group| files.write(group))?;
                Ok(entries)
            })
            .await
    }

    /// Whether ancillary diagnostic logs (`requests.jsonl`, `provenance.jsonl`,
    /// etc.) should be skipped without formatting or opening files: true when
    /// tracing has stopped OR `trace.max_size == 0` so zero bytes leak past
    /// a zero cap (ADR 0031, ADR 0140).
    fn skips_ancillary_logs(&self) -> bool {
        self.is_stopped() || self.0.max_size == 0
    }

    /// Whether this Run trace will format and write a Provenance entry right
    /// now (`provenance.log` is on, diagnostic tracing has not stopped, and
    /// `trace.max_size > 0`): callers check this before building an entry so
    /// `E5.formatting_off` stays zero when off or once diagnostic tracing has
    /// stopped (ADRs 0122 and 0140).
    #[must_use]
    pub fn logs_provenance(&self) -> bool {
        self.0.logs_provenance && !self.skips_ancillary_logs()
    }

    /// Lazily builds and appends one Provenance entry only when the Run trace
    /// is active (`provenance.log` is on and not stopped), guaranteeing zero
    /// entry formatting when tracing is disabled (`E5.formatting_off == 0`,
    /// ADR 0140).
    ///
    /// # Errors
    ///
    /// When the writer cannot start, or the file cannot be opened or written;
    /// a diagnostic open, write, or flush failure stops diagnostic tracing
    /// permanently with `"no_trace"` and later entries never reopen the file.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future never stops a line being written once it was sent
    /// to the writer.
    pub async fn provenance_with(
        &self,
        build: impl FnOnce() -> serde_json::Value,
    ) -> io::Result<()> {
        if !self.logs_provenance() {
            return Ok(());
        }
        let mut entry = build();
        self.written_masked(Log::Provenance, &mut entry).await
    }

    /// Appends `entry`, one Provenance entry, as a line of the log, masked
    /// by the Run's `Mask`, and returns once it is written. With the Run's
    /// `provenance.log` off or diagnostic tracing stopped, the entry is
    /// neither masked, encoded nor written.
    ///
    /// # Errors
    ///
    /// When the writer cannot start, or the file cannot be opened or written;
    /// a diagnostic failure stops diagnostic tracing with `"no_trace"`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future never stops a line being written once it was
    /// sent to the writer.
    pub async fn provenance(&self, mut entry: serde_json::Value) -> io::Result<()> {
        if !self.logs_provenance() {
            return Ok(());
        }
        self.written_masked(Log::Provenance, &mut entry).await
    }

    /// Appends `entry`, one Human pause record (ADRs 0102 and 0113), as a line
    /// of `trace/pauses.jsonl`, masked by the Run's `Mask` as a kept output,
    /// and returns once it is written.
    ///
    /// # Errors
    ///
    /// When the writer cannot start, or the file cannot be opened or written;
    /// a diagnostic failure stops diagnostic tracing with `"no_trace"`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future never stops a line being written once it was
    /// sent to the writer.
    pub async fn pause(&self, mut entry: serde_json::Value) -> io::Result<()> {
        self.written_masked(Log::Pauses, &mut entry).await
    }

    /// Appends `change`, a setting a resume changed (ADR 0102), as a line of
    /// the settings log, masked by the Run's `Mask` as a kept output, and
    /// returns once it is written.
    ///
    /// # Errors
    ///
    /// When the line cannot be encoded, the writer cannot start, or the
    /// file cannot be opened or written; a diagnostic failure stops diagnostic
    /// tracing with `"no_trace"`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future never stops a line being written once it was
    /// sent to the writer.
    pub async fn setting_changed(&self, change: &impl Serialize) -> io::Result<()> {
        if self.skips_ancillary_logs() {
            return Ok(());
        }
        let mut entry = serde_json::to_value(change)?;
        self.written_masked(Log::Settings, &mut entry).await
    }

    /// Appends `call`, one call a Plugin kind's driver made into an
    /// implementation (ADR 0033), as a line of the Plugin call log, masked
    /// by the Run's `Mask` as a kept output, and returns once it is written.
    ///
    /// # Errors
    ///
    /// When the line cannot be encoded, the writer cannot start, or the
    /// file cannot be opened or written; a diagnostic failure stops diagnostic
    /// tracing with `"no_trace"`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future never stops a line being written once it was
    /// sent to the writer.
    pub async fn plugin_call(&self, call: &impl Serialize) -> io::Result<()> {
        if self.skips_ancillary_logs() {
            return Ok(());
        }
        let mut entry = serde_json::to_value(call)?;
        self.written_masked(Log::PluginCalls, &mut entry).await
    }

    /// Appends `stream`, one opaque `net.connect` or `proxy_tcp` stream a
    /// Plugin opened (ADR 0033, issue 833), as a line of the Plugin stream
    /// log, masked by the Run's `Mask` as a kept output, and returns once it
    /// is written.
    ///
    /// # Errors
    ///
    /// When the line cannot be encoded, the writer cannot start, or the
    /// file cannot be opened or written; a diagnostic failure stops diagnostic
    /// tracing with `"no_trace"`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future never stops a line being written once it was
    /// sent to the writer.
    pub async fn plugin_stream(&self, stream: &impl Serialize) -> io::Result<()> {
        if self.skips_ancillary_logs() {
            return Ok(());
        }
        let mut entry = serde_json::to_value(stream)?;
        self.written_masked(Log::PluginStreams, &mut entry).await
    }

    /// Appends `failure`, one failed Notification delivery attempt (ADRs 0027
    /// and 0129; issue 3892), as a line of `trace/notifications.jsonl`, masked
    /// by the Run's `Mask` as a kept output, and returns once it is written.
    ///
    /// # Errors
    ///
    /// When the line cannot be encoded, the writer cannot start, or the
    /// file cannot be opened or written; a diagnostic failure stops diagnostic
    /// tracing with `"no_trace"`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future never stops a line being written once it was
    /// sent to the writer.
    pub async fn notification_failure(&self, failure: &NotificationFailure) -> io::Result<()> {
        if self.skips_ancillary_logs() {
            return Ok(());
        }
        let mut entry = serde_json::to_value(failure)?;
        self.written_masked(Log::Notifications, &mut entry).await
    }

    /// Writes `entry`, masked by the Run's `Mask` as a kept output, as one
    /// line of `log`.
    async fn written_masked(&self, log: Log, entry: &mut serde_json::Value) -> io::Result<()> {
        if self.skips_ancillary_logs() {
            return Ok(());
        }
        self.0.mask.masks().apply_value(entry, Scope::KeptOutput);
        let mut line = serde_json::to_vec(entry)?;
        line.push(b'\n');
        self.written(log, None, line).await
    }

    /// Records that a command whose method is `method` is being sent to one
    /// of the Run's browsers: its line is written with the next group the
    /// writer writes, and no one waits for it.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may lose the line.
    pub async fn cdp_command(&self, method: &str) {
        /// A line of the CDP command log, encoded as it is.
        #[derive(Serialize)]
        struct Command<'a> {
            method: &'a str,
        }
        if self.skips_ancillary_logs() {
            return;
        }
        let mut line = Vec::with_capacity(method.len() + 14);
        if let Err(error) = serde_json::to_writer(&mut line, &Command { method }) {
            tracing::warn!(%error, "a CDP command line of the Run trace cannot be encoded");
            return;
        }
        line.push(b'\n');
        if let Some(mirror) = &self.0.mirror {
            mirror.try_send(Log::CdpCommands.file(), &line);
        }
        match self.writer().await {
            Ok(writer) => {
                let _ = writer
                    .send(Entry::Append {
                        log: Log::CdpCommands,
                        seq: None,
                        line,
                        written: None,
                    })
                    .await;
            }
            Err(error) => {
                tracing::warn!(%error, "the Run trace's writer cannot start");
            }
        }
    }

    /// The raw call log, its writer started, so a raw call that ends records
    /// itself without waiting, cancelled or not.
    ///
    /// # Errors
    ///
    /// When the writer cannot start; the next raw call tries again.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: a writer it started stays the Run's, for the next call.
    pub async fn calls(&self) -> io::Result<CallLog> {
        if self.skips_ancillary_logs() {
            return Ok(CallLog(None));
        }
        self.writer()
            .await
            .map(|writer| CallLog(Some(writer.clone())))
    }

    /// Configures WARC 1.1 output on this Run's trace writer actor, cutting
    /// any previously committed WARC files back to their committed length on
    /// resume (ADRs 0105, 0122 and 0140 D9).
    ///
    /// # Errors
    ///
    /// When the writer cannot start or cutting back committed files fails.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting; any configuration already sent runs
    /// to completion on the actor.
    pub async fn warc_configure(&self, config: WarcOutputConfig) -> io::Result<()> {
        let writer = self.writer().await?;
        let (done, rx) = oneshot::channel();
        writer
            .send(Entry::WarcConfigure { config, done })
            .await
            .map_err(|_| ended())?;
        rx.await.unwrap_or_else(|_| Err(ended()))
    }

    /// Appends `exchanges` as whole WARC 1.1 `request` + `response` record
    /// pairs on this Run's trace writer actor, rolling over at
    /// `warc.max_file_size`, and returns the updated committed lengths for
    /// every WARC file touched (ADRs 0105, 0122 and 0140 D9).
    ///
    /// # Errors
    ///
    /// When the writer cannot start, WARC output is not configured, or
    /// opening/writing/flushing a WARC file fails.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting; any bytes written without a
    /// matching SQLite commit are cut back on resume.
    pub async fn warc_append(
        &self,
        exchanges: Vec<SanitizedExchange>,
    ) -> io::Result<Vec<CommittedWarcFile>> {
        if exchanges.is_empty() {
            return Ok(Vec::new());
        }
        let writer = self.writer().await?;
        let (done, rx) = oneshot::channel();
        writer
            .send(Entry::WarcAppend { exchanges, done })
            .await
            .map_err(|_| ended())?;
        rx.await.unwrap_or_else(|_| Err(ended()))
    }

    /// Rolls back the bytes written by the immediately preceding
    /// [`Self::warc_append`] when its attempt did not commit in SQLite
    /// (ADR 0122).
    ///
    /// # Errors
    ///
    /// When the writer cannot start, WARC output is not configured, or
    /// truncating/removing the uncommitted tail fails.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting; any rollback already sent runs to
    /// completion on the actor.
    pub async fn warc_rollback(&self) -> io::Result<()> {
        let writer = self.writer().await?;
        let (done, rx) = oneshot::channel();
        writer
            .send(Entry::WarcRollback { done })
            .await
            .map_err(|_| ended())?;
        rx.await.unwrap_or_else(|_| Err(ended()))
    }

    /// Sends `entry` to the writer, starting it first unless an entry did,
    /// and waiting for its place in the mailbox.
    async fn sent(&self, entry: Entry) -> io::Result<()> {
        if self.skips_ancillary_logs() {
            return Ok(());
        }
        self.writer().await?.send(entry).await.map_err(|_| ended())
    }

    /// Sends `line` to the writer for `log` and waits until it is written.
    async fn written(&self, log: Log, seq: Option<u64>, line: Vec<u8>) -> io::Result<()> {
        if self.skips_ancillary_logs() {
            return Ok(());
        }
        if let Some(mirror) = &self.0.mirror {
            mirror.send(log.file(), &line).await;
        }
        let writer = self.writer().await?;
        let (written, wrote) = oneshot::channel();
        writer
            .send(Entry::Append {
                log,
                seq,
                line,
                written: Some(written),
            })
            .await
            .map_err(|_| ended())?;
        wrote.await.unwrap_or_else(|_| Err(ended()))
    }
}

/// The Run trace's raw call log (ADR 0099, G8), through the Run's started
/// writer (or a no-op handle once diagnostic tracing has stopped).
#[derive(Debug)]
pub struct CallLog(Option<mpsc::Sender<Entry>>);

/// Encodes one JSONL line for the Run trace's raw call log (`trace/calls.jsonl`).
fn encode_raw_call_line(
    operation: &str,
    arrived_at: Timestamp,
    ended: Result<(), &str>,
) -> serde_json::Result<Vec<u8>> {
    /// A line of the raw call log, its members in the order written.
    #[derive(Serialize)]
    struct Line<'l> {
        operation: &'l str,
        raw: bool,
        arrived_at: Timestamp,
        ended: Ended<'l>,
    }
    /// How the call ended: `"answered"`, or `{"failed": code}`.
    #[derive(Serialize)]
    #[serde(rename_all = "snake_case")]
    enum Ended<'l> {
        Answered,
        Failed(&'l str),
    }
    let entry = Line {
        operation,
        raw: true,
        arrived_at,
        ended: ended.map_or_else(Ended::Failed, |()| Ended::Answered),
    };
    let mut line = serde_json::to_vec(&entry)?;
    line.push(b'\n');
    Ok(line)
}

impl CallLog {
    /// Records a raw call of `operation` that arrived at `arrived_at` and
    /// ended as `ended`: answered, or failed with its Error code. Its line
    /// is written with the next group the writer writes, and no one waits
    /// for it. It is lost with a `warn` event when the writer's mailbox is
    /// full, and with a `debug` one once the Run has ended; a call that ends
    /// its Run writes its [`RawCallLine`] before that end.
    pub fn raw_call(&self, operation: &str, arrived_at: Timestamp, ended: Result<(), &str>) {
        let _ = self.try_enqueue(operation, arrived_at, ended, None);
    }

    /// Records a raw call of `operation` that arrived at `arrived_at` and
    /// ended as `ended`, waiting until the Run trace writer flushes the line
    /// to `trace/calls.jsonl` (ADR 0099).
    ///
    /// Enqueueing stays non-blocking (`try_send`): when the writer's mailbox
    /// is full, the line is dropped with a `warn` event rather than blocking
    /// the call (ADR 0099 Note 3), and once the Run has ended it logs at
    /// `debug`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting; a line already accepted by the
    /// writer is still written.
    pub async fn write_flushed(
        &self,
        operation: &str,
        arrived_at: Timestamp,
        ended: Result<(), &str>,
    ) {
        let (written, wrote) = oneshot::channel();
        if !self.try_enqueue(operation, arrived_at, ended, Some(written)) {
            return;
        }
        match wrote.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(
                %error,
                operation,
                "a raw call could not be written to the Run trace"
            ),
            Err(_) => tracing::debug!(
                operation,
                "a raw call is not in the Run trace: its Run has ended"
            ),
        }
    }

    fn try_enqueue(
        &self,
        operation: &str,
        arrived_at: Timestamp,
        ended: Result<(), &str>,
        written: Option<oneshot::Sender<io::Result<()>>>,
    ) -> bool {
        let Some(sender) = &self.0 else {
            return false;
        };
        let line = match encode_raw_call_line(operation, arrived_at, ended) {
            Ok(line) => line,
            Err(error) => {
                tracing::warn!(%error, "a raw call line of the Run trace cannot be encoded");
                return false;
            }
        };
        let sent = sender.try_send(Entry::Append {
            log: Log::Calls,
            seq: None,
            line,
            written,
        });
        match sent {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                tracing::warn!(
                    operation,
                    "a raw call is not in the Run trace: its writer's mailbox is full"
                );
                false
            }
            Err(TrySendError::Closed(_)) => {
                tracing::debug!(
                    operation,
                    "a raw call is not in the Run trace: its Run has ended"
                );
                false
            }
        }
    }
}

/// A raw call's line in the trace of the live Run it names (ADR 0099, G8),
/// written once: by the call when it ends, with how it ended, or, for a
/// call that ends that Run or waits for its end, by the Run's end, as
/// answered, before the end stops the writer, whichever comes first.
#[derive(Debug)]
pub struct RawCallLine {
    run: RunId,
    log: CallLog,
    operation: &'static str,
    arrived_at: Timestamp,
    written: OnceLock<()>,
}

impl RawCallLine {
    /// The line of a raw call of `operation`, arrived at `arrived_at`,
    /// naming the Run `run`, whose raw call log is `log`.
    pub fn new(run: RunId, log: CallLog, operation: &'static str, arrived_at: Timestamp) -> Self {
        Self {
            run,
            log,
            operation,
            arrived_at,
            written: OnceLock::new(),
        }
    }

    /// Whether this line belongs to `run_id`'s trace.
    pub fn is_for(&self, run_id: &RunId) -> bool {
        &self.run == run_id
    }

    /// Whether it was written.
    pub fn is_written(&self) -> bool {
        self.written.get().is_some()
    }

    /// Writes the line, the call `ended` as it says, unless it was written.
    pub fn write(&self, ended: Result<(), &str>) {
        if self.written.set(()).is_ok() {
            self.log.raw_call(self.operation, self.arrived_at, ended);
        }
    }

    /// Writes the line, the call `ended` as it says, unless it was written,
    /// and waits until the Run trace writer flushes it to `trace/calls.jsonl`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting; a line already accepted by the
    /// writer is still written.
    pub async fn write_flushed(&self, ended: Result<(), &str>) {
        if self.written.set(()).is_ok() {
            self.log
                .write_flushed(self.operation, self.arrived_at, ended)
                .await;
        }
    }
}

/// The error of an entry the writer took no more, once the Run ended.
fn ended() -> io::Error {
    io::Error::other("the Run trace's writer has ended with its Run")
}

/// Name of the Run trace request-log note recording a transport-level resend
/// of a hop the site never processed (ADR 0118).
pub const TRANSPORT_RESEND: &str = "fetch.transport_resend";

/// Closed reason enum for [`TransportResend`] (ADR 0118).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportResendReason {
    /// Remote graceful HTTP/2 `GOAWAY(NO_ERROR)` whose `last_stream_id`
    /// sits below the request's stream.
    GoawayUnprocessed,
    /// HTTP/2 `RST_STREAM(REFUSED_STREAM)`.
    RefusedStream,
    /// HTTP/2 `HTTP_1_1_REQUIRED`, retried over HTTP/1.1.
    #[serde(rename = "http_1_1_required")]
    Http11Required,
    /// HTTP `421 Misdirected Request`, retried on a dedicated origin connection.
    #[serde(rename = "misdirected_request_421")]
    MisdirectedRequest421,
    /// Positively proven idle reused HTTP/1.1 connection closed or reset before
    /// any response byte on an eligible read.
    ReusedConnectionClosed,
    /// HTTP/1.1 `408 Request Timeout` on a positively proven idle reused
    /// connection for an eligible read.
    #[serde(rename = "reused_http1_408")]
    ReusedHttp1408,
}

/// Payload of a `fetch.transport_resend` line in `trace/requests.jsonl` (ADR 0118).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportResend {
    /// The hop's URL.
    pub url: String,
    /// Positive non-processing evidence that justified the resend.
    pub reason: TransportResendReason,
    /// Wire bytes attributed to the resend (request + any discarded response head).
    pub bytes: u64,
    /// The protocol observed on the failed initial attempt (`"h2"`, `"http/1.1"`, or `"http"`).
    pub protocol: String,
    /// Whether the failed initial attempt reused a positively proven idle connection.
    pub reused: bool,
}

/// The Run trace's request log, through the Run's writer.
#[derive(Clone, Debug)]
pub struct RequestLog {
    trace: RunTrace,
}

impl RequestLog {
    /// The request log of the Run whose Run trace is `trace`.
    pub fn new(trace: &RunTrace) -> Self {
        Self {
            trace: trace.clone(),
        }
    }

    /// Whether the Run trace has stopped writing (e.g. tracing off, critical
    /// storage, or `trace.max_size == 0`), so callers can skip payload
    /// formatting before logging (`E5`).
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.trace.skips_ancillary_logs()
    }

    /// Records a transport-level resend of an unprocessed hop (`fetch.transport_resend`,
    /// ADR 0118) without waiting, obeying `E5` (zero formatting, file opens, or
    /// spawns when stopped).
    pub fn transport_resend(&self, resend: &TransportResend) {
        self.line_now(TRANSPORT_RESEND, resend);
    }

    /// Records that a request no call waited for failed, without waiting,
    /// as [`Self::record_now`] records a line.
    pub fn request_failed(&self, failed: &RequestFailed) {
        self.record_now(&PAGE_REQUEST_FAILED, failed);
    }

    /// Records `event` with its `data` as [`Self::record`] does, without
    /// waiting: its line goes to the Run's writer at once once an entry
    /// started it, else, before that or while the writer's mailbox is
    /// full, through a task of the Run, which a caller counting the tasks
    /// it starts counts (`C5.spawns`). A line that cannot be encoded, or
    /// that the writer cannot write, is logged.
    pub fn record_now(&self, event: &Event, data: &impl Serialize) {
        self.line_now(event.name, data);
    }

    /// Records a request a site's service worker sent itself, which no
    /// page's event reports (ADR 0121), as `service_worker.request`,
    /// without waiting, as [`Self::record_now`] records a line.
    pub fn service_worker_request(&self, request: &ServiceWorkerRequest) {
        self.line_now(SERVICE_WORKER_REQUEST, request);
    }

    /// Records a note of the engine's own named `name` with `data`, without
    /// waiting, as [`Self::record_now`] records a line.
    pub fn note_now(&self, name: &str, data: &impl Serialize) {
        self.line_now(name, data);
    }

    /// Records the line `name` with its `data` as [`Self::record_now`]
    /// says.
    fn line_now(&self, name: &str, data: &impl Serialize) {
        if self.trace.skips_ancillary_logs() {
            return;
        }
        let (seq, line) = match self.line(name, data) {
            Ok(encoded) => encoded,
            Err(error) => {
                tracing::warn!(%error, "a line of the Run trace's request log cannot be encoded");
                return;
            }
        };
        if let Some(mirror) = &self.trace.0.mirror {
            mirror.try_send(Log::Requests.file(), &line);
        }
        let entry = Entry::Append {
            log: Log::Requests,
            seq: Some(seq),
            line,
            written: None,
        };
        let entry = match self.trace.0.writer.get() {
            None => entry,
            Some(writer) => match writer.try_send(entry) {
                Ok(()) => return,
                Err(TrySendError::Closed(_)) => {
                    tracing::debug!(
                        "a line of the request log is not in the Run trace: its Run has ended"
                    );
                    return;
                }
                Err(TrySendError::Full(entry)) => entry,
            },
        };
        let trace = self.trace.clone();
        self.trace.0.owner.spawn(async move {
            if let Err(error) = trace.sent(entry).await {
                tracing::warn!(%error, "the Run trace did not take a line of its request log");
            }
        });
    }

    /// Records `event` with its `data`, as the event stream carries it, such
    /// as a page's `page.request_failed` with its `PageRequest`.
    ///
    /// # Errors
    ///
    /// When the file cannot be written.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future never stops a line being written once it was
    /// sent to the writer.
    pub async fn record(&self, event: &Event, data: &impl Serialize) -> io::Result<()> {
        self.record_line(event.name, data).await
    }

    /// Records a note of the engine's own named `name`, with its `data`,
    /// on a response no event reports, such as a crawl's
    /// `crawl.retry_after_unparsable` (ADR 0118). It counts on
    /// `C5.entries` as every line of the log does.
    ///
    /// # Errors
    ///
    /// When the file cannot be written.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future never stops a line being written once it was
    /// sent to the writer.
    pub async fn note(&self, name: &str, data: &impl Serialize) -> io::Result<()> {
        self.record_line(name, data).await
    }

    /// Writes the line `name` with its `data` and waits until it is
    /// written.
    async fn record_line(&self, name: &str, data: &impl Serialize) -> io::Result<()> {
        if self.trace.skips_ancillary_logs() {
            return Ok(());
        }
        let (seq, line) = self.line(name, data)?;
        self.trace.written(Log::Requests, Some(seq), line).await
    }

    /// Encodes the line once, from the event's own data, and masks it as
    /// text, string by string only where a masked value broke it, as a
    /// call's answer is (#1882's E5-1); it counts on `C5.entries`.
    fn line(&self, name: &str, data: &impl Serialize) -> serde_json::Result<(u64, Vec<u8>)> {
        /// A line of the request log, its members in the order of their
        /// names, stamped with a shared monotonic Timeline `seq` and RFC 3339
        /// UTC `timestamp` so `run.timeline` merges `requests.jsonl` with
        /// `segment-*.jsonl` stably on live Runs without shifting cursors.
        #[derive(Serialize)]
        struct Line<'l, D> {
            data: &'l D,
            event: &'l str,
            seq: u64,
            timestamp: Timestamp,
        }
        let trace = &self.trace.0;
        let seq = self.trace.next_timeline_seq();
        let timestamp = trace.clock.timestamp();
        let mut line = serde_json::to_vec(&Line {
            data,
            event: name,
            seq,
            timestamp,
        })?;
        line.push(b'\n');
        let line = trace.mask.masks().apply_json_line(line, Scope::KeptOutput);
        trace.work.count(Row::InterceptedEntries);
        Ok((seq, line))
    }
}

/// Rewrites the `"seq"` field of a Browser-host mirrored JSON line to the
/// engine-allocated monotonic sequence number `seq` so mirrored records never
/// collide with local engine records in Timeline pagination or artifact
/// handles.
fn rewrite_mirrored_seq(mut line: Vec<u8>, seq: u64) -> Vec<u8> {
    if let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&line)
        && let Some(object) = value.as_object_mut()
    {
        object.insert("seq".to_owned(), serde_json::Value::from(seq));
        if let Ok(mut encoded) = serde_json::to_vec(&value) {
            encoded.push(b'\n');
            return encoded;
        }
    }
    if !line.ends_with(b"\n") {
        line.push(b'\n');
    }
    line
}

fn mask_string(text: &mut String, masks: &Masks) {
    if let Cow::Owned(masked) = masks.apply(text, Scope::KeptOutput) {
        *text = masked;
    }
}

fn mask_opt_string(slot: &mut Option<String>, masks: &Masks) {
    if let Some(text) = slot.as_mut() {
        mask_string(text, masks);
    }
}

/// Masks every text field and text/JSON inline artifact of `record` under
/// `Scope::KeptOutput` BEFORE Base64 encoding so resolved Secrets inside DOM
/// snapshots are masked cleanly without corrupting Base64 payloads or SHA-256
/// digests.
fn mask_timeline_record(record: &mut TimelineRecord, masks: &Masks) {
    if !masks.has_masks(Scope::KeptOutput) {
        return;
    }
    mask_string(&mut record.timestamp, masks);
    mask_opt_string(&mut record.page_id, masks);
    mask_opt_string(&mut record.name, masks);
    mask_opt_string(&mut record.url, masks);
    mask_opt_string(&mut record.outcome, masks);
    mask_opt_string(&mut record.method, masks);
    mask_opt_string(&mut record.level, masks);
    mask_opt_string(&mut record.message, masks);
    if let Some(network) = record.network.as_mut() {
        mask_opt_string(&mut network.resource_type, masks);
        mask_opt_string(&mut network.mime_type, masks);
        mask_opt_string(&mut network.tier, masks);
        for (name, value) in &mut network.request_headers {
            mask_string(name, masks);
            mask_string(value, masks);
        }
        for (name, value) in &mut network.response_headers {
            mask_string(name, masks);
            mask_string(value, masks);
        }
    }
    if let Some(frame) = record.frame.as_mut() {
        mask_string(&mut frame.content_type, masks);
    }
    if let Some(dom) = record.dom_snapshot.as_mut() {
        mask_string(&mut dom.content_type, masks);
        if (dom.content_type == "application/json" || dom.content_type.starts_with("text/"))
            && let Ok(decoded) = BASE64.decode(dom.data_base64.as_bytes())
        {
            let masked = if dom.content_type == "application/json" {
                masks.apply_json_line(decoded.clone(), Scope::KeptOutput)
            } else {
                masks.apply_bytes(&decoded, Scope::KeptOutput).into_owned()
            };
            if masked != decoded {
                *dom = StoredArtifact::from_bytes(dom.content_type.clone(), &masked);
            }
        }
    }
}

/// Runs blocking cap enforcement for an active resumed Run whose writer actor
/// never started before Run end (R2-B6d).
fn enforce_unstarted_resumed_cap(
    run_folder: &Path,
    init: ActorResumeInit,
    max_size: u64,
    recorded_at: &str,
) -> (Vec<SegmentMeta>, u64, cap::CapRunResult) {
    let segment_max_bytes = cap::effective_segment_max_bytes(max_size);
    let mode = match init.segments {
        Some(completed) => segments::SegmentResumeMode::Preloaded {
            completed,
            min_next_segment_id: init.min_next_segment_id,
            last_written_seq: init.last_written_seq,
        },
        None => segments::SegmentResumeMode::ScanOnFirstWrite {
            min_next_segment_id: init.min_next_segment_id,
        },
    };
    let mut seg_writer = segments::SegmentWriter::new(segment_max_bytes, mode);
    seg_writer.ensure_initialized(run_folder);
    let ancillary = init
        .ancillary_bytes
        .unwrap_or_else(|| cap::ancillary_trace_bytes_on_disk(run_folder));
    let cap_result =
        if seg_writer.completed().is_empty() && seg_writer.next_segment_id() <= 1 && max_size > 0 {
            cap::CapRunResult {
                outcome: cap::CapOutcome::default(),
                error: None,
            }
        } else {
            cap::enforce_cap_on_segments(
                run_folder,
                &mut seg_writer,
                ancillary,
                max_size,
                recorded_at,
            )
        };
    let last_seq = seg_writer.last_seq();
    (seg_writer.completed().to_vec(), last_seq, cap_result)
}

/// Ancillary diagnostic bytes tracked by [`Files`]: fresh Runs and preloaded
/// resumed Runs start [`Self::Tracked`], whereas lazy resumed Runs start
/// [`Self::PendingDiskScan`] and seed from disk plus currently unflushed
/// `BufWriter` bytes once before the first cap check.
#[derive(Clone, Copy)]
enum AncillaryBytes {
    PendingDiskScan,
    Tracked(u64),
}

impl AncillaryBytes {
    fn add(&mut self, bytes: u64) {
        if let Self::Tracked(n) = self {
            *n = n.saturating_add(bytes);
        }
    }

    fn ensure_seeded(&mut self, run_folder: &Path, buffered_bytes: u64) -> u64 {
        match *self {
            Self::Tracked(n) => n,
            Self::PendingDiskScan => {
                let total =
                    cap::ancillary_trace_bytes_on_disk(run_folder).saturating_add(buffered_bytes);
                *self = Self::Tracked(total);
                total
            }
        }
    }
}

/// The writer's state, on its actor: each file's buffered handle, opened at
/// its first entry.
struct Files {
    folder: PathBuf,
    work: CountedWork,
    /// Whether the trace's folder was created.
    made: bool,
    /// Whether its creation was tried.
    folder_tried: bool,
    /// Whether each file's open was tried.
    file_tried: [bool; Log::COUNT],
    held: [Option<BufWriter<File>>; Log::COUNT],
    /// How many flushed lines were written to each log file.
    lines: [u64; Log::COUNT],
    /// Highest Timeline `seq` durably flushed to `trace/requests.jsonl` (R2-B6c).
    last_flushed_request_seq: u64,
    /// Unified diagnostic stop gate shared with [`RunTrace`] (ADRs 0031, 0122).
    stop_gate: StopGate,
    /// Shared gap ledger updated on cap eviction and trace stop.
    gap_state: Arc<crate::sync::Mutex<GapState>>,
    /// Configured diagnostic size cap (`trace.max_size`).
    max_size: u64,
    /// Approximate bytes appended to ancillary diagnostic logs on this actor.
    ancillary_bytes: AncillaryBytes,
    /// Whether cap eviction mutated or deleted any segment during this epoch.
    cap_mutated: bool,
    /// Clock used to timestamp write-failure stops.
    clock: Clock,
    /// Optional hook invoked once when diagnostic tracing stops on write failure.
    on_stopped: Option<OnTraceStopped>,
    /// Optional hook invoked when a Timeline segment rolls over.
    on_segment_closed: Option<OnSegmentClosed>,
    /// Tokio runtime entered before invoking `on_stopped` or `on_segment_closed`
    /// on a dedicated actor thread (`BlockingPolicy::Threads`).
    runtime: Option<tokio::runtime::Handle>,
    /// Append-only 16 MiB Timeline segment writer (ADR 0031, ADR 0140).
    segments: segments::SegmentWriter,
    /// WARC 1.1 output writer when `warc.enabled` is true for this Run
    /// (ADRs 0105, 0122 and 0140 D9).
    warc: Option<warc::WarcOutput>,
}

/// Per-batch state accumulated while [`Files::write`] processes a drained
/// mailbox group.
struct WriteBatch {
    failed: [Option<io::ErrorKind>; Log::COUNT],
    touched: [bool; Log::COUNT],
    pending_lines: [u64; Log::COUNT],
    pending_request_seq: u64,
    waiting: Vec<(usize, oneshot::Sender<io::Result<()>>)>,
    segments_touched: bool,
    segments_failed: Option<io::ErrorKind>,
    segments_waiting: Vec<oneshot::Sender<io::Result<()>>>,
}

impl WriteBatch {
    fn new() -> Self {
        Self {
            failed: [None; Log::COUNT],
            touched: [false; Log::COUNT],
            pending_lines: [0_u64; Log::COUNT],
            pending_request_seq: 0,
            waiting: Vec::new(),
            segments_touched: false,
            segments_failed: None,
            segments_waiting: Vec::new(),
        }
    }

    fn any_failed(&self) -> bool {
        self.failed.iter().any(Option::is_some) || self.segments_failed.is_some()
    }

    fn first_error_kind(&self) -> io::ErrorKind {
        self.segments_failed
            .or_else(|| self.failed.iter().flatten().copied().next())
            .unwrap_or(io::ErrorKind::Other)
    }
}

struct FilesParts<'a> {
    run_folder: &'a Path,
    work: CountedWork,
    stop_gate: StopGate,
    gap_state: Arc<crate::sync::Mutex<GapState>>,
    max_size: u64,
    clock: Clock,
    on_stopped: Option<OnTraceStopped>,
    on_segment_closed: Option<OnSegmentClosed>,
    runtime: Option<tokio::runtime::Handle>,
    resume: Option<ActorResumeInit>,
}

impl Files {
    fn new(run_folder: &Path, work: CountedWork) -> Self {
        Self::new_shared(FilesParts {
            run_folder,
            work,
            stop_gate: StopGate::active(),
            gap_state: Arc::new(crate::sync::Mutex::new(GapState::default())),
            max_size: DEFAULT_TRACE_MAX_SIZE,
            clock: Clock::system(),
            on_stopped: None,
            on_segment_closed: None,
            runtime: None,
            resume: None,
        })
    }

    fn new_shared(parts: FilesParts<'_>) -> Self {
        let segment_max_bytes = cap::effective_segment_max_bytes(parts.max_size);
        let last_flushed_request_seq = parts.resume.as_ref().map_or(0, |r| r.last_written_seq);
        let (segment_mode, ancillary_bytes) = match parts.resume {
            None => (
                segments::SegmentResumeMode::Fresh,
                AncillaryBytes::Tracked(0),
            ),
            Some(init) => {
                let mode = match init.segments {
                    Some(completed) => segments::SegmentResumeMode::Preloaded {
                        completed,
                        min_next_segment_id: init.min_next_segment_id,
                        last_written_seq: init.last_written_seq,
                    },
                    None => segments::SegmentResumeMode::ScanOnFirstWrite {
                        min_next_segment_id: init.min_next_segment_id,
                    },
                };
                let ancillary = match init.ancillary_bytes {
                    Some(bytes) => AncillaryBytes::Tracked(bytes),
                    None => AncillaryBytes::PendingDiskScan,
                };
                (mode, ancillary)
            }
        };
        Self {
            folder: parts.run_folder.to_owned(),
            work: parts.work,
            made: false,
            folder_tried: false,
            file_tried: [false; Log::COUNT],
            held: [const { None }; Log::COUNT],
            lines: [0; Log::COUNT],
            last_flushed_request_seq,
            stop_gate: parts.stop_gate,
            gap_state: parts.gap_state,
            max_size: parts.max_size,
            ancillary_bytes,
            cap_mutated: false,
            clock: parts.clock,
            on_stopped: parts.on_stopped,
            on_segment_closed: parts.on_segment_closed,
            runtime: parts.runtime,
            segments: segments::SegmentWriter::new(segment_max_bytes, segment_mode),
            warc: None,
        }
    }

    fn buffered_ancillary_bytes(&self) -> u64 {
        self.held
            .iter()
            .flatten()
            .map(|writer| u64::try_from(writer.buffer().len()).unwrap_or(u64::MAX))
            .fold(0_u64, u64::saturating_add)
    }

    fn stopped_at_now(&self) -> String {
        Timestamp::try_from(self.clock.point_in_time())
            .map_or_else(|_| "1970-01-01T00:00:00Z".to_owned(), |ts| ts.to_string())
    }

    fn stop_on_write_failure_now(&mut self) -> (TraceStopped, Option<TraceGap>) {
        let stopped_at = self.stopped_at_now();
        self.stop_on_write_failure(stopped_at)
    }

    /// Writes `group`, what the mailbox held, in order: each line into its
    /// file's buffer, then each file it touched in one `write`, then tells
    /// each waiting sender how its line went. A diagnostic log open, write, or
    /// flush failure discards the failed handle without flushing, stops
    /// diagnostic tracing permanently with `"no_trace"` (`"write_failed"`),
    /// and leaves essential WARC output unaffected (#4902; ADRs 0031 and 0122).
    fn write(&mut self, group: Vec<Entry>) {
        let mut batch = WriteBatch::new();
        for entry in group {
            match entry {
                Entry::Append {
                    log,
                    seq,
                    line,
                    written,
                } => {
                    self.append_entry(&mut batch, log, seq, &line, written);
                }
                Entry::TimelineAppend {
                    seq,
                    line,
                    has_frames,
                    written,
                } => {
                    self.append_timeline_entry(&mut batch, seq, &line, has_frames, written);
                }
                Entry::FlushSegments { done } => {
                    let _ = done.send(self.flush_segments_entry(&mut batch));
                }
                Entry::FinalizeForEnd { done } => {
                    let result = self.finalize_for_end_entry(&mut batch);
                    let _ = done.send(result);
                }
                Entry::Stop {
                    folder,
                    stopped_at,
                    done,
                } => {
                    let result = self.stop_entry(&mut batch, &folder, stopped_at);
                    let _ = done.send(result);
                }
                Entry::WarcConfigure { config, done } => {
                    let result =
                        warc::WarcOutput::configure(config, self.work.clone()).map(|out| {
                            self.warc = Some(out);
                        });
                    let _ = done.send(result);
                }
                Entry::WarcAppend { exchanges, done } => {
                    let _ = done.send(self.warc_mut().and_then(|warc| warc.append(&exchanges)));
                }
                Entry::WarcRollback { done } => {
                    let _ = done.send(self.warc_mut().and_then(warc::WarcOutput::rollback));
                }
            }
        }
        self.flush_touched(
            batch.touched,
            &mut batch.pending_lines,
            &mut batch.failed,
            &mut batch.pending_request_seq,
        );
        if batch.segments_touched
            && batch.segments_failed.is_none()
            && let Err(error) = self.segments.flush()
        {
            tracing::warn!(%error, "the Run trace Timeline segment cannot be flushed");
            batch.segments_failed.get_or_insert(error.kind());
        }
        self.discard_failed(&batch.failed);
        if batch.segments_failed.is_some() {
            self.segments.discard_current();
        }
        if batch.any_failed() && !self.stop_gate.is_finalized() {
            let _ = self.stop_on_write_failure_now();
        }
        for (at, written) in batch.waiting {
            let _ = written.send(batch.failed[at].map_or(Ok(()), |kind| {
                Err(io::Error::new(kind, "the Run trace cannot be written"))
            }));
        }
        for written in batch.segments_waiting {
            let _ = written.send(batch.segments_failed.map_or(Ok(()), |kind| {
                Err(io::Error::new(
                    kind,
                    "the Run trace Timeline segment cannot be written",
                ))
            }));
        }
    }

    fn flush_segments_entry(&mut self, batch: &mut WriteBatch) -> io::Result<Vec<SegmentMeta>> {
        self.flush_touched(
            batch.touched,
            &mut batch.pending_lines,
            &mut batch.failed,
            &mut batch.pending_request_seq,
        );
        batch.touched = [false; Log::COUNT];
        self.discard_failed(&batch.failed);
        if let Some(kind) = batch.segments_failed {
            batch.segments_touched = false;
            self.segments.discard_current();
            if !self.stop_gate.is_finalized() {
                let _ = self.stop_on_write_failure_now();
            }
            return Err(io::Error::new(
                kind,
                "the Run trace Timeline segment cannot be flushed",
            ));
        }
        let res = self.segments.snapshot_metas();
        batch.segments_touched = false;
        if let Err(ref error) = res {
            tracing::warn!(%error, "the Run trace Timeline segment cannot be flushed");
            batch.segments_failed.get_or_insert(error.kind());
            self.segments.discard_current();
        }
        if batch.any_failed() && !self.stop_gate.is_finalized() {
            let _ = self.stop_on_write_failure_now();
        }
        res
    }

    fn append_timeline_entry(
        &mut self,
        batch: &mut WriteBatch,
        seq: u64,
        line: &[u8],
        has_frames: bool,
        written: Option<oneshot::Sender<io::Result<()>>>,
    ) {
        if self.stop_gate.is_stopped() {
            if let Some(written) = written {
                let _ = written.send(Ok(()));
            }
            return;
        }
        if batch.segments_failed.is_some() {
            if let Some(written) = written {
                batch.segments_waiting.push(written);
            }
            return;
        }
        if batch.any_failed() {
            if let Some(written) = written {
                let _ = written.send(Ok(()));
            }
            return;
        }
        batch.segments_touched = true;
        match self.segments.append(
            &self.folder,
            &self.work,
            &mut self.made,
            &mut self.folder_tried,
            seq,
            line,
            has_frames,
        ) {
            Ok(Some(closed_meta)) => {
                let (update, cap_error) = self.enforce_cap_after_rollover(closed_meta);
                self.notify_segment_closed(update);
                if let Some(error) = cap_error {
                    tracing::warn!(%error, "Run trace cap eviction failed at segment boundary");
                    batch.segments_failed.get_or_insert(error.kind());
                }
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, "the Run trace Timeline segment cannot be written");
                batch.segments_failed.get_or_insert(error.kind());
            }
        }
        if let Some(written) = written {
            batch.segments_waiting.push(written);
        }
    }

    fn enforce_cap_after_rollover(
        &mut self,
        closed_meta: SegmentMeta,
    ) -> (SegmentUpdate, Option<io::Error>) {
        let ancillary_bytes = self
            .ancillary_bytes
            .ensure_seeded(&self.folder, self.buffered_ancillary_bytes());
        let recorded_at = self.clock.timestamp().to_string();
        let cap_result = cap::enforce_cap_on_segments(
            &self.folder,
            &mut self.segments,
            ancillary_bytes,
            self.max_size,
            &recorded_at,
        );
        let outcome = cap_result.outcome;
        if !outcome.updated_segments.is_empty() || !outcome.removed_segment_ids.is_empty() {
            self.cap_mutated = true;
        }
        let gaps_for_index = if outcome.gaps.is_empty() {
            Vec::new()
        } else {
            let mut gap_state = self.gap_state.lock();
            gap_state.extend(outcome.gaps);
            gap_state.snapshot()
        };
        let replace_gaps = !gaps_for_index.is_empty();
        let mut upserted = Vec::new();
        let closed_removed = outcome
            .removed_segment_ids
            .contains(&closed_meta.segment_id);
        let closed_updated = outcome
            .updated_segments
            .iter()
            .any(|seg| seg.segment_id == closed_meta.segment_id);
        if !closed_removed && !closed_updated {
            upserted.push(closed_meta);
        }
        upserted.extend(outcome.updated_segments);
        (
            SegmentUpdate {
                upserted,
                removed_ids: outcome.removed_segment_ids,
                gaps: gaps_for_index,
                replace_gaps,
            },
            cap_result.error,
        )
    }

    fn finalize_for_end_entry(
        &mut self,
        batch: &mut WriteBatch,
    ) -> (EndTraceSnapshot, Option<io::Error>) {
        // Drain all ancillary writes queued earlier in this same mailbox batch
        // before inspecting failure state, computing ancillary bytes, or replying.
        self.flush_touched(
            batch.touched,
            &mut batch.pending_lines,
            &mut batch.failed,
            &mut batch.pending_request_seq,
        );
        batch.touched = [false; Log::COUNT];
        self.discard_failed(&batch.failed);

        let mut is_never = false;
        let io_error = match self.stop_gate.state_snapshot() {
            DiagnosticState::Stopped(info) => {
                is_never = info.reason == "never";
                if !is_never {
                    self.segments.ensure_initialized(&self.folder);
                }
                batch.segments_touched = false;
                None
            }
            DiagnosticState::StoppingForStorage { folder, stopped_at } => {
                self.segments.ensure_initialized(&self.folder);
                if batch.segments_touched
                    && batch.segments_failed.is_none()
                    && let Err(error) = self.segments.flush()
                {
                    tracing::warn!(%error, "the Run trace Timeline segment cannot be flushed");
                    batch.segments_failed.get_or_insert(error.kind());
                }
                batch.segments_touched = false;
                if batch.segments_failed.is_some() {
                    self.segments.discard_current();
                }
                if batch.any_failed() {
                    let _ = self.stop_on_write_failure_now();
                    Some(io::Error::new(
                        batch.first_error_kind(),
                        "the Run trace cannot be written",
                    ))
                } else {
                    let _ = self.stop_now(&folder, "storage_critical", stopped_at);
                    None
                }
            }
            DiagnosticState::Active => self.finalize_active_for_end(batch),
        };
        let mut gap_state = self.gap_state.lock();
        gap_state.close_low_storage();
        let gaps = gap_state.snapshot();
        drop(gap_state);
        (
            EndTraceSnapshot {
                segments: if is_never {
                    Vec::new()
                } else {
                    self.segments.completed().to_vec()
                },
                gaps,
                cap_mutated: self.cap_mutated,
            },
            io_error,
        )
    }

    fn finalize_active_for_end(&mut self, batch: &mut WriteBatch) -> Option<io::Error> {
        self.segments.ensure_initialized(&self.folder);
        if batch.any_failed() {
            if batch.segments_failed.is_some() {
                self.segments.discard_current();
            }
            batch.segments_touched = false;
            let _ = self.stop_on_write_failure_now();
            return Some(io::Error::new(
                batch.first_error_kind(),
                "the Run trace cannot be written",
            ));
        }
        let ancillary_bytes = self
            .ancillary_bytes
            .ensure_seeded(&self.folder, self.buffered_ancillary_bytes());
        match self.segments.close_active_for_end() {
            Ok(_) => {
                batch.segments_touched = false;
                if self.segments.completed().is_empty()
                    && self.segments.next_segment_id() <= 1
                    && self.max_size > 0
                {
                    return None;
                }
                let recorded_at = self.clock.timestamp().to_string();
                let cap_result = cap::enforce_cap_on_segments(
                    &self.folder,
                    &mut self.segments,
                    ancillary_bytes,
                    self.max_size,
                    &recorded_at,
                );
                let outcome = cap_result.outcome;
                if !outcome.updated_segments.is_empty() || !outcome.removed_segment_ids.is_empty() {
                    self.cap_mutated = true;
                }
                if !outcome.gaps.is_empty() {
                    self.gap_state.lock().extend(outcome.gaps);
                }
                if let Some(error) = cap_result.error {
                    tracing::warn!(%error, "Run trace cap eviction failed at Run end");
                    batch.segments_failed.get_or_insert(error.kind());
                    let _ = self.stop_on_write_failure_now();
                    return Some(error);
                }
                None
            }
            Err(error) => {
                tracing::warn!(%error, "the Run trace Timeline segment cannot be flushed at Run end");
                batch.segments_failed.get_or_insert(error.kind());
                batch.segments_touched = false;
                self.segments.discard_current();
                let _ = self.stop_on_write_failure_now();
                Some(error)
            }
        }
    }

    fn notify_segment_closed(&self, update: SegmentUpdate) {
        if let Some(on_closed) = &self.on_segment_closed {
            let _entered = self.runtime.as_ref().map(tokio::runtime::Handle::enter);
            on_closed.call(update);
        }
    }

    fn append_entry(
        &mut self,
        batch: &mut WriteBatch,
        log: Log,
        seq: Option<u64>,
        line: &[u8],
        written: Option<oneshot::Sender<io::Result<()>>>,
    ) {
        if self.stop_gate.is_stopped() || self.max_size == 0 {
            if let Some(written) = written {
                let _ = written.send(Ok(()));
            }
            return;
        }
        let at = log.at();
        if batch.failed[at].is_some() {
            if let Some(written) = written {
                batch.waiting.push((at, written));
            }
            return;
        }
        if batch.any_failed() {
            if let Some(written) = written {
                let _ = written.send(Ok(()));
            }
            return;
        }
        batch.touched[at] = true;
        match self.append(log, line) {
            Ok(()) => {
                batch.pending_lines[at] = batch.pending_lines[at].saturating_add(1);
                if let Some(s) = seq {
                    batch.pending_request_seq = batch.pending_request_seq.max(s);
                }
                self.ancillary_bytes
                    .add(u64::try_from(line.len()).unwrap_or(u64::MAX));
            }
            Err(error) => {
                tracing::warn!(%error, file = log.file(), "the Run trace cannot be written");
                batch.failed[at].get_or_insert(error.kind());
            }
        }
        if let Some(written) = written {
            batch.waiting.push((at, written));
        }
    }

    fn stop_entry(
        &mut self,
        batch: &mut WriteBatch,
        folder: &Path,
        stopped_at: String,
    ) -> (TraceStopped, Option<TraceGap>) {
        self.flush_touched(
            batch.touched,
            &mut batch.pending_lines,
            &mut batch.failed,
            &mut batch.pending_request_seq,
        );
        batch.touched = [false; Log::COUNT];
        if batch.segments_touched
            && batch.segments_failed.is_none()
            && let Err(error) = self.segments.flush()
        {
            tracing::warn!(%error, "the Run trace Timeline segment cannot be flushed");
            batch.segments_failed.get_or_insert(error.kind());
        }
        batch.segments_touched = false;
        self.discard_failed(&batch.failed);
        if batch.segments_failed.is_some() {
            self.segments.discard_current();
        }
        match self.stop_gate.state_snapshot() {
            DiagnosticState::Stopped(existing) => {
                let stop_gap = stop_gap_reason(&existing.reason)
                    .and_then(|reason| self.gap_state.lock().find_by_reason(&reason));
                (existing, stop_gap)
            }
            DiagnosticState::Active | DiagnosticState::StoppingForStorage { .. } => {
                if batch.any_failed() {
                    self.stop_on_write_failure(stopped_at)
                } else {
                    self.stop_now(folder, "storage_critical", stopped_at)
                }
            }
        }
    }

    fn stop_on_write_failure(&mut self, stopped_at: String) -> (TraceStopped, Option<TraceGap>) {
        let trace_folder = self.folder.join("trace");
        let (info, stop_gap, won) = self.stop_now_inner(&trace_folder, "write_failed", stopped_at);
        if won {
            self.notify_stopped(info.clone(), stop_gap.clone());
        }
        (info, stop_gap)
    }

    fn warc_mut(&mut self) -> io::Result<&mut warc::WarcOutput> {
        self.warc
            .as_mut()
            .ok_or_else(|| io::Error::other("WARC output is not configured for this Run"))
    }

    fn discard_failed(&mut self, failed: &[Option<io::ErrorKind>; Log::COUNT]) {
        for (at, kind) in failed.iter().enumerate() {
            if kind.is_some()
                && let Some(file) = self.held[at].take()
            {
                // Closed with what its buffer holds unwritten, so a line
                // reported failed is never written later.
                drop(file.into_parts());
            }
        }
    }

    fn notify_stopped(&self, info: TraceStopped, stop_gap: Option<TraceGap>) {
        if let Some(on_stopped) = &self.on_stopped {
            let _entered = self.runtime.as_ref().map(tokio::runtime::Handle::enter);
            on_stopped.call(info, stop_gap);
        }
    }

    fn flush_touched(
        &mut self,
        touched: [bool; Log::COUNT],
        pending_lines: &mut [u64; Log::COUNT],
        failed: &mut [Option<io::ErrorKind>; Log::COUNT],
        pending_request_seq: &mut u64,
    ) {
        for log in Log::ALL {
            let at = log.at();
            if !touched[at] {
                continue;
            }
            if failed[at].is_none()
                && let Some(file) = &mut self.held[at]
                && let Err(error) = file.flush()
            {
                tracing::warn!(%error, file = log.file(), "the Run trace cannot be written");
                failed[at].get_or_insert(error.kind());
            }
            if failed[at].is_none() {
                self.lines[at] = self.lines[at].saturating_add(pending_lines[at]);
                if matches!(log, Log::Requests) {
                    self.last_flushed_request_seq =
                        self.last_flushed_request_seq.max(*pending_request_seq);
                }
            }
            pending_lines[at] = 0;
            if matches!(log, Log::Requests) {
                *pending_request_seq = 0;
            }
        }
    }

    fn stop_now(
        &mut self,
        folder: &Path,
        reason: &str,
        stopped_at: String,
    ) -> (TraceStopped, Option<TraceGap>) {
        let (info, stop_gap, _) = self.stop_now_inner(folder, reason, stopped_at);
        (info, stop_gap)
    }

    /// Marks diagnostic tracing stopped, appends a final stop-mark line to each
    /// still-open healthy diagnostic log file, writes `trace/stopped.json`,
    /// closes all diagnostic file handles, and atomically finalizes
    /// [`StopGate`] so no later diagnostic entry is written (ADRs 0031, 0122).
    /// Essential WARC output is unaffected.
    fn stop_now_inner(
        &mut self,
        folder: &Path,
        reason: &str,
        stopped_at: String,
    ) -> (TraceStopped, Option<TraceGap>, bool) {
        if let DiagnosticState::Stopped(existing) = self.stop_gate.state_snapshot() {
            let stop_gap = stop_gap_reason(&existing.reason)
                .and_then(|r| self.gap_state.lock().find_by_reason(&r));
            return (existing, stop_gap, false);
        }
        self.segments.ensure_initialized(&self.folder);
        let mut files = BTreeMap::new();
        for log in Log::ALL {
            let at = log.at();
            if self.lines[at] > 0 {
                files.insert(log.file().to_owned(), self.lines[at]);
            }
        }
        if let Some((name, count)) = self.segments.stop_and_close() {
            files.insert(name, count);
        }
        let stop_gap = if let Some(gap_reason) = stop_gap_reason(reason) {
            let mut gap_state = self.gap_state.lock();
            let at = self
                .segments
                .last_seq()
                .max(self.last_flushed_request_seq)
                .max(gap_state.max_non_stop_to_seq())
                .saturating_add(1);
            Some(gap_state.record_stop_gap(at, gap_reason, stopped_at.clone()))
        } else {
            None
        };
        let info = TraceStopped {
            mark: "no_trace".to_owned(),
            reason: reason.to_owned(),
            folder: folder.display().to_string(),
            stopped_at,
            files,
        };
        let marker_line = serde_json::json!({
            "event": "run_trace.stopped",
            "mark": &info.mark,
            "reason": &info.reason,
            "folder": &info.folder,
            "stopped_at": &info.stopped_at,
        });
        if let Ok(mut bytes) = serde_json::to_vec(&marker_line) {
            bytes.push(b'\n');
            for log in Log::ALL {
                let at = log.at();
                if let Some(mut file) = self.held[at].take() {
                    let _ = file.write_all(&bytes);
                    let _ = file.flush();
                }
            }
        } else {
            for slot in &mut self.held {
                *slot = None;
            }
        }
        write_stopped_marker(&self.folder, &info);
        let (final_info, won) = self.stop_gate.complete_stop(info);
        let final_gap = stop_gap_reason(&final_info.reason)
            .and_then(|r| self.gap_state.lock().find_by_reason(&r))
            .or(stop_gap);
        (final_info, final_gap, won)
    }

    /// Appends `line` to `log`'s buffer, opening its file and creating the
    /// trace's folder first when no entry has: the Run's work, once each,
    /// counted on `E5.run_file_opens`.
    fn append(&mut self, log: Log, line: &[u8]) -> io::Result<()> {
        let at = log.at();
        if let Some(file) = &mut self.held[at] {
            return file.write_all(line);
        }
        let path = self.folder.join(log.file());
        if !self.made {
            if let Some(folder) = path.parent() {
                self.work
                    .create_dir_all(opening(&mut self.folder_tried), folder)?;
            }
            self.made = true;
        }
        let file = self.work.open_file(
            opening(&mut self.file_tried[at]),
            OpenOptions::new().create(true).append(true),
            &path,
        )?;
        self.held[at]
            .insert(BufWriter::with_capacity(BUFFER, file))
            .write_all(line)
    }

    fn flush(&mut self, log: Log) -> io::Result<()> {
        if let Some(file) = &mut self.held[log.at()] {
            file.flush()?;
        }
        Ok(())
    }
}

/// The row an open or a folder's creation counts on: its first try is the
/// Run's, on `E5.run_file_opens`, and any later attempt (which diagnostic
/// stop-on-failure prevents for normal trace logs) counts on `E5.file_opens`.
fn opening(tried: &mut bool) -> Row {
    if std::mem::replace(tried, true) {
        Row::RunTraceFileOpens
    } else {
        Row::RunTraceRunFileOpens
    }
}

/// Writes `trace/stopped.json` atomically inside `run_folder` (best effort:
/// if the filesystem is already out of bytes, the failure is logged without
/// stopping the Run).
fn write_stopped_marker(run_folder: &Path, info: &TraceStopped) {
    let path = run_folder.join(RUN_TRACE_STOPPED);
    if let Some(parent) = path.parent()
        && let Err(error) = durable::create_folder(parent)
    {
        tracing::warn!(%error, path = %path.display(), "the Run trace stop mark folder could not be created");
        return;
    }
    let Ok(bytes) = serde_json::to_vec_pretty(info) else {
        return;
    };
    if let Err(error) = durable::replace(&path, &bytes) {
        tracing::warn!(%error, path = %path.display(), "the Run trace stop mark could not be written");
    }
}

#[cfg(test)]
mod tests;
