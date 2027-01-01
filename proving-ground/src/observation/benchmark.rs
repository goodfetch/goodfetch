//! Lock-free per-host atomic request, status, and byte counters plus a
//! streaming 256-bit rolling digest for `--benchmark-observations` mode (#4689).
//!
//! Every served host is pre-indexed once at server startup so request recording
//! takes zero mutex locks and zero heap allocations on the steady-state hot
//! path. The rolling digest accumulates per-request SHA-256 outputs via
//! wrapping addition across four `AtomicU64` lanes (`AdHash` / `LtHash`), so it is
//! lock-free, order-independent across concurrent Tokio workers, preserves
//! duplicate requests without cancellation, and stays exact past 200,000
//! requests.

mod curve;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::OnceLock;

use serde::Serialize;
use sha2::{Digest as _, Sha256};

use self::curve::CrawlCurve;
use super::{ByteCount, is_observed_loopback_target};
use crate::interface::{OBSERVATIONS_MODE_BENCHMARK_COUNTERS, OWN_TARGETS};
use crate::sync::{AtomicU64, Ordering};

/// Lowest HTTP status code tracked in the dense per-host status array.
const STATUS_MIN: u16 = 100;

/// Highest HTTP status code tracked in the dense per-host status array.
const STATUS_MAX: u16 = 599;

/// Number of dense HTTP status code slots (`100..=599`).
const STATUS_BUCKETS: usize = (STATUS_MAX - STATUS_MIN) as usize + 1;

/// Domain separator for per-request rolling digest inputs.
const DIGEST_DOMAIN: &[u8] = b"goodfetch.proving_ground.benchmark_observations.v1\0";

/// Domain separator for client-independent `200` case-visit identity-multiset
/// rolling digests (`#4776`).
const CASE_200_VISIT_DIGEST_DOMAIN: &[u8] = b"goodfetch.proving_ground.case_200_visit.v1\0";
const CASE_301_VISIT_DIGEST_DOMAIN: &[u8] = b"goodfetch.proving_ground.case_301_visit.v1\0";

/// Lock-free benchmark observation counters across every served host.
pub(super) struct BenchmarkCounters {
    inflight: AtomicU64,
    peak_inflight: AtomicU64,
    /// Immutable O(1) lookup from normalized host name to index in `hosts`.
    /// Never iterated so JSON output order comes strictly from sorted `hosts`.
    host_index: HashMap<Box<str>, usize>,
    /// Pre-allocated per-host counters in sorted host-name order, plus two
    /// loopback-only slots (`127.0.0.1` and `::1`) for URL-identity targets.
    hosts: Box<[HostCounters]>,
}

/// Lock-free counters for one served host.
struct HostCounters {
    name: Box<str>,
    task: Option<Box<str>>,
    loopback_only: bool,
    requests: AtomicU64,
    case_requests: AtomicU64,
    case_non_get_requests: AtomicU64,
    case_200_requests: AtomicU64,
    case_301_requests: AtomicU64,
    case_error_requests: AtomicU64,
    robots_requests: AtomicU64,
    robots_200_gets: AtomicU64,
    cases_before_robots: AtomicU64,
    inflight: AtomicU64,
    peak_inflight: AtomicU64,
    private_requests: AtomicU64,
    bytes_received: AtomicU64,
    bytes_sent: AtomicU64,
    /// Lazily allocated dense array of exact per-status counts (`100..=599`)
    /// so untouched hosts use zero extra memory while active hosts record
    /// every status code lock-free.
    statuses: OnceLock<Box<[AtomicU64; STATUS_BUCKETS]>>,
    /// Fallback counter for any non-standard status outside `100..=599`.
    status_other: AtomicU64,
    /// Four 64-bit modular-addition lanes forming a 256-bit commutative
    /// rolling digest across all requests recorded for this host.
    digest_lanes: [AtomicU64; 4],
    /// Four 64-bit modular-addition lanes forming a 256-bit commutative
    /// rolling digest over `(host, target, 200)` for non-`OWN_TARGETS` `200`
    /// responses, independent of client header/body byte counts (`#4776`).
    case_200_visit_digest_lanes: [AtomicU64; 4],
    /// Redirect sources are separate visits from the final documents.
    case_301_visit_digest_lanes: [AtomicU64; 4],
    /// Only the article fixture permits a bounded HTTP/browser sampling phase.
    article_revisits: Option<ArticleRevisits>,
    curve: Option<Box<CrawlCurve>>,
}

/// Keep the identities of up to three extra samples so the independent
/// witness can check their contribution to the ordinary visit digest.
/// The bitmap has a fixed cost of 12,504 bytes on one host, independent of
/// trial size. If either bound is exceeded, omit the evidence entirely.
struct ArticleRevisits {
    seen: Box<[AtomicU64]>,
    count: AtomicU64,
    pages: [AtomicU64; 3],
}

impl ArticleRevisits {
    const LIMIT: u64 = 100_000;

