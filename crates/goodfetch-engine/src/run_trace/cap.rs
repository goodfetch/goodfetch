//! Size-cap eviction, oversized-entry bounding, and unretained-trace pruning
//! for Run traces (ADRs 0031, 0122 and 0140's E5).
//!
//! Cap eviction runs strictly at segment boundaries (rollover) and Run end,
//! never per entry: oldest video/frames are evicted first while preserving DOM
//! snapshots and the network log; if non-video diagnostic data alone still
//! exceeds `trace.max_size`, oldest `trace-copies/` and oldest diagnostic
//! segments are evicted so the most recent segments survive, and every missing
//! range is recorded as a [`TraceGap`]. Required evidence (`AuditLog`,
//! `run.sqlite`, `trace/plan.json`, WARC) is never counted against or evicted
//! by the diagnostic cap.

use std::fs::{self, File};
use std::io::{self, BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use goodfetch_protocol::home::{RUN_TRACE_PLAN, RUN_TRACE_STOPPED};
use goodfetch_protocol::run_trace::{TimelineKind, TraceGap, TraceGapReason};

use super::segments::{
    SEGMENT_MAX_BYTES, SegmentMeta, SegmentWriter, TimelineRecord, parse_segment_id,
};
use crate::durable;

/// Minimum segment rollover size when `trace.max_size` is configured small
/// (e.g. tight caps or Continuous crawls), keeping rollover periodic without
/// turning every entry into its own file.
const MIN_SEGMENT_BYTES: u64 = 4 * 1024;

/// Maximum UTF-8 bytes kept in a truncated oversized `TimelineRecord.message`.
const MAX_TRUNCATED_MESSAGE_BYTES: usize = 256;

/// Effective per-segment rollover threshold derived once at Run open from
/// `trace.max_size` (ADR 0140). At the default 1 GiB cap this returns the
/// exact 16 MiB [`SEGMENT_MAX_BYTES`].
#[must_use]
pub fn effective_segment_max_bytes(max_size: u64) -> u64 {
    if max_size == 0 {
        return 0;
    }
    if max_size >= SEGMENT_MAX_BYTES.saturating_mul(4) {
        return SEGMENT_MAX_BYTES;
    }
    if max_size >= MIN_SEGMENT_BYTES {
        return (max_size / 4).clamp(MIN_SEGMENT_BYTES, SEGMENT_MAX_BYTES);
    }
    (max_size / 2).max(256).min(max_size)
}

/// Effective maximum serialized JSONL bytes allowed for a single Timeline
/// record before oversized bounding trims or drops it.
#[must_use]
pub fn effective_entry_max_bytes(max_size: u64) -> u64 {
    max_size.min(SEGMENT_MAX_BYTES)
}

/// Result of bounding one masked [`TimelineRecord`] against
/// [`effective_entry_max_bytes`].
#[derive(Debug)]
pub(super) enum BoundedRecord {
    /// Serialized line fits within the per-entry bound unchanged.
    Fit { line: Vec<u8>, has_frames: bool },
    /// Oversized payload(s) were stripped/truncated so the step metadata fits,
    /// with a [`TraceGap`] labelling what was omitted.
    Trimmed {
        line: Vec<u8>,
        has_frames: bool,
        gap: TraceGap,
    },
    /// Even stripped step metadata exceeded the cap, so the entry was omitted
    /// and replaced solely by its [`TraceGap`].
    Dropped { gap: TraceGap },
}

fn encode_jsonl(record: &TimelineRecord) -> io::Result<Vec<u8>> {
    let mut line = serde_json::to_vec(record).map_err(io::Error::other)?;
    line.push(b'\n');
    Ok(line)
}

fn record_has_frames(record: &TimelineRecord) -> bool {
    record.kind == TimelineKind::Frame || record.frame.is_some()
}

fn truncate_utf8_message(message: &str, max_bytes: usize) -> String {
    if message.len() <= max_bytes {
        return message.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !message.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = message[..end].to_owned();
    out.push_str("...[truncated]");
    out
}

/// Encodes `record` (already masked) and bounds it to `max_entry_bytes`.
/// Normal-sized entries perform only one length comparison.
///
/// # Errors
///
/// Returns an I/O error if JSON serialization fails.
pub(super) fn bound_timeline_record(
    record: &mut TimelineRecord,
    max_entry_bytes: u64,
    recorded_at: &str,
) -> io::Result<BoundedRecord> {
    let original = encode_jsonl(record)?;
    let original_bytes = u64::try_from(original.len()).unwrap_or(u64::MAX);
    if original_bytes <= max_entry_bytes {
        return Ok(BoundedRecord::Fit {
            line: original,
            has_frames: record_has_frames(record),
        });
    }

    let make_gap = |kept_bytes: u64| TraceGap {
        from_seq: record.seq,
        to_seq: record.seq,
        reason: TraceGapReason::OversizedEntry,
        dropped_entries: Some(1),
        evicted_bytes: Some(original_bytes.saturating_sub(kept_bytes)),
        recorded_at: (!recorded_at.is_empty()).then(|| recorded_at.to_owned()),
    };

    if max_entry_bytes == 0 {
        return Ok(BoundedRecord::Dropped { gap: make_gap(0) });
    }

    // Pure `Frame` records have no meaningful payload once their visual frame
    // is stripped: drop cleanly rather than emitting a hollow `Frame` step.
    if record.kind == TimelineKind::Frame {
        return Ok(BoundedRecord::Dropped { gap: make_gap(0) });
    }

    // 1. Strip visual frame first (preserves DOM snapshot & step metadata).
    if record.frame.take().is_some() {
        let line = encode_jsonl(record)?;
        let len = u64::try_from(line.len()).unwrap_or(u64::MAX);
        if len <= max_entry_bytes {
            return Ok(BoundedRecord::Trimmed {
                line,
                has_frames: record_has_frames(record),
                gap: make_gap(len),
            });
        }
    }

    // 2. Strip oversized DOM snapshot next while keeping step identity/outcome.
    if record.dom_snapshot.take().is_some() {
        let line = encode_jsonl(record)?;
        let len = u64::try_from(line.len()).unwrap_or(u64::MAX);
        if len <= max_entry_bytes {
            return Ok(BoundedRecord::Trimmed {
                line,
                has_frames: record_has_frames(record),
                gap: make_gap(len),
            });
        }
    }

    // 3. Truncate oversized message text.
    if let Some(msg) = record.message.as_mut()
        && msg.len() > MAX_TRUNCATED_MESSAGE_BYTES
    {
        *msg = truncate_utf8_message(msg, MAX_TRUNCATED_MESSAGE_BYTES);
        let line = encode_jsonl(record)?;
        let len = u64::try_from(line.len()).unwrap_or(u64::MAX);
        if len <= max_entry_bytes {
            return Ok(BoundedRecord::Trimmed {
                line,
                has_frames: record_has_frames(record),
                gap: make_gap(len),
            });
        }
    }

    // 4. Strip verbose network headers.
    if let Some(net) = record.network.as_mut()
        && (!net.request_headers.is_empty() || !net.response_headers.is_empty())
    {
        net.request_headers.clear();
        net.response_headers.clear();
        let line = encode_jsonl(record)?;
        let len = u64::try_from(line.len()).unwrap_or(u64::MAX);
        if len <= max_entry_bytes {
            return Ok(BoundedRecord::Trimmed {
                line,
                has_frames: record_has_frames(record),
                gap: make_gap(len),
            });
        }
    }

    Ok(BoundedRecord::Dropped { gap: make_gap(0) })
}

/// Summary of mutations performed by [`enforce_cap_on_segments`] so
/// SQLite `trace_segments` and `trace_gaps` stay in lockstep with disk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CapOutcome {
    /// Segments rewritten in place (e.g. frames stripped or newest trimmed).
    pub updated_segments: Vec<SegmentMeta>,
    /// Segment IDs deleted from disk.
    pub removed_segment_ids: Vec<u64>,
    /// Newly recorded [`TraceGap`] ranges describing evicted data.
    pub gaps: Vec<TraceGap>,
}

/// Result of one cap-enforcement pass: always preserves partial [`CapOutcome`]
/// mutations already committed to disk even when a later file encounters an
/// I/O error (e.g. `ENOSPC`).
pub(super) struct CapRunResult {
    pub(super) outcome: CapOutcome,
    pub(super) error: Option<io::Error>,
}

struct CapContext<'a> {
    run_folder: &'a Path,
    max_size: u64,
    recorded_at: &'a str,
}

