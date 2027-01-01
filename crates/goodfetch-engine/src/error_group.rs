//! Pure failure grouping, URL address pattern normalization, Run paging, and
//! external contributor seam (`error_group.list`, ADR 0037 / RT-16, ADR 0126,
//! #1059, #1238, #4761).
//!
//! Per ADR 0126, this module may import `trace` only within `goodfetch-engine`.
//! Foxhound's crawl request outcomes (#1238) join the exact same failure groups
//! by supplying [`FailureOccurrence`] values through [`ErrorGroupSource`].

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use goodfetch_protocol::error_group::{
    ERROR_GROUP_RUN_CAP, ErrorGroup, ErrorGroupAvailabilityReason, ErrorGroupExample,
    ErrorGroupListResult,
};
use goodfetch_protocol::run::{RunId, RunIndexRow};
use goodfetch_protocol::run_trace::{TimelineArtifact, TimelineException};
use url::Url;

#[cfg(test)]
mod tests;

/// Placeholder segment used for numeric, hexadecimal, and UUID URL path
/// segments so all three collapse into one group key (#1059).
pub const URL_SEGMENT_PLACEHOLDER: &str = "{id}";

/// Grouping key for one failure cause (#1059): Error code, canonical catalog
/// operation, canonical target (locator or crawl Label), and normalized page
/// address pattern.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ErrorGroupKey {
    /// Canonical Error code.
    pub error_code: String,
    /// Canonical catalog operation name (never a Client spelling).
    pub operation: String,
    /// Canonical target, if any.
    pub target: Option<String>,
    /// Normalized page address pattern (`scheme://host/path`).
    pub url_pattern: Option<String>,
}

/// Availability state of a single [`FailureOccurrence`]'s example.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OccurrenceExample {
    /// Authorized step with verified artifact handle(s) (`frame` and/or
    /// `dom_snapshot`).
    Available(ErrorGroupExample),
    /// Authorized step readable on `run.timeline`, but no frame or DOM
    /// snapshot was captured for it.
    NotCaptured(ErrorGroupExample),
    /// Example cannot be served; carries the explicit reason and zero hidden
    /// example payload.
    Unavailable(ErrorGroupAvailabilityReason),
}

impl OccurrenceExample {
    fn reason(&self) -> ErrorGroupAvailabilityReason {
        match self {
            Self::Available(_) => ErrorGroupAvailabilityReason::Available,
            Self::NotCaptured(_) => ErrorGroupAvailabilityReason::NotCaptured,
            Self::Unavailable(reason) => reason.clone(),
        }
    }
}

/// One normalized failure occurrence contributed by either Collie's Run trace
/// Timeline or an external [`ErrorGroupSource`] (such as Foxhound's crawl
/// request outcomes in #1238).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailureOccurrence {
    /// Grouping key for this failure.
    pub key: ErrorGroupKey,
    /// Run ID in which this failure occurred.
    pub run_id: RunId,
    /// RFC 3339 UTC timestamp of this failure.
    pub timestamp: String,
    /// Monotonic tie-breaker within the same timestamp/Run (e.g. `step_id`).
    pub order: u64,
    /// Availability state and (only when authorized and valid) example data.
    pub example: OccurrenceExample,
}

/// One Run's context handed to an external [`ErrorGroupSource`] (#1238).
#[derive(Clone, Debug)]
pub struct ErrorGroupRunContext {
    /// Run index row for the Run being scanned.
    pub row: RunIndexRow,
    /// Run folder path on disk, if present.
    pub folder: Option<std::path::PathBuf>,
    /// Whether the caller is currently authorized to receive trace artifacts.
    pub artifacts_authorized: bool,
}

/// Future returned by [`ErrorGroupSource::collect`].
pub type SourceFuture<'a> = Pin<Box<dyn Future<Output = Vec<FailureOccurrence>> + Send + 'a>>;