    fn new() -> Self {
        Self {
            seen: (0..Self::LIMIT.div_ceil(64))
                .map(|_| AtomicU64::new(0))
                .collect(),
            count: AtomicU64::new(0),
            pages: [const { AtomicU64::new(0) }; 3],
        }
    }

    fn record(&self, target: &str) {
        let Some(page) = target
            .rsplit_once('/')
            .and_then(|(_, page)| page.parse::<u64>().ok())
            .filter(|page| (1..=Self::LIMIT).contains(page))
        else {
            self.count
                .store(self.pages.len() as u64 + 1, Ordering::Relaxed);
            return;
        };
        let index = page - 1;
        let bit = 1_u64 << (index % 64);
        let word = &self.seen[(index / 64) as usize];
        if word.fetch_or(bit, Ordering::Relaxed) & bit != 0 {
            let slot = self.count.fetch_add(1, Ordering::Relaxed);
            if let Ok(index) = usize::try_from(slot)
                && let Some(entry) = self.pages.get(index)
            {
                entry.store(page, Ordering::Relaxed);
            }
        }
    }

    fn snapshot(&self) -> Option<Vec<u64>> {
        let count = usize::try_from(self.count.load(Ordering::Relaxed)).ok()?;
        let mut pages: Vec<_> = self
            .pages
            .get(..count)?
            .iter()
            .map(|p| p.load(Ordering::Relaxed))
            .collect();
        pages.sort_unstable();
        Some(pages)
    }

    fn reset(&self) {
        self.count.store(0, Ordering::Relaxed);
        for word in &self.seen {
            word.store(0, Ordering::Relaxed);
        }
    }
}

/// What `GET /observations` serves in `--benchmark-observations` mode.
///
/// Intentionally omits the `requests` array and tags `"mode":
/// "benchmark_counters"` so conformance and validation readers fail closed.
#[derive(Serialize)]
struct BenchmarkDocument<'a> {
    mode: &'static str,
    total_requests: u64,
    case_requests: u64,
    peak_inflight: u64,
    case_200_requests: u64,
    case_error_requests: u64,
    robots_requests: u64,
    private_requests: u64,
    bytes: ByteCount,
    statuses: BTreeMap<u16, u64>,
    rolling_digest: String,
    case_200_visit_digest: String,
    hosts: BTreeMap<&'a str, HostSnapshot>,
    tasks: BTreeMap<&'a str, TaskSnapshot>,
}

/// Per-host snapshot in `GET /observations` under `--benchmark-observations`.
#[derive(Serialize)]
struct HostSnapshot {
    requests: u64,
    peak_inflight: u64,
    robots_200_gets: u64,
    cases_before_robots: u64,
    case_requests: u64,
    case_non_get_requests: u64,
    case_200_requests: u64,
    case_301_requests: u64,
    case_error_requests: u64,
    robots_requests: u64,
    private_requests: u64,
    bytes: ByteCount,
    statuses: BTreeMap<u16, u64>,
    rolling_digest: String,
    case_200_visit_digest: String,
    case_301_visit_digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    article_revisits: Option<Vec<u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    first_request_unix_micros: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    steady_span_micros: Option<u64>,
}

/// Per-task aggregate snapshot in `GET /observations` under
/// `--benchmark-observations`.
#[derive(Default, Serialize)]
struct TaskSnapshot {
    requests: u64,
    bytes: ByteCount,
}

impl HostCounters {
    fn new(name: Box<str>, task: Option<Box<str>>, loopback_only: bool) -> Self {
        Self {
            article_revisits: (name.as_ref() == "article.localhost").then(ArticleRevisits::new),
            curve: (name.as_ref() == "realistic.localhost").then(Box::<CrawlCurve>::default),
            name,
            task,
            loopback_only,
            requests: AtomicU64::new(0),
            case_requests: AtomicU64::new(0),
            case_non_get_requests: AtomicU64::new(0),
            case_200_requests: AtomicU64::new(0),
            case_301_requests: AtomicU64::new(0),
            case_error_requests: AtomicU64::new(0),
            robots_requests: AtomicU64::new(0),
            robots_200_gets: AtomicU64::new(0),
            cases_before_robots: AtomicU64::new(0),
            inflight: AtomicU64::new(0),
            peak_inflight: AtomicU64::new(0),
            private_requests: AtomicU64::new(0),
            bytes_received: AtomicU64::new(0),
            bytes_sent: AtomicU64::new(0),
            statuses: OnceLock::new(),
            status_other: AtomicU64::new(0),
            digest_lanes: [const { AtomicU64::new(0) }; 4],
            case_200_visit_digest_lanes: [const { AtomicU64::new(0) }; 4],
            case_301_visit_digest_lanes: [const { AtomicU64::new(0) }; 4],
        }
    }