fn strip_closed_frames_from(
    ctx: &CapContext<'_>,
    closed: &mut Vec<SegmentMeta>,
    start_idx: usize,
    total: &mut u64,
    outcome: &mut CapOutcome,
    record_unchanged: bool,
) -> io::Result<()> {
    let mut idx = start_idx;
    while idx < closed.len() && *total > ctx.max_size {
        if !closed[idx].has_frames {
            idx += 1;
            continue;
        }
        let seg = &closed[idx];
        let seg_path = ctx.run_folder.join(&seg.filename);
        match strip_frames_from_segment(&seg_path, seg, ctx.recorded_at)? {
            StripResult::Unchanged => {
                closed[idx].has_frames = false;
                if record_unchanged {
                    outcome.updated_segments.push(closed[idx].clone());
                }
                idx += 1;
            }
            StripResult::Removed { removed_bytes, gap } => {
                let removed = closed.remove(idx);
                *total = total.saturating_sub(removed_bytes);
                outcome.removed_segment_ids.push(removed.segment_id);
                if let Some(gap) = gap {
                    outcome.gaps.push(gap);
                }
            }
            StripResult::Rewritten {
                updated,
                reclaimed_bytes,
                gap,
            } => {
                *total = total.saturating_sub(reclaimed_bytes);
                closed[idx] = updated.clone();
                outcome.updated_segments.push(updated);
                if let Some(gap) = gap {
                    outcome.gaps.push(gap);
                }
                idx += 1;
            }
        }
    }
    Ok(())
}