/// Seam through which Foxhound (#1238) or other engine extensions contribute
/// [`FailureOccurrence`] values into `error_group.list`.
pub trait ErrorGroupSource: Send + Sync {
    /// Collects failure occurrences for the given Run context.
    fn collect<'a>(&'a self, run: &'a ErrorGroupRunContext) -> SourceFuture<'a>;
}

/// Shared handle to one registered [`ErrorGroupSource`].
#[derive(Clone)]
pub struct RegisteredErrorGroupSource(Arc<dyn ErrorGroupSource>);

impl RegisteredErrorGroupSource {
    /// Wraps `source` for registration on a `Composition`.
    #[must_use]
    pub fn new(source: Arc<dyn ErrorGroupSource>) -> Self {
        Self(source)
    }

    /// Collects failure occurrences from this source for `run`.
    pub fn collect<'a>(&'a self, run: &'a ErrorGroupRunContext) -> SourceFuture<'a> {
        self.0.collect(run)
    }
}

impl fmt::Debug for RegisteredErrorGroupSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisteredErrorGroupSource").finish()
    }
}

/// Normalizes a page URL into its grouping pattern (`scheme://host/path`,
/// stripping userinfo, query, and fragment, and collapsing numeric,
/// hexadecimal, and UUID path segments into [`URL_SEGMENT_PLACEHOLDER`]).
#[must_use]
pub fn normalize_url_pattern(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    let scheme = parsed.scheme();
    if scheme == "data" {
        return Some("data:".to_owned());
    }
    if let Some(host) = parsed.host_str() {
        let path = normalize_path(parsed.path());
        return match parsed.port() {
            Some(port) => Some(format!("{scheme}://{host}:{port}{path}")),
            None => Some(format!("{scheme}://{host}{path}")),
        };
    }
    if parsed.cannot_be_a_base() {
        return Some(format!("{scheme}:{}", parsed.path()));
    }
    let path = normalize_path(parsed.path());
    Some(format!("{scheme}://{path}"))
}

fn normalize_path(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(path.len());
    for (idx, segment) in path.split('/').enumerate() {
        if idx > 0 {
            out.push('/');
        }
        if !segment.is_empty() && is_variable_segment(segment) {
            out.push_str(URL_SEGMENT_PLACEHOLDER);
        } else {
            out.push_str(segment);
        }
    }
    out
}

fn is_variable_segment(segment: &str) -> bool {
    is_numeric(segment) || is_uuid(segment) || is_hex(segment)
}

fn is_numeric(segment: &str) -> bool {
    !segment.is_empty() && segment.bytes().all(|b| b.is_ascii_digit())
}

fn is_uuid(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    bytes.len() == 36
        && bytes[8] == b'-'
        && bytes[13] == b'-'
        && bytes[18] == b'-'
        && bytes[23] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit())
}

fn is_hex(segment: &str) -> bool {
    if let Some(rest) = segment
        .strip_prefix("0x")
        .or_else(|| segment.strip_prefix("0X"))
    {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_hexdigit());
    }
    if segment.len() < 6 || !segment.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    if segment.len() >= 8 {
        return true;
    }
    let has_digit = segment.bytes().any(|b| b.is_ascii_digit());
    let has_alpha = segment.bytes().any(|b| b.is_ascii_alphabetic());
    has_digit && has_alpha
}