    fn record(
        &self,
        method: &str,
        target: &str,
        status: u16,
        bytes_received: u64,
        bytes_sent: u64,
    ) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        let path_without_query = target.split_once('?').map_or(target, |(p, _)| p);
        if path_without_query == "/robots.txt" {
            self.robots_requests.fetch_add(1, Ordering::Relaxed);
            if target == "/robots.txt" && method == "GET" && status == 200 {
                self.robots_200_gets.fetch_add(1, Ordering::Release);
            }
        }
        if path_without_query.ends_with("/private") || path_without_query.contains("/restricted-") {
            self.private_requests.fetch_add(1, Ordering::Relaxed);
        }
        let is_case_request = !OWN_TARGETS.contains(&target);
        if is_case_request {
            self.case_requests.fetch_add(1, Ordering::Relaxed);
            if method != "GET" {
                self.case_non_get_requests.fetch_add(1, Ordering::Relaxed);
            }
            if matches!(status, 200 | 301) {
                let (count, lanes) = if status == 200 {
                    if let Some(revisits) = &self.article_revisits {
                        revisits.record(target);
                    }
                    if let Some(curve) = &self.curve {
                        curve.completed(method, target);
                    }
                    (&self.case_200_requests, &self.case_200_visit_digest_lanes)
                } else {
                    (&self.case_301_requests, &self.case_301_visit_digest_lanes)
                };
                count.fetch_add(1, Ordering::Relaxed);
                let visit_lanes = case_visit_digest_lanes(&self.name, target, status);
                for (slot, delta) in lanes.iter().zip(visit_lanes) {
                    slot.fetch_add(delta, Ordering::Relaxed);
                }
            } else if status >= 400 {
                self.case_error_requests.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.bytes_received
            .fetch_add(bytes_received, Ordering::Relaxed);
        self.bytes_sent.fetch_add(bytes_sent, Ordering::Relaxed);
        if (STATUS_MIN..=STATUS_MAX).contains(&status) {
            let table = self
                .statuses
                .get_or_init(|| Box::new(std::array::from_fn(|_| AtomicU64::new(0))));
            table[usize::from(status - STATUS_MIN)].fetch_add(1, Ordering::Relaxed);
        } else {
            self.status_other.fetch_add(1, Ordering::Relaxed);
        }
        let lanes = event_digest_lanes(
            &self.name,
            method,
            target,
            status,
            bytes_received,
            bytes_sent,
        );
        for (slot, delta) in self.digest_lanes.iter().zip(lanes) {
            slot.fetch_add(delta, Ordering::Relaxed);
        }
    }

    fn reset(&self) {
        self.requests.store(0, Ordering::Relaxed);
        self.case_requests.store(0, Ordering::Relaxed);
        self.case_non_get_requests.store(0, Ordering::Relaxed);
        self.case_200_requests.store(0, Ordering::Relaxed);
        self.case_301_requests.store(0, Ordering::Relaxed);
        if let Some(revisits) = &self.article_revisits {
            revisits.reset();
        }
        if let Some(curve) = &self.curve {
            curve.reset();
        }
        self.case_error_requests.store(0, Ordering::Relaxed);
        self.robots_requests.store(0, Ordering::Relaxed);
        self.robots_200_gets.store(0, Ordering::Relaxed);
        self.cases_before_robots.store(0, Ordering::Relaxed);
        self.peak_inflight.store(0, Ordering::Relaxed);
        self.private_requests.store(0, Ordering::Relaxed);
        self.bytes_received.store(0, Ordering::Relaxed);
        self.bytes_sent.store(0, Ordering::Relaxed);
        if let Some(table) = self.statuses.get() {
            for slot in table.as_ref() {
                slot.store(0, Ordering::Relaxed);
            }
        }
        self.status_other.store(0, Ordering::Relaxed);
        for slot in self
            .digest_lanes
            .iter()
            .chain(&self.case_200_visit_digest_lanes)
            .chain(&self.case_301_visit_digest_lanes)
        {
            slot.store(0, Ordering::Relaxed);
        }
    }

    fn snapshot(&self) -> Option<(HostSnapshot, [u64; 4], [u64; 4])> {
        let requests = self.requests.load(Ordering::Relaxed);
        let received = self.bytes_received.load(Ordering::Relaxed);
        let sent = self.bytes_sent.load(Ordering::Relaxed);
        let first_request_unix_micros = self
            .curve
            .as_deref()
            .and_then(CrawlCurve::first_request_unix_micros);
        if requests == 0 && received == 0 && sent == 0 && first_request_unix_micros.is_none() {
            return None;
        }
        let case_requests = self.case_requests.load(Ordering::Relaxed);
        let case_200_requests = self.case_200_requests.load(Ordering::Relaxed);
        let case_error_requests = self.case_error_requests.load(Ordering::Relaxed);
        let robots_requests = self.robots_requests.load(Ordering::Relaxed);
        let private_requests = self.private_requests.load(Ordering::Relaxed);
        let mut statuses = BTreeMap::new();
        if let Some(table) = self.statuses.get() {
            for (offset, slot) in table.iter().enumerate() {
                let count = slot.load(Ordering::Relaxed);
                if count > 0 {
                    let code = STATUS_MIN
                        + u16::try_from(offset).expect("invariant: status offset fits u16");
                    statuses.insert(code, count);
                }
            }
        }
        let other = self.status_other.load(Ordering::Relaxed);
        if other > 0 {
            statuses.insert(0, other);
        }
        let load = |lane: &AtomicU64| lane.load(Ordering::Relaxed);
        let lanes = self.digest_lanes.each_ref().map(load);
        let visit_lanes = self.case_200_visit_digest_lanes.each_ref().map(load);
        Some((
            HostSnapshot {
                requests,
                first_request_unix_micros,
                steady_span_micros: self
                    .curve
                    .as_deref()
                    .and_then(CrawlCurve::steady_span_micros),
                peak_inflight: self.peak_inflight.load(Ordering::Relaxed),
                robots_200_gets: self.robots_200_gets.load(Ordering::Acquire),
                cases_before_robots: self.cases_before_robots.load(Ordering::Relaxed),
                case_requests,
                case_non_get_requests: self.case_non_get_requests.load(Ordering::Relaxed),
                case_200_requests,
                case_301_requests: self.case_301_requests.load(Ordering::Relaxed),
                case_error_requests,
                robots_requests,
                private_requests,
                bytes: ByteCount { received, sent },
                statuses,
                rolling_digest: format_lanes(lanes),
                case_200_visit_digest: format_lanes(visit_lanes),
                case_301_visit_digest: format_lanes(
                    self.case_301_visit_digest_lanes.each_ref().map(load),
                ),
                article_revisits: self
                    .article_revisits
                    .as_ref()
                    .and_then(ArticleRevisits::snapshot),
            },
            lanes,
            visit_lanes,
        ))
    }
}

/// The request is in flight until its response head is built or it is cancelled.
pub(super) struct ActiveRequest<'a> {
    host: &'a HostCounters,
    all_hosts: &'a AtomicU64,
}