fn evict_non_video_segments(
    ctx: &CapContext<'_>,
    closed: &mut Vec<SegmentMeta>,
    active_bytes: u64,
    ancillary_bytes: u64,
    total: &mut u64,
    outcome: &mut CapOutcome,
) -> io::Result<()> {
    while *total > ctx.max_size && !closed.is_empty() {
        if closed.len() == 1 && active_bytes == 0 {
            let budget = ctx.max_size.saturating_sub(ancillary_bytes);
            if budget > 0 {
                let seg = &closed[0];
                let seg_path = ctx.run_folder.join(&seg.filename);
                match trim_oldest_entries(&seg_path, seg, budget, ctx.recorded_at)? {
                    TrimResult::Rewritten { updated, gap } => {
                        closed[0] = updated.clone();
                        outcome.updated_segments.push(updated);
                        if let Some(gap) = gap {
                            outcome.gaps.push(gap);
                        }
                        break;
                    }
                    TrimResult::DropAll => {}
                }
            }
        }
        let seg_path = ctx.run_folder.join(&closed[0].filename);
        remove_if_exists(&seg_path)?;
        let oldest = closed.remove(0);
        *total = total.saturating_sub(oldest.bytes);
        outcome.removed_segment_ids.push(oldest.segment_id);
        outcome.gaps.push(TraceGap {
            from_seq: oldest.first_seq,
            to_seq: oldest.last_seq,
            reason: TraceGapReason::SegmentsEvicted,
            dropped_entries: Some(oldest.entry_count),
            evicted_bytes: Some(oldest.bytes),
            recorded_at: (!ctx.recorded_at.is_empty()).then(|| ctx.recorded_at.to_owned()),
        });
    }
    Ok(())
}

/// Collects unindexed regular `trace/segment-*.jsonl` files with non-zero byte
/// length and `entry_count == 0` (such as crash-truncated partial lines),
/// excluding all `segments.completed()` IDs (including
/// `merge_unreadable_indexed_segments` entries) and the active segment ID.
#[expect(
    clippy::disallowed_methods,
    reason = "runs on the RunTrace blocking actor thread during cap enforcement"
)]
fn collect_unindexed_empty_segments(
    run_folder: &Path,
    segments: &SegmentWriter,
) -> Vec<(u64, PathBuf, u64)> {
    let trace_dir = run_folder.join("trace");
    let Ok(entries) = fs::read_dir(&trace_dir) else {
        return Vec::new();
    };
    let active_id = segments.active_segment_id();
    let mut unindexed = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(id) = parse_segment_id(name_str) else {
            continue;
        };
        if active_id == Some(id) || segments.completed().iter().any(|seg| seg.segment_id == id) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() || meta.len() == 0 {
            continue;
        }
        if super::segments::segment_has_zero_entries(&path) {
            unindexed.push((id, path, meta.len()));
        }
    }
    unindexed.sort_by_key(|(id, _, _)| *id);
    unindexed
}