/// Slices a deterministic list of Runs into one page of at most `run_cap`
/// Runs strictly after `after`, returning `(page, next_after, ended)`.
#[must_use]
pub fn page_runs<'a, T, F>(
    runs: &'a [T],
    after: Option<&str>,
    run_cap: usize,
    run_id: F,
) -> (&'a [T], Option<String>, bool)
where
    F: Fn(&T) -> &str,
{
    let cap = run_cap.max(1);
    let start = match after {
        None => 0,
        Some(cursor) => {
            let Some(pos) = runs.iter().position(|row| run_id(row) == cursor) else {
                return (&[], None, true);
            };
            pos.saturating_add(1)
        }
    };
    let remaining = runs.get(start..).unwrap_or(&[]);
    let take = remaining.len().min(cap);
    let page = &remaining[..take];
    let has_more = remaining.len() > take;
    let next_after = if has_more {
        page.last().map(|row| run_id(row).to_owned())
    } else {
        None
    };
    (page, next_after, !has_more)
}

/// Exact chronological key for RFC 3339 timestamps (handling fractional seconds
/// and timezone offsets so `"..01.500Z"` sorts after `"..01Z"`).
#[derive(Clone, Debug, PartialEq, Eq)]
enum SortTimestamp {
    Parsed { secs: i64, nanos: u32 },
    Raw(String),
}

impl SortTimestamp {
    fn parse(raw: &str) -> Self {
        match parse_rfc3339_utc(raw) {
            Some((secs, nanos)) => Self::Parsed { secs, nanos },
            None => Self::Raw(raw.to_owned()),
        }
    }
}

impl Ord for SortTimestamp {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (
                Self::Parsed {
                    secs: ls,
                    nanos: ln,
                },
                Self::Parsed {
                    secs: rs,
                    nanos: rn,
                },
            ) => ls.cmp(rs).then_with(|| ln.cmp(rn)),
            (Self::Raw(l), Self::Raw(r)) => l.cmp(r),
            (Self::Parsed { .. }, Self::Raw(_)) => Ordering::Greater,
            (Self::Raw(_), Self::Parsed { .. }) => Ordering::Less,
        }
    }
}

impl PartialOrd for SortTimestamp {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_rfc3339_utc(s: &str) -> Option<(i64, u32)> {
    let bytes = s.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: u32 = s.get(11..13)?.parse().ok()?;
    let minute: u32 = s.get(14..16)?.parse().ok()?;
    let second: u32 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut pos = 19;
    let mut nanos = 0_u32;
    if bytes.get(pos) == Some(&b'.') {
        pos += 1;
        let frac_start = pos;
        while bytes.get(pos).is_some_and(u8::is_ascii_digit) {
            pos += 1;
        }
        let frac_len = pos - frac_start;
        if frac_len == 0 {
            return None;
        }
        let mut scale = 100_000_000_u32;
        for &b in &bytes[frac_start..frac_start + frac_len.min(9)] {
            nanos += u32::from(b - b'0') * scale;
            scale /= 10;
        }
    }
    let offset_secs: i64 = match bytes.get(pos) {
        Some(b'Z' | b'z') if pos + 1 == bytes.len() => 0,
        Some(sign @ (b'+' | b'-')) if pos + 6 == bytes.len() && bytes[pos + 3] == b':' => {
            let off_h: i64 = s.get(pos + 1..pos + 3)?.parse().ok()?;
            let off_m: i64 = s.get(pos + 4..pos + 6)?.parse().ok()?;
            if off_h > 23 || off_m > 59 {
                return None;
            }
            let total = off_h * 3600 + off_m * 60;
            if *sign == b'+' { total } else { -total }
        }
        _ => return None,
    };
    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(second)
        - offset_secs;
    Some((secs, nanos))
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct OccurrenceOrder {
    ts: SortTimestamp,
    order: u64,
    run_id: String,
}

struct GroupState {
    count: u64,
    first_order: OccurrenceOrder,
    first_run: RunId,
    first_seen: String,
    last_order: OccurrenceOrder,
    last_run: RunId,
    last_seen: String,
    last_reason: ErrorGroupAvailabilityReason,
    best_available: Option<(OccurrenceOrder, ErrorGroupExample)>,
    best_navigable: Option<(OccurrenceOrder, ErrorGroupExample)>,
}

/// Accumulates [`FailureOccurrence`] values into sorted [`ErrorGroup`]s.
#[derive(Default)]
pub struct ErrorGroupAccumulator {
    groups: BTreeMap<ErrorGroupKey, GroupState>,
}

impl ErrorGroupAccumulator {
    /// Creates an empty accumulator.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds one failure occurrence to its group.
    pub fn push(&mut self, occurrence: FailureOccurrence) {
        let ord = OccurrenceOrder {
            ts: SortTimestamp::parse(&occurrence.timestamp),
            order: occurrence.order,
            run_id: occurrence.run_id.as_str().to_owned(),
        };
        let reason = occurrence.example.reason();
        let entry = self
            .groups
            .entry(occurrence.key)
            .or_insert_with(|| GroupState {
                count: 0,
                first_order: ord.clone(),
                first_run: occurrence.run_id.clone(),
                first_seen: occurrence.timestamp.clone(),
                last_order: ord.clone(),
                last_run: occurrence.run_id.clone(),
                last_seen: occurrence.timestamp.clone(),
                last_reason: reason.clone(),
                best_available: None,
                best_navigable: None,
            });
        entry.count = entry.count.saturating_add(1);
        if ord < entry.first_order {
            entry.first_order = ord.clone();
            entry.first_run = occurrence.run_id.clone();
            entry.first_seen.clone_from(&occurrence.timestamp);
        }
        if ord >= entry.last_order {
            entry.last_order = ord.clone();
            entry.last_run = occurrence.run_id;
            entry.last_seen = occurrence.timestamp;
            entry.last_reason = reason;
        }
        match occurrence.example {
            OccurrenceExample::Available(example) => {
                if entry
                    .best_available
                    .as_ref()
                    .is_none_or(|(best, _)| &ord >= best)
                {
                    entry.best_available = Some((ord, example));
                }
            }
            OccurrenceExample::NotCaptured(example) => {
                if entry
                    .best_navigable
                    .as_ref()
                    .is_none_or(|(best, _)| &ord >= best)
                {
                    entry.best_navigable = Some((ord, example));
                }
            }
            OccurrenceExample::Unavailable(_) => {}
        }
    }