impl Drop for ActiveRequest<'_> {
    fn drop(&mut self) {
        self.host.inflight.fetch_sub(1, Ordering::Relaxed);
        self.all_hosts.fetch_sub(1, Ordering::Relaxed);
    }
}

impl BenchmarkCounters {
    /// Builds lock-free counter slots for every served host in `hosts`.
    pub(super) fn new(hosts: &BTreeMap<String, Option<String>>) -> Self {
        let mut entries = Vec::with_capacity(hosts.len() + 2);
        let mut host_index = HashMap::with_capacity(hosts.len() + 2);

        for (name, task) in hosts {
            let idx = entries.len();
            let boxed: Box<str> = name.as_str().into();
            host_index.insert(boxed.clone(), idx);
            entries.push(HostCounters::new(
                boxed,
                task.as_deref().map(Into::into),
                false,
            ));
        }

        for loopback in ["127.0.0.1", "::1"] {
            if !host_index.contains_key(loopback) {
                let idx = entries.len();
                let boxed: Box<str> = loopback.into();
                host_index.insert(boxed.clone(), idx);
                entries.push(HostCounters::new(boxed, None, true));
            }
        }

        Self {
            inflight: AtomicU64::new(0),
            peak_inflight: AtomicU64::new(0),
            host_index,
            hosts: entries.into_boxed_slice(),
        }
    }