fn reclaim_unindexed_empty_segments(
    unindexed_empty: Vec<(u64, PathBuf, u64)>,
    max_size: u64,
    total: &mut u64,
) -> io::Result<()> {
    for (_, path, bytes) in unindexed_empty {
        if *total <= max_size {
            break;
        }
        remove_if_exists(&path)?;
        *total = total.saturating_sub(bytes);
    }
    Ok(())
}

/// Enforces `max_size` across all diagnostic representations in `run_folder`
/// (closed `segment-*.jsonl`, active segment bytes, ancillary diagnostic logs
/// excluding `trace/plan.json` and `trace/stopped.json`, and `trace-copies/`).
///
/// Always evicts video/frames FIRST (including active-segment frames when
/// rollover alone would otherwise evict non-video segments), and always
/// preserves partial [`CapOutcome`] mutations committed to disk before any
/// I/O error. Called strictly at segment close or Run end, never per entry
/// (ADR 0140's E5).
pub(super) fn enforce_cap_on_segments(
    run_folder: &Path,
    segments: &mut SegmentWriter,
    ancillary_bytes: u64,
    max_size: u64,
    recorded_at: &str,
) -> CapRunResult {
    let ctx = CapContext {
        run_folder,
        max_size,
        recorded_at,
    };
    let mut outcome = CapOutcome::default();
    let closed_bytes: u64 = segments.completed().iter().map(|s| s.bytes).sum();
    let mut active_bytes = segments.active_bytes();
    let copies_bytes = trace_copies_total_bytes(run_folder);
    let unindexed_empty = collect_unindexed_empty_segments(run_folder, segments);
    let mut unindexed_empty_bytes = 0_u64;
    for &(id, _, bytes) in &unindexed_empty {
        segments.observe_disk_segment_id(id);
        unindexed_empty_bytes = unindexed_empty_bytes.saturating_add(bytes);
    }
    let mut total = closed_bytes
        .saturating_add(active_bytes)
        .saturating_add(ancillary_bytes)
        .saturating_add(copies_bytes)
        .saturating_add(unindexed_empty_bytes);

    let finish = |outcome: CapOutcome, error: Option<io::Error>| CapRunResult { outcome, error };
    if total <= max_size {
        return finish(outcome, None);
    }

    // Phase 0: Reclaim unindexed `entry_count == 0` crash-truncated regular
    // `segment-*.jsonl` files before stripping valid frames or evicting valid
    // segments (`next_segment_id` was already observed above for monotonicity).
    if let Err(error) = reclaim_unindexed_empty_segments(unindexed_empty, max_size, &mut total) {
        return finish(outcome, Some(error));
    }

    if total <= max_size {
        return finish(outcome, None);
    }

    // Phase 1a: Evict oldest video/frames from closed segments first.
    if let Err(error) = strip_closed_frames_from(
        &ctx,
        segments.completed_mut(),
        0,
        &mut total,
        &mut outcome,
        false,
    ) {
        return finish(outcome, Some(error));
    }

    // Phase 1b: If the active segment itself holds visual frames and total
    // still exceeds `max_size`, close it and strip its frames BEFORE evicting
    // cached copies or non-video segments so video ALWAYS goes first.
    if total > max_size && segments.active_has_frames() {
        let start_idx = segments.completed().len();
        match segments.close_active_for_end() {
            Ok(Some(_)) => {
                active_bytes = 0;
                if let Err(error) = strip_closed_frames_from(
                    &ctx,
                    segments.completed_mut(),
                    start_idx,
                    &mut total,
                    &mut outcome,
                    true,
                ) {
                    return finish(outcome, Some(error));
                }
            }
            Ok(None) => active_bytes = 0,
            Err(error) => return finish(outcome, Some(error)),
        }
    }

    if total <= max_size {
        return finish(outcome, None);
    }

    // Phase 2a: Reclaim stale cached `trace-copies/` ZIPs oldest-first.
    if copies_bytes > 0 {
        match evict_trace_copies(run_folder, total.saturating_sub(max_size), None) {
            Ok(reclaimed) => total = total.saturating_sub(reclaimed),
            Err(error) => return finish(outcome, Some(error)),
        }
    }

    if total <= max_size {
        return finish(outcome, None);
    }

    // Phase 2b: Evict oldest non-video closed segments so the newest survive.
    let err = evict_non_video_segments(
        &ctx,
        segments.completed_mut(),
        active_bytes,
        ancillary_bytes,
        &mut total,
        &mut outcome,
    )
    .err();
    finish(outcome, err)
}