    /// Finishes aggregation and returns groups sorted by descending count,
    /// descending `last_seen`, then key order.
    #[must_use]
    pub fn finish(self) -> Vec<ErrorGroup> {
        let mut items: Vec<(ErrorGroupKey, GroupState)> = self.groups.into_iter().collect();
        items.sort_by(|(lk, ls), (rk, rs)| {
            rs.count
                .cmp(&ls.count)
                .then_with(|| rs.last_order.cmp(&ls.last_order))
                .then_with(|| lk.cmp(rk))
        });
        items
            .into_iter()
            .map(|(key, state)| {
                let example = state
                    .best_available
                    .or(state.best_navigable)
                    .map(|(_, example)| example);
                ErrorGroup {
                    error_code: key.error_code,
                    operation: key.operation,
                    target: key.target,
                    url_pattern: key.url_pattern,
                    count: state.count,
                    first_run: state.first_run,
                    last_run: state.last_run,
                    first_seen: state.first_seen,
                    last_seen: state.last_seen,
                    example,
                    availability_reason: state.last_reason,
                }
            })
            .collect()
    }

    /// Convenience builder producing an [`ErrorGroupListResult`].
    #[must_use]
    pub fn into_result(
        self,
        runs_scanned: u32,
        next_after: Option<String>,
        ended: bool,
    ) -> ErrorGroupListResult {
        debug_assert!(runs_scanned <= ERROR_GROUP_RUN_CAP);
        ErrorGroupListResult {
            groups: self.finish(),
            runs_scanned,
            next_after,
            ended,
        }
    }
}

/// Helper for callers constructing an authorized [`OccurrenceExample`].
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "explicit fields prevent positional mix-ups during construction"
)]
pub fn verified_example(
    run_id: RunId,
    step_id: u64,
    timestamp: String,
    url: Option<String>,
    message: Option<String>,
    exception: Option<TimelineException>,
    frame: Option<TimelineArtifact>,
    dom_snapshot: Option<TimelineArtifact>,
) -> OccurrenceExample {
    let has_artifact = frame.is_some() || dom_snapshot.is_some();
    let example = ErrorGroupExample {
        run_id,
        step_id,
        timestamp,
        url,
        message,
        exception,
        frame,
        dom_snapshot,
    };
    if has_artifact {
        OccurrenceExample::Available(example)
    } else {
        OccurrenceExample::NotCaptured(example)
    }
}