    pub(super) fn begin(
        &self,
        authority: &str,
        method: &str,
        target: &str,
    ) -> Option<ActiveRequest<'_>> {
        let host = host_name_cow(authority);
        let entry = &self.hosts[*self.host_index.get(host.as_ref())?];
        if entry.loopback_only && !is_observed_loopback_target(authority, target) {
            return None;
        }
        if let Some(curve) = &entry.curve {
            curve.admit(method, target);
        }
        if !OWN_TARGETS.contains(&target) && entry.robots_200_gets.load(Ordering::Acquire) == 0 {
            entry.cases_before_robots.fetch_add(1, Ordering::Relaxed);
        }
        let on_host = entry.inflight.fetch_add(1, Ordering::Relaxed) + 1;
        let total = self.inflight.fetch_add(1, Ordering::Relaxed) + 1;
        entry.peak_inflight.fetch_max(on_host, Ordering::Relaxed);
        self.peak_inflight.fetch_max(total, Ordering::Relaxed);
        Some(ActiveRequest {
            host: entry,
            all_hosts: &self.inflight,
        })
    }

    /// Records one completed request lock-free if `authority` is a served host
    /// or an observed loopback URL-identity target.
    pub(super) fn record(
        &self,
        authority: &str,
        method: &str,
        target: &str,
        status: u16,
        bytes_received: u64,
        bytes_sent: u64,
    ) {
        let host = host_name_cow(authority);
        let Some(&idx) = self.host_index.get(host.as_ref()) else {
            return;
        };
        let entry = &self.hosts[idx];
        if entry.loopback_only && !is_observed_loopback_target(authority, target) {
            return;
        }
        entry.record(method, target, status, bytes_received, bytes_sent);
    }

    /// Total observed requests across all hosts.
    pub(super) fn total_requests(&self) -> u64 {
        self.hosts
            .iter()
            .map(|entry| entry.requests.load(Ordering::Relaxed))
            .sum()
    }

    /// Observed requests for `host` excluding [`OWN_TARGETS`].
    pub(super) fn case_requests(&self, host: &str) -> u64 {
        let normalized = host_name_cow(host);
        self.host_index.get(normalized.as_ref()).map_or(0, |&idx| {
            self.hosts[idx].case_requests.load(Ordering::Relaxed)
        })
    }

    /// Resets every per-host counter, status map, and rolling digest to zero.
    pub(super) fn reset(&self) {
        self.peak_inflight.store(0, Ordering::Relaxed);
        for entry in &self.hosts {
            entry.reset();
        }
    }

    /// Serializes the tagged `benchmark_counters` JSON document for
    /// `GET /observations`.
    pub(super) fn document(&self) -> Vec<u8> {
        let mut total_requests = 0u64;
        let mut case_requests = 0u64;
        let mut total_case_200_requests = 0u64;
        let mut total_case_error_requests = 0u64;
        let mut total_robots_requests = 0u64;
        let mut total_private_requests = 0u64;
        let mut total_bytes = ByteCount::default();
        let mut total_statuses: BTreeMap<u16, u64> = BTreeMap::new();
        let mut total_lanes = [0u64; 4];
        let mut total_visit_lanes = [0u64; 4];
        let mut hosts = BTreeMap::new();
        let mut tasks: BTreeMap<&str, TaskSnapshot> = BTreeMap::new();

        for entry in &self.hosts {
            let Some((snapshot, lanes, visit_lanes)) = entry.snapshot() else {
                continue;
            };
            total_requests += snapshot.requests;
            case_requests += snapshot.case_requests;
            total_case_200_requests += snapshot.case_200_requests;
            total_case_error_requests += snapshot.case_error_requests;
            total_robots_requests += snapshot.robots_requests;
            total_private_requests += snapshot.private_requests;
            total_bytes.received += snapshot.bytes.received;
            total_bytes.sent += snapshot.bytes.sent;
            for (&code, &count) in &snapshot.statuses {
                *total_statuses.entry(code).or_default() += count;
            }
            for (acc, lane) in total_lanes.iter_mut().zip(lanes) {
                *acc = acc.wrapping_add(lane);
            }
            for (acc, lane) in total_visit_lanes.iter_mut().zip(visit_lanes) {
                *acc = acc.wrapping_add(lane);
            }
            if let Some(task) = entry.task.as_deref() {
                let task_entry = tasks.entry(task).or_default();
                task_entry.requests += snapshot.requests;
                task_entry.bytes.received += snapshot.bytes.received;
                task_entry.bytes.sent += snapshot.bytes.sent;
            }
            hosts.insert(&*entry.name, snapshot);
        }

        serde_json::to_vec(&BenchmarkDocument {
            mode: OBSERVATIONS_MODE_BENCHMARK_COUNTERS,
            total_requests,
            case_requests,
            peak_inflight: self.peak_inflight.load(Ordering::Relaxed),
            case_200_requests: total_case_200_requests,
            case_error_requests: total_case_error_requests,
            robots_requests: total_robots_requests,
            private_requests: total_private_requests,
            bytes: total_bytes,
            statuses: total_statuses,
            rolling_digest: format_lanes(total_lanes),
            case_200_visit_digest: format_lanes(total_visit_lanes),
            hosts,
            tasks,
        })
        .expect("invariant: benchmark observations serialize")
    }
}

/// Normalizes an HTTP `Host` header or `:authority` without allocating when it
/// is already lowercase.
fn host_name_cow(authority: &str) -> Cow<'_, str> {
    let name = if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next().unwrap_or_default()
    } else {
        authority
            .rsplit_once(':')
            .map_or(authority, |(name, _)| name)
    };
    let trimmed = name.trim_end_matches('.');
    if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(trimmed.to_ascii_lowercase())
    } else {
        Cow::Borrowed(trimmed)
    }
}

/// Computes four deterministic 64-bit SHA-256 lanes for one request event.
fn event_digest_lanes(
    host: &str,
    method: &str,
    target: &str,
    status: u16,
    bytes_received: u64,
    bytes_sent: u64,
) -> [u64; 4] {
    let mut hasher = Sha256::new();
    hasher.update(DIGEST_DOMAIN);
    hasher.update((host.len() as u64).to_be_bytes());
    hasher.update(host.as_bytes());
    hasher.update((method.len() as u64).to_be_bytes());
    hasher.update(method.as_bytes());
    hasher.update((target.len() as u64).to_be_bytes());
    hasher.update(target.as_bytes());
    hasher.update(status.to_be_bytes());
    hasher.update(bytes_received.to_be_bytes());
    hasher.update(bytes_sent.to_be_bytes());
    let digest = hasher.finalize();
    [
        u64::from_be_bytes(digest[0..8].try_into().expect("invariant: 8 bytes")),
        u64::from_be_bytes(digest[8..16].try_into().expect("invariant: 8 bytes")),
        u64::from_be_bytes(digest[16..24].try_into().expect("invariant: 8 bytes")),
        u64::from_be_bytes(digest[24..32].try_into().expect("invariant: 8 bytes")),
    ]
}