enum StripResult {
    Unchanged,
    Removed {
        removed_bytes: u64,
        gap: Option<TraceGap>,
    },
    Rewritten {
        updated: SegmentMeta,
        reclaimed_bytes: u64,
        gap: Option<TraceGap>,
    },
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs on the RunTrace blocking actor thread during cap eviction"
)]
fn strip_frames_from_segment(
    path: &Path,
    seg: &SegmentMeta,
    recorded_at: &str,
) -> io::Result<StripResult> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(StripResult::Removed {
                removed_bytes: seg.bytes,
                gap: None,
            });
        }
        Err(error) => return Err(error),
    };
    let reader = BufReader::new(file);
    let mut kept_lines: Vec<Vec<u8>> = Vec::new();
    let mut first_kept_seq: Option<u64> = None;
    let mut last_kept_seq: u64 = 0;
    let mut dropped_frames: u64 = 0;
    let mut first_frame_seq: Option<u64> = None;
    let mut last_frame_seq: u64 = 0;

    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(mut record) = serde_json::from_str::<TimelineRecord>(&line) else {
            let mut raw = line.into_bytes();
            raw.push(b'\n');
            kept_lines.push(raw);
            continue;
        };
        if record.kind == TimelineKind::Frame {
            dropped_frames = dropped_frames.saturating_add(1);
            first_frame_seq.get_or_insert(record.seq);
            last_frame_seq = last_frame_seq.max(record.seq);
            continue;
        }
        if record.frame.take().is_some() {
            dropped_frames = dropped_frames.saturating_add(1);
            first_frame_seq.get_or_insert(record.seq);
            last_frame_seq = last_frame_seq.max(record.seq);
            let encoded = encode_jsonl(&record)?;
            first_kept_seq.get_or_insert(record.seq);
            last_kept_seq = last_kept_seq.max(record.seq);
            kept_lines.push(encoded);
        } else {
            first_kept_seq.get_or_insert(record.seq);
            last_kept_seq = last_kept_seq.max(record.seq);
            let mut raw = line.into_bytes();
            raw.push(b'\n');
            kept_lines.push(raw);
        }
    }

    if dropped_frames == 0 {
        return Ok(StripResult::Unchanged);
    }

    let make_gap = |evicted_bytes: u64| {
        first_frame_seq.map(|from_seq| TraceGap {
            from_seq,
            to_seq: last_frame_seq,
            reason: TraceGapReason::FramesEvicted,
            dropped_entries: Some(dropped_frames),
            evicted_bytes: Some(evicted_bytes),
            recorded_at: (!recorded_at.is_empty()).then(|| recorded_at.to_owned()),
        })
    };

    if kept_lines.is_empty() {
        remove_if_exists(path)?;
        return Ok(StripResult::Removed {
            removed_bytes: seg.bytes,
            gap: make_gap(seg.bytes),
        });
    }

    let new_bytes = write_lines_atomically(path, &kept_lines)?;
    let reclaimed = seg.bytes.saturating_sub(new_bytes);
    let updated = SegmentMeta {
        segment_id: seg.segment_id,
        filename: seg.filename.clone(),
        first_seq: first_kept_seq.unwrap_or(seg.first_seq),
        last_seq: last_kept_seq.max(first_kept_seq.unwrap_or(seg.last_seq)),
        entry_count: u64::try_from(kept_lines.len()).unwrap_or(u64::MAX),
        bytes: new_bytes,
        closed: seg.closed,
        has_frames: false,
    };
    Ok(StripResult::Rewritten {
        updated,
        reclaimed_bytes: reclaimed,
        gap: make_gap(reclaimed),
    })
}

enum TrimResult {
    Rewritten {
        updated: SegmentMeta,
        gap: Option<TraceGap>,
    },
    DropAll,
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs on the RunTrace blocking actor thread during cap eviction"
)]
fn trim_oldest_entries(
    path: &Path,
    seg: &SegmentMeta,
    budget: u64,
    recorded_at: &str,
) -> io::Result<TrimResult> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(TrimResult::DropAll),
        Err(error) => return Err(error),
    };
    let reader = BufReader::new(file);
    let mut entries: Vec<(u64, Vec<u8>)> = Vec::new();
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let seq = serde_json::from_str::<TimelineRecord>(&line).map_or(0, |r| r.seq);
        let mut bytes = line.into_bytes();
        bytes.push(b'\n');
        entries.push((seq, bytes));
    }
    let mut kept_bytes: u64 = 0;
    let mut keep_from = entries.len();
    for idx in (0..entries.len()).rev() {
        let len = u64::try_from(entries[idx].1.len()).unwrap_or(u64::MAX);
        if kept_bytes.saturating_add(len) > budget {
            break;
        }
        kept_bytes = kept_bytes.saturating_add(len);
        keep_from = idx;
    }
    if keep_from >= entries.len() {
        return Ok(TrimResult::DropAll);
    }
    let dropped = &entries[..keep_from];
    let kept = &entries[keep_from..];
    let kept_lines: Vec<Vec<u8>> = kept.iter().map(|(_, b)| b.clone()).collect();
    let new_bytes = write_lines_atomically(path, &kept_lines)?;
    let reclaimed = seg.bytes.saturating_sub(new_bytes);
    let gap = if dropped.is_empty() {
        None
    } else {
        let from_seq = dropped
            .iter()
            .map(|(s, _)| *s)
            .filter(|&s| s > 0)
            .min()
            .unwrap_or(seg.first_seq);
        let to_seq = dropped
            .iter()
            .map(|(s, _)| *s)
            .filter(|&s| s > 0)
            .max()
            .unwrap_or(from_seq);
        Some(TraceGap {
            from_seq,
            to_seq,
            reason: TraceGapReason::SegmentsEvicted,
            dropped_entries: Some(u64::try_from(dropped.len()).unwrap_or(u64::MAX)),
            evicted_bytes: Some(reclaimed),
            recorded_at: (!recorded_at.is_empty()).then(|| recorded_at.to_owned()),
        })
    };
    let first_seq = kept
        .iter()
        .map(|(s, _)| *s)
        .filter(|&s| s > 0)
        .min()
        .unwrap_or(seg.first_seq);
    let last_seq = kept
        .iter()
        .map(|(s, _)| *s)
        .filter(|&s| s > 0)
        .max()
        .unwrap_or(seg.last_seq);
    let updated = SegmentMeta {
        segment_id: seg.segment_id,
        filename: seg.filename.clone(),
        first_seq,
        last_seq,
        entry_count: u64::try_from(kept.len()).unwrap_or(u64::MAX),
        bytes: new_bytes,
        closed: seg.closed,
        has_frames: seg.has_frames,
    };
    Ok(TrimResult::Rewritten { updated, gap })
}

fn write_lines_atomically(path: &Path, lines: &[Vec<u8>]) -> io::Result<u64> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("segment path has no parent directory"))?;
    let mut temp = tempfile::Builder::new()
        .prefix(".segment.")
        .suffix(".partial")
        .tempfile_in(parent)?;
    let mut total = 0_u64;
    for line in lines {
        temp.as_file_mut().write_all(line)?;
        total = total.saturating_add(u64::try_from(line.len()).unwrap_or(u64::MAX));
    }
    temp.as_file().sync_all()?;
    durable::persist(temp, path)?;
    Ok(total)
}

#[expect(clippy::disallowed_methods, reason = "runs on blocking actor thread")]
fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs on blocking actor or task-owner thread"
)]
fn trace_copies_total_bytes(run_folder: &Path) -> u64 {
    let copies_dir = run_folder.join("trace-copies");
    if !copies_dir.exists() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(&copies_dir) else {
        return 0;
    };
    let mut total = 0_u64;
    for entry in entries.flatten() {
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// Evicts oldest cached ZIP copies under `<run_folder>/trace-copies/` until
/// `bytes_to_reclaim` have been freed, sparing `keep_digest` when given.
#[expect(
    clippy::disallowed_methods,
    reason = "runs on blocking actor or task-owner thread"
)]
fn evict_trace_copies(
    run_folder: &Path,
    bytes_to_reclaim: u64,
    keep_digest: Option<&str>,
) -> io::Result<u64> {
    if bytes_to_reclaim == 0 {
        return Ok(0);
    }
    let copies_dir = run_folder.join("trace-copies");
    let entries = match fs::read_dir(&copies_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut files: Vec<(SystemTime, String, PathBuf, u64)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || keep_digest.is_some_and(|keep| keep == name) {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            files.push((modified, name, entry.path(), meta.len()));
        }
    }
    files.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    let mut reclaimed = 0_u64;
    for (_, _, path, size) in files {
        if reclaimed >= bytes_to_reclaim {
            break;
        }
        remove_if_exists(&path)?;
        reclaimed = reclaimed.saturating_add(size);
    }
    Ok(reclaimed)
}