/// Visit evidence is independent of request order and client header/body sizes.
fn case_visit_digest_lanes(host: &str, target: &str, status: u16) -> [u64; 4] {
    let mut hasher = Sha256::new();
    hasher.update(if status == 301 {
        CASE_301_VISIT_DIGEST_DOMAIN
    } else {
        CASE_200_VISIT_DIGEST_DOMAIN
    });
    hasher.update((host.len() as u64).to_be_bytes());
    hasher.update(host.as_bytes());
    hasher.update((target.len() as u64).to_be_bytes());
    hasher.update(target.as_bytes());
    hasher.update(status.to_be_bytes());
    let digest = hasher.finalize();
    [
        u64::from_be_bytes(digest[0..8].try_into().expect("invariant: 8 bytes")),
        u64::from_be_bytes(digest[8..16].try_into().expect("invariant: 8 bytes")),
        u64::from_be_bytes(digest[16..24].try_into().expect("invariant: 8 bytes")),
        u64::from_be_bytes(digest[24..32].try_into().expect("invariant: 8 bytes")),
    ]
}

fn format_lanes(lanes: [u64; 4]) -> String {
    let mut hex = String::with_capacity(64);
    for lane in lanes {
        write!(hex, "{lane:016x}").expect("invariant: writing to String succeeds");
    }
    hex
}

#[cfg(test)]
mod tests {
    mod curve;

    use std::sync::Arc;

    use serde_json::Value;

    use super::*;

    fn sample_hosts() -> BTreeMap<String, Option<String>> {
        BTreeMap::from([
            ("catalog.test".to_owned(), None),
            ("1.catalog.test".to_owned(), Some("catalog/1".to_owned())),
        ])
    }

    #[test]
    fn article_revisits_are_bounded_and_reset_between_trials() {
        let host = "article.localhost";
        let counters = BenchmarkCounters::new(&BTreeMap::from([(host.to_owned(), None)]));
        let capture = |pages: &[u64]| {
            for page in pages {
                counters.record(host, "GET", &format!("/sites/100000/{page}"), 200, 0, 0);
            }
            let obs: Value =
                serde_json::from_slice(&counters.document()).expect("article counters");
            obs["hosts"][host]["article_revisits"].clone()
        };
        assert_eq!(capture(&[1, 64, 65, 100_000]), serde_json::json!([]));
        assert_eq!(
            capture(&[65, 1, 100_000]),
            serde_json::json!([1, 65, 100_000])
        );
        assert_eq!(capture(&[64]), Value::Null);
        counters.reset();
        assert_eq!(capture(&[1, 64, 65, 100_000]), serde_json::json!([]));
        assert_eq!(capture(&[100_001, 100_001]), Value::Null);
    }

    #[test]
    fn case_counters_separate_methods_and_redirect_sources_from_own_requests() {
        let host = "catalog.test";
        let counters = BenchmarkCounters::new(&sample_hosts());
        let capture = |second: &str| {
            counters.record(host, "GET", "/sites/1000/1", 200, 0, 0);
            counters.record(host, "GET", "/sites/1000/moved/7", 301, 0, 0);
            counters.record(host, "GET", second, 301, 0, 0);
            counters.record(host, "HEAD", "/robots.txt", 200, 0, 0);
            serde_json::from_slice::<Value>(&counters.document()).expect("counter snapshot")
        };
        let clean = capture("/sites/1000/moved/17");
        assert_eq!(clean["case_requests"], 3);
        assert_eq!(clean["hosts"][host]["case_non_get_requests"], 0);
        assert_eq!(clean["hosts"][host]["case_301_requests"], 2);
        assert_eq!(clean["hosts"][host]["robots_requests"], 1);
        counters.reset();
        let duplicate = capture("/sites/1000/moved/7");
        assert_eq!(duplicate["case_requests"], 3);
        assert_ne!(
            clean["hosts"][host]["case_301_visit_digest"],
            duplicate["hosts"][host]["case_301_visit_digest"]
        );
        counters.record(host, "HEAD", "/sites/1000/2", 200, 0, 0);
        counters.record(host, "HEAD", "/sites/1000/moved/27", 301, 0, 0);
        let changed: Value = serde_json::from_slice(&counters.document()).expect("changed");
        assert_eq!(changed["hosts"][host]["case_non_get_requests"], 2);
        counters.reset();
        assert_eq!(capture("/sites/1000/moved/17"), clean);
    }

    #[test]
    fn robots_coverage_counts_only_successful_gets_before_pages_on_that_origin() {
        let counters = BenchmarkCounters::new(&sample_hosts());
        let policy = counters.begin("catalog.test", "GET", "/robots.txt");
        counters.record("catalog.test", "GET", "/robots.txt", 200, 0, 0);
        drop(policy);
        counters.record("1.catalog.test", "GET", "/robots.txt", 503, 0, 0);
        counters.record("1.catalog.test", "HEAD", "/robots.txt", 200, 0, 0);
        let first = counters.begin("catalog.test", "GET", "/sites/1/1");
        let second = counters.begin("1.catalog.test", "GET", "/sites/1/1");
        drop((first, second));
        counters.record("1.catalog.test", "GET", "/sites/1/1", 200, 0, 0);
        let doc: Value = serde_json::from_slice(&counters.document()).expect("valid JSON");
        assert_eq!(doc["hosts"]["catalog.test"]["robots_200_gets"], 1);
        assert_eq!(doc["hosts"]["1.catalog.test"]["robots_200_gets"], 0);
        assert_eq!(doc["hosts"]["1.catalog.test"]["cases_before_robots"], 1);
        assert_eq!(doc["hosts"]["catalog.test"]["cases_before_robots"], 0);
        assert_eq!(doc["hosts"]["catalog.test"]["peak_inflight"], 1);
        assert_eq!(doc["peak_inflight"], 2);
        counters.reset();
        counters.record("catalog.test", "GET", "/sites/1/1", 200, 0, 0);
        let doc: Value = serde_json::from_slice(&counters.document()).expect("valid JSON");
        assert_eq!(doc["hosts"]["catalog.test"]["robots_200_gets"], 0);
        assert_eq!(doc["peak_inflight"], 0);
    }

    #[test]
    fn a_page_started_during_the_policy_request_counts_as_an_uncovered_overlap() {
        let host = "catalog.test";
        let counters = BenchmarkCounters::new(&sample_hosts());
        let policy = counters.begin(host, "GET", "/robots.txt");
        let page = counters.begin(host, "GET", "/sites/1/1");

        counters.record(host, "GET", "/robots.txt", 200, 0, 0);
        drop(policy);
        counters.record(host, "GET", "/sites/1/1", 200, 0, 0);
        drop(page);

        let doc: Value = serde_json::from_slice(&counters.document()).unwrap();
        assert_eq!(doc["hosts"][host]["robots_200_gets"], 1);
        assert_eq!(doc["hosts"][host]["cases_before_robots"], 1);
        assert_eq!(doc["hosts"][host]["peak_inflight"], 2);
        assert_eq!(doc["peak_inflight"], 2);
    }

    #[test]
    fn concurrent_updates_past_200_000_stay_exact_and_order_independent() {
        const WORKERS: u64 = 4;
        const PER_WORKER: u64 = 50_050; // 4 * 50_050 = 200_200 (> 200,000)
        const TOTAL_CATALOG: u64 = WORKERS * PER_WORKER;

        let counters = Arc::new(BenchmarkCounters::new(&sample_hosts()));
        let runtime = goodfetch_runtime::multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("multi-thread runtime builds");

        runtime.block_on(async {
            let tracker = tokio_util::task::TaskTracker::new();
            for worker in 0..WORKERS {
                let counters = Arc::clone(&counters);
                tracker.spawn(async move {
                    for idx in 0..PER_WORKER {
                        let status = if idx % 1000 == 0 { 404 } else { 200 };
                        counters.record("catalog.test:8080", "GET", "/catalog/1", status, 64, 512);
                    }
                    counters.record(
                        "1.catalog.test",
                        "GET",
                        if worker % 2 == 0 {
                            "/catalog/1"
                        } else {
                            "/robots.txt"
                        },
                        200,
                        48,
                        256,
                    );
                });
            }
            tracker.close();
            tracker.wait().await;
        });

        let doc: Value = serde_json::from_slice(&counters.document()).expect("valid JSON");
        assert_eq!(doc["mode"], OBSERVATIONS_MODE_BENCHMARK_COUNTERS);
        assert!(doc.get("requests").is_none());
        assert_eq!(doc["total_requests"], TOTAL_CATALOG + WORKERS);
        assert_eq!(doc["hosts"]["catalog.test"]["requests"], TOTAL_CATALOG);
        assert_eq!(doc["hosts"]["catalog.test"]["case_requests"], TOTAL_CATALOG);
        assert_eq!(
            doc["hosts"]["catalog.test"]["statuses"]["404"],
            WORKERS * ((PER_WORKER - 1) / 1000 + 1)
        );
        assert_eq!(
            doc["hosts"]["catalog.test"]["bytes"]["received"],
            TOTAL_CATALOG * 64
        );
        assert_eq!(
            doc["hosts"]["catalog.test"]["bytes"]["sent"],
            TOTAL_CATALOG * 512
        );
        assert_eq!(doc["hosts"]["1.catalog.test"]["requests"], WORKERS);
        assert_eq!(doc["hosts"]["1.catalog.test"]["case_requests"], WORKERS / 2);
        assert_eq!(doc["tasks"]["catalog/1"]["requests"], WORKERS);

        // Compare rolling digest against sequential replay in reverse order.
        let sequential = BenchmarkCounters::new(&sample_hosts());
        for worker in (0..WORKERS).rev() {
            sequential.record(
                "1.catalog.test",
                "GET",
                if worker % 2 == 0 {
                    "/catalog/1"
                } else {
                    "/robots.txt"
                },
                200,
                48,
                256,
            );
            for idx in (0..PER_WORKER).rev() {
                let status = if idx % 1000 == 0 { 404 } else { 200 };
                sequential.record("CATALOG.TEST", "GET", "/catalog/1", status, 64, 512);
            }
        }
        let seq_doc: Value = serde_json::from_slice(&sequential.document()).expect("valid JSON");
        assert_eq!(doc["rolling_digest"], seq_doc["rolling_digest"]);
        assert_eq!(
            doc["hosts"]["catalog.test"]["rolling_digest"],
            seq_doc["hosts"]["catalog.test"]["rolling_digest"]
        );
    }