/// Keeps `<run_folder>/trace-copies/` bounded under `max_size` alongside
/// `<run_folder>/trace/` diagnostic files (excluding required `trace/plan.json`
/// and `trace/stopped.json`), sparing `keep_digest` (the copy just created).
///
/// # Errors
///
/// Returns an I/O error if listing or removing old copies fails unexpectedly.
pub fn prune_trace_copies_to_cap(
    run_folder: &Path,
    max_size: u64,
    keep_digest: Option<&str>,
) -> io::Result<()> {
    let diagnostic_bytes = total_diagnostic_trace_bytes(run_folder);
    let copies_bytes = trace_copies_total_bytes(run_folder);
    let total = diagnostic_bytes.saturating_add(copies_bytes);
    if total > max_size {
        let _ = evict_trace_copies(run_folder, total.saturating_sub(max_size), keep_digest)?;
    }
    Ok(())
}

/// Computes total bytes of ancillary diagnostic files inside
/// `<run_folder>/trace/` (excluding `segment-*.jsonl`, required Plan-only
/// evidence `trace/plan.json`, `trace/stopped.json`, and hidden temporary
/// files) so resumed Runs account for prior-epoch ancillary logs under
/// `trace.max_size`.
#[must_use]
pub(super) fn ancillary_trace_bytes_on_disk(run_folder: &Path) -> u64 {
    trace_diagnostic_bytes_filtered(run_folder, false)
}

/// Computes total diagnostic bytes inside `<run_folder>/trace/`, excluding
/// required Plan-only evidence (`trace/plan.json`) and the stop marker
/// (`trace/stopped.json`).
#[must_use]
pub fn total_diagnostic_trace_bytes(run_folder: &Path) -> u64 {
    trace_diagnostic_bytes_filtered(run_folder, true)
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs on blocking thread during cap enforcement, resume, or tests"
)]
fn trace_diagnostic_bytes_filtered(run_folder: &Path, include_segments: bool) -> u64 {
    let trace_dir = run_folder.join("trace");
    let Ok(entries) = fs::read_dir(&trace_dir) else {
        return 0;
    };
    let plan_name = Path::new(RUN_TRACE_PLAN)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("plan.json");
    let stopped_name = Path::new(RUN_TRACE_STOPPED)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("stopped.json");
    let mut total = 0_u64;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == plan_name || name_str == stopped_name || name_str.starts_with('.') {
            continue;
        }
        if !include_segments && parse_segment_id(&name_str).is_some() {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// Prunes diagnostic Timeline segments (`trace/segment-*.jsonl`) and cached
/// `trace-copies/` when `trace.keep: when_needed` determines at Run end that a
/// clean `verified` Run with no takeover and no Effect does not retain its
/// Timeline trace (ADR 0031, ADR 0140's E5).
///
/// Preserves required Plan-only evidence (`trace/plan.json`) and operational
/// per-Run logs (Provenance, raw calls, resumed settings, pauses, Plugin calls,
/// Notification failures, CDP command logs, request log).
///
/// # Errors
///
/// Returns an I/O error if deleting a segment file or `trace-copies/` fails.
#[expect(
    clippy::disallowed_methods,
    reason = "runs under the Run writer owner blocking policy after stopping the trace actor"
)]
pub fn prune_unretained_trace(run_folder: &Path) -> io::Result<()> {
    let trace_dir = run_folder.join("trace");
    match fs::read_dir(&trace_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                if let Some(name) = entry.file_name().to_str()
                    && parse_segment_id(name).is_some()
                {
                    remove_if_exists(&entry.path())?;
                }
            }
            // Remove `trace/` itself if nothing remains inside.
            if fs::read_dir(&trace_dir)?.next().is_none() {
                let _ = fs::remove_dir(&trace_dir);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    match fs::remove_dir_all(run_folder.join("trace-copies")) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}