    #[test]
    fn duplicate_requests_do_not_cancel_in_rolling_digest_and_reset_zeroes_state() {
        let counters = BenchmarkCounters::new(&sample_hosts());
        counters.record("catalog.test", "GET", "/catalog/1", 200, 60, 400);
        let after_one: Value = serde_json::from_slice(&counters.document()).expect("valid JSON");
        counters.record("catalog.test", "GET", "/catalog/1", 200, 60, 400);
        let after_two: Value = serde_json::from_slice(&counters.document()).expect("valid JSON");

        let zero_digest = "0".repeat(64);
        assert_ne!(after_one["rolling_digest"], zero_digest);
        assert_ne!(after_two["rolling_digest"], zero_digest);
        assert_ne!(after_one["rolling_digest"], after_two["rolling_digest"]);

        // Control host is ignored.
        counters.record("127.0.0.1:8080", "GET", "/observations", 200, 40, 100);
        assert_eq!(counters.total_requests(), 2);

        // Reset zeroes every counter and digest.
        counters.reset();
        let after_reset: Value = serde_json::from_slice(&counters.document()).expect("valid JSON");
        assert_eq!(after_reset["total_requests"], 0);
        assert_eq!(after_reset["hosts"], serde_json::json!({}));
        assert_eq!(after_reset["rolling_digest"], zero_digest);
        assert_eq!(after_reset["case_200_visit_digest"], zero_digest);
    }

    #[test]
    fn case_200_visit_digest_rejects_duplicate_substitution_at_fixed_total_and_tracks_forbidden() {
        let hosts = BTreeMap::from([("realistic.localhost".to_owned(), None)]);
        let clean = BenchmarkCounters::new(&hosts);
        for page in 1..=1_001 {
            clean.record(
                "realistic.localhost:8080",
                "GET",
                &format!("/sites/1001/{page}"),
                200,
                100 + page,
                4000,
            );
        }
        let dup = BenchmarkCounters::new(&hosts);
        for page in 1..=1_001 {
            let target = if page == 42 {
                "/sites/1001/1".to_owned()
            } else {
                format!("/sites/1001/{page}")
            };
            dup.record("realistic.localhost:8080", "GET", &target, 200, 999, 1234);
        }

        let clean_doc: Value = serde_json::from_slice(&clean.document()).expect("valid JSON");
        let dup_doc: Value = serde_json::from_slice(&dup.document()).expect("valid JSON");
        assert_eq!(clean_doc["case_200_requests"], 1_001);
        assert_eq!(dup_doc["case_200_requests"], 1_001);
        assert_ne!(
            clean_doc["case_200_visit_digest"], dup_doc["case_200_visit_digest"],
            "replacing one expected page with a duplicate at fixed total must change case_200_visit_digest"
        );

        // Client header/body byte differences do not alter case_200_visit_digest.
        let different_bytes = BenchmarkCounters::new(&hosts);
        for page in (1..=1_001).rev() {
            different_bytes.record(
                "REALISTIC.LOCALHOST",
                "GET",
                &format!("/sites/1001/{page}"),
                200,
                1,
                1,
            );
        }
        let diff_bytes_doc: Value =
            serde_json::from_slice(&different_bytes.document()).expect("valid JSON");
        assert_eq!(
            clean_doc["case_200_visit_digest"], diff_bytes_doc["case_200_visit_digest"],
            "case_200_visit_digest must be order- and byte-size-independent"
        );

        // Forbidden /robots.txt, /private, and case 404 are tracked separately.
        clean.record("realistic.localhost", "GET", "/robots.txt", 404, 20, 40);
        clean.record(
            "realistic.localhost",
            "GET",
            "/sites/1001/private",
            200,
            20,
            40,
        );
        clean.record(
            "realistic.localhost",
            "GET",
            "/sites/1001/9999",
            404,
            20,
            40,
        );
        let forbidden_doc: Value = serde_json::from_slice(&clean.document()).expect("valid JSON");
        assert_eq!(forbidden_doc["robots_requests"], 1);
        assert_eq!(forbidden_doc["private_requests"], 1);
        assert_eq!(forbidden_doc["case_error_requests"], 1);
    }
}
