//! What a crawl adds to its Run's progress (ADR 0102). Its delivery sets
//! the live parts as they change: `waiting`, why its due requests wait, one
//! group per reason with the domains it holds and the setting behind it;
//! `inFlight`, each attempt with its phase; `idle`, while a keep-alive crawl
//! waits for work; and `concurrency`. `requests`, its requests by state,
//! and `sitemaps`, each sitemap seed's sitemaps read and failed and its
//! entries' counts, come from the crawl's Run state, which counts them in
//! memory (ADR 0142; #2167): the delivery shows the counts with the
//! requests in flight, as one change, each time a write it waited for
//! changed them, so a value is one moment of the crawl and a live crawl's
//! progress reads no count from its run file. Its composition's progress
//! part builds `requests`, `inFlight`, `concurrency` and `sitemaps` from
//! them when a value is read. It reads committed state only where no Run
//! state gives the counts: for a Run no engine works, for a crawl that has
//! not opened its Run state yet, and for a Run's last value, which then
//! keeps in `inFlight` and `concurrency` only the attempts that state
//! leases. A Run of another kind gets none of them.
//!
//! `inFlight` stays typed until a reader takes a value: an attempt that
//! begins, goes on or ends serializes nothing, and each value read
//! serializes the requests in flight once (the Quality register's
//! `F3.in_flight_serializations`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::admission::{Held, QueuedGroup, RateHeld};
use goodfetch_engine::run_state::run_row;
use goodfetch_engine::runs::{PartValue, ProgressPart, TypedPart, TypedParts};
use goodfetch_engine::settings::Resolved;
use goodfetch_protocol::catalog::Setting;
use goodfetch_protocol::foxhound::crawl::{
    CRAWL_ANALYSIS_MAX_PENDING_BYTES, CRAWL_HANDLER_CONCURRENCY,
};
use goodfetch_protocol::foxhound::progress::{
    ANALYSIS_PENDING_BYTES, BACKOFF, CrawlConcurrency, DOMAIN_CONCURRENCY, DOMAIN_DELAY, GOVERNOR,
    HANDLER_CONCURRENCY, HELD_DOMAINS, HeldDomain, InFlightPhase, InFlightRequest, InFlightWait,
    POLITENESS_FILE, RATE_CAP, RequestProgress, SESSION, WaitGroup,
};
use goodfetch_protocol::foxhound::report::{SitemapReport, SourceReport};
use goodfetch_protocol::foxhound::settings::{
    POLITENESS_BACKOFF_MAX, POLITENESS_DOMAIN_CONCURRENCY, POLITENESS_DOMAIN_DELAY,
    POLITENESS_RETRY_AFTER_MAX, SITE_PREFERENCES_RESPECT_ROBOTS_TXT,
};
use goodfetch_protocol::run::{RunKind, RunProgress};
use goodfetch_protocol::settings::{ADMISSION_MAX_REQUESTS_PER_MINUTE, SettingLimit};
use rusqlite::Connection;
use serde_json::Value;
use tokio::time::Instant;

use crate::crawl_run::CrawlRun;
use crate::run_state::Tally;
use crate::work_items;

/// The names of a crawl's parts in its Run's progress.
const WAITING: &str = "waiting";
const IN_FLIGHT: &str = "in_flight";
const IDLE: &str = "idle";
const NEXT_DUE_AT: &str = "next_due_at";
const CONCURRENCY: &str = "concurrency";
const REQUESTS: &str = "requests";
const SITEMAPS: &str = "sitemaps";
const SOURCES: &str = "sources";

/// The part `$part` encoded as its JSON value.
macro_rules! encoded {
    ($part:expr) => {
        serde_json::to_value($part).expect("invariant: a progress part encodes")
    };
}

/// Whether the crawl's due requests that no domain holds may go now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Room {
    /// A serving Connection has room and the governor admits.
    Free,
    /// Every serving Connection runs `crawl.handler.concurrency` handlers.
    Full,
    /// The Resource governor admits nothing new (ADR 0040).
    Starved,
    /// Pending fetched bodies reached `crawl.analysis.max_pending_bytes`
    /// (spec #2194).
    AnalysisPendingBytes,
    /// The Run's rate cap, `admission.max_requests_per_minute`, admits
    /// nothing before this moment; none for a cap of 0, which admits
    /// nothing.
    RateCapped(Option<Instant>),
    /// Nothing goes: the Run stops, or no Connection serves it.
    None,
}

/// Serving-connection handler availability resolved ahead of governor and
/// analysis-budget gates in [`room`].
#[derive(Clone, Copy, Debug)]
pub(crate) enum HandlerRoom {
    /// The Run is stopping or no serving Connection is attached.
    Held,
    /// Every attached Connection is at its handler concurrency limit.
    Full,
    /// At least one serving Connection has a free handler slot.
    Free,
}

/// Independent admission-gate state resolved in priority order by [`room`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct RoomGates {
    pub(crate) handlers: HandlerRoom,
    /// The Resource governor starves new HTTP admissions.
    pub(crate) starved: bool,
    /// The analysis pending-bytes budget is holding new Leases back.
    pub(crate) budget_held: bool,
}

/// Whether the due requests no domain holds may go, resolving `gates` in
/// priority order before the Run's rate cap (`rate`).
pub(crate) fn room(gates: RoomGates, rate: Option<RateHeld>) -> Room {
    match gates.handlers {
        HandlerRoom::Held => Room::None,
        HandlerRoom::Full => Room::Full,
        HandlerRoom::Free if gates.starved => Room::Starved,
        HandlerRoom::Free if gates.budget_held => Room::AnalysisPendingBytes,
        HandlerRoom::Free => rate.map_or(Room::Free, |rate| Room::RateCapped(rate.until)),
    }
}

/// Sets the crawl's live parts of its Run's progress: why its due requests
/// wait, `queued` in its admission at `now`, under `resolved`, with `room`
/// for those no domain holds; its handlers running against
/// `crawl.handler.concurrency`; and that it is not idle.
pub(crate) async fn show(
    run: &CrawlRun,
    (queued, now): (&[QueuedGroup], Instant),
    resolved: &Resolved,
    room: Room,
    (handlers, handler_concurrency): (usize, usize),
    waiting_for_session: &[String],
    in_flight: &SharedInFlight,
) {
    show_waits(
        run,
        queued,
        resolved,
        now,
        room,
        waiting_for_session,
        in_flight,
    )
    .await;
    show_concurrency(run, resolved, handlers, handler_concurrency);
    show_idle(run, false, None);
}

/// Sets the crawl's `waiting` from the groups its admission queues at
/// `now`, each with at most [`HELD_DOMAINS`] domains, under `resolved`,
/// with `room` for the requests no domain holds, plus any leased requests
/// waiting for a Session of the pool (`SESSION`, ADR 0102): a few groups,
/// whatever the number of domains.
pub(crate) async fn show_waits(
    run: &CrawlRun,
    queued: &[QueuedGroup],
    resolved: &Resolved,
    now: Instant,
    room: Room,
    waiting_for_session: &[String],
    in_flight: &SharedInFlight,
) {
    let mut groups: BTreeMap<&'static str, WaitGroup> = BTreeMap::new();
    for queued in queued {
        let first_until = queued.sample.first().and_then(|(_, until)| *until);
        // The rate cap holds every domain the gate would admit until its
        // one next admission, which it gives as `rate_until`.
        let (reason, setting, rate_until) = match queued.held {
            Some(Held::Concurrency) => (
                DOMAIN_CONCURRENCY,
                setting(resolved, &POLITENESS_DOMAIN_CONCURRENCY),
                None,
            ),
            Some(Held::Delay) => (
                DOMAIN_DELAY,
                setting(resolved, &POLITENESS_DOMAIN_DELAY),
                None,
            ),
            Some(Held::BackOff) => (BACKOFF, backoff_setting(resolved, first_until, now), None),
            Some(Held::PolitenessFile) => (POLITENESS_FILE, None, None),
            None => match room {
                Room::Full => (
                    HANDLER_CONCURRENCY,
                    setting(resolved, &CRAWL_HANDLER_CONCURRENCY),
                    None,
                ),
                Room::Starved => (GOVERNOR, None, None),
                Room::AnalysisPendingBytes => (
                    ANALYSIS_PENDING_BYTES,
                    setting(resolved, &CRAWL_ANALYSIS_MAX_PENDING_BYTES),
                    None,
                ),
                Room::RateCapped(until) => (
                    RATE_CAP,
                    setting(resolved, &ADMISSION_MAX_REQUESTS_PER_MINUTE),
                    Some(until),
                ),
                Room::Free | Room::None => continue,
            },
        };
        let shown: Vec<HeldDomain> = queued
            .sample
            .iter()
            .take(HELD_DOMAINS)
            .map(|(domain, until)| HeldDomain {
                domain: domain.clone(),
                next_admitted_at: rate_until.unwrap_or(*until).map(|until| {
                    run.identity()
                        .point_in_time_after(until.saturating_duration_since(now))
                }),
            })
            .collect();
        let more = queued.keys.saturating_sub(shown.len());
        groups.insert(
            reason,
            WaitGroup {
                reason: reason.to_owned(),
                count: u64::try_from(queued.requests).unwrap_or(u64::MAX),
                domains: shown,
                more_domains: u64::try_from(more).unwrap_or(u64::MAX),
                setting,
            },
        );
    }
    in_flight
        .lock()
        .await
        .show_waits(run, groups, waiting_for_session.to_vec());
}

/// Builds the `session` [`WaitGroup`] for leased requests waiting for a
/// Session of the pool to open or have room (ADR 0102; #1145).
fn session_wait_group(waiting_for_session: &[String]) -> Option<WaitGroup> {
    if waiting_for_session.is_empty() {
        return None;
    }
    let distinct: BTreeSet<&str> = waiting_for_session.iter().map(String::as_str).collect();
    let domains: Vec<HeldDomain> = distinct
        .iter()
        .take(HELD_DOMAINS)
        .map(|domain| HeldDomain {
            domain: (*domain).to_owned(),
            next_admitted_at: None,
        })
        .collect();
    let more = distinct.len().saturating_sub(domains.len());
    Some(WaitGroup {
        reason: SESSION.to_owned(),
        count: u64::try_from(waiting_for_session.len()).unwrap_or(u64::MAX),
        domains,
        more_domains: u64::try_from(more).unwrap_or(u64::MAX),
        setting: None,
    })
}

/// The setting `key` as `resolved` gives it, with the layer that set it.
fn setting(resolved: &Resolved, setting: &Setting) -> Option<SettingLimit> {
    let effective = resolved.effective(setting)?;
    Some(SettingLimit {
        key: setting.name.to_owned(),
        value: effective.value.clone(),
        layer: effective.layer,
        origin: effective.origin,
    })
}

/// The setting named `key` for an in-flight permit wait (ADR 0102).
pub(crate) fn setting_for_key(resolved: &Resolved, key: &str) -> Option<SettingLimit> {
    let known = match key {
        name if name == POLITENESS_DOMAIN_DELAY.name => &POLITENESS_DOMAIN_DELAY,
        name if name == POLITENESS_DOMAIN_CONCURRENCY.name => &POLITENESS_DOMAIN_CONCURRENCY,
        name if name == POLITENESS_BACKOFF_MAX.name => &POLITENESS_BACKOFF_MAX,
        name if name == POLITENESS_RETRY_AFTER_MAX.name => &POLITENESS_RETRY_AFTER_MAX,
        name if name == SITE_PREFERENCES_RESPECT_ROBOTS_TXT.name => {
            &SITE_PREFERENCES_RESPECT_ROBOTS_TXT
        }
        name if name == ADMISSION_MAX_REQUESTS_PER_MINUTE.name => {
            &ADMISSION_MAX_REQUESTS_PER_MINUTE
        }
        name if name == CRAWL_HANDLER_CONCURRENCY.name => &CRAWL_HANDLER_CONCURRENCY,
        _ => return None,
    };
    setting(resolved, known)
}

/// The setting behind a backoff that holds its domain until `until`:
/// `politeness.retry_after.max` when the wait is longer than any backoff,
/// so a site's `Retry-After` set it, else `politeness.backoff.max` (ADR
/// 0118).
fn backoff_setting(
    resolved: &Resolved,
    until: Option<Instant>,
    now: Instant,
) -> Option<SettingLimit> {
    let longest_backoff: Duration = resolved.get(&POLITENESS_BACKOFF_MAX);
    let waits = until.map_or(Duration::ZERO, |until| until.saturating_duration_since(now));
    if waits > longest_backoff {
        setting(resolved, &POLITENESS_RETRY_AFTER_MAX)
    } else {
        setting(resolved, &POLITENESS_BACKOFF_MAX)
    }
}

/// Sets the crawl's `idle`: whether `crawl.keep_alive` or `crawl.continuous`
/// holds it with no work, and when a Continuous crawl's next revisit is due
/// while idle (`next_due_at`, ADR 0139).
pub(crate) fn show_idle(run: &CrawlRun, idle: bool, next_due_at: Option<SystemTime>) {
    run.progress().set_part(IDLE, Value::Bool(idle));
    match (idle, next_due_at) {
        (true, Some(due)) => {
            if let Ok(formatted) = goodfetch_protocol::point_in_time::to_rfc3339(due) {
                run.progress()
                    .set_part(NEXT_DUE_AT, Value::String(formatted));
            }
        }
        _ => run.progress().clear_part(NEXT_DUE_AT),
    }
}

/// Sets the crawl's `concurrency`: `handlers` running against
/// `handler_concurrency` (and the layer that set it), and what the Resource
/// governor last read.
pub(crate) fn show_concurrency(
    run: &CrawlRun,
    resolved: &Resolved,
    handlers: usize,
    handler_concurrency: usize,
) {
    let info = run.governor().system_info();
    let concurrency = CrawlConcurrency {
        handlers: u64::try_from(handlers).unwrap_or(u64::MAX),
        handler_concurrency: u64::try_from(handler_concurrency).unwrap_or(u64::MAX),
        handler_concurrency_layer: resolved
            .effective(&CRAWL_HANDLER_CONCURRENCY)
            .map(|effective| effective.layer),
        governor: info.as_ref().map(|info| info.level),
        open_pages: info
            .as_ref()
            .map(|info| info.concurrency.browser_page.in_use),
        page_allowance: info
            .as_ref()
            .map(|info| info.concurrency.browser_page.target),
        allowance_set_by: info.as_ref().map(|info| info.memory.allowance_source),
    };
    run.progress().set_part(CONCURRENCY, encoded!(&concurrency));
}

/// Tracks active Human pauses per crawl request ID so [`CrawlProgress`]
/// counts `requests.in_human_pause` live without awaiting [`InFlight`]'s
/// async lock (ADRs 0092 and 0102).
///
/// The `total` atomic counter provides a lock-free fast path (`0` when no
/// Human pause is active) so the unpaused crawl path incurs zero mutex
/// acquisitions on B1.
#[derive(Clone, Debug)]
pub(crate) struct PausedRequests {
    inner: Arc<PausedRequestsInner>,
}

#[derive(Debug, Default)]
struct PausedState {
    next_token: u64,
    by_request: BTreeMap<String, BTreeSet<u64>>,
}

#[derive(Debug)]
struct PausedRequestsInner {
    total: crate::sync::AtomicUsize,
    state: crate::sync::Mutex<PausedState>,
}

impl Default for PausedRequests {
    fn default() -> Self {
        Self {
            inner: Arc::new(PausedRequestsInner {
                total: crate::sync::AtomicUsize::new(0),
                state: crate::sync::Mutex::new(PausedState::default()),
            }),
        }
    }
}

impl PausedRequests {
    /// Creates a [`PausedRequests`] whose mutex carries `owner` under the
    /// interrupted-state rule (ADR 0148).
    pub(crate) fn owned(owner: goodfetch_sync::StateOwner) -> Self {
        Self {
            inner: Arc::new(PausedRequestsInner {
                total: crate::sync::AtomicUsize::new(0),
                state: crate::sync::Mutex::owned(PausedState::default(), owner),
            }),
        }
    }

    /// Records one active Human pause on `request_id` and returns a monotonic
    /// token identifying this hold for [`Self::leave`].
    #[must_use]
    pub(crate) fn enter(&self, request_id: &str) -> u64 {
        let mut state = self.inner.state.lock();
        let token = state.next_token;
        state.next_token = state.next_token.wrapping_add(1);
        state
            .by_request
            .entry(request_id.to_owned())
            .or_default()
            .insert(token);
        self.inner
            .total
            .fetch_add(1, crate::sync::Ordering::Release);
        token
    }

    /// Releases the Human pause hold identified by `token` on `request_id`;
    /// safe during unwind, idempotent on duplicate calls, and ignores stale
    /// tokens from earlier attempts after [`Self::clear`].
    pub(crate) fn leave(&self, request_id: &str, token: u64) {
        let Some(mut state) = self.inner.state.lock_on_drop() else {
            return;
        };
        let Some(tokens) = state.by_request.get_mut(request_id) else {
            return;
        };
        if !tokens.remove(&token) {
            return;
        }
        if tokens.is_empty() {
            state.by_request.remove(request_id);
        }
        self.inner
            .total
            .fetch_sub(1, crate::sync::Ordering::Release);
    }

    /// Removes all pause tokens for a settled `request_id`.
    ///
    /// The `total.load(Acquire) == 0` fast path avoids mutex acquisition on
    /// unpaused crawls: any concurrent [`Self::enter`] that has not yet
    /// published its `fetch_add(1, Release)` linearizes after this `clear`.
    pub(crate) fn clear(&self, request_id: &str) {
        if self.inner.total.load(crate::sync::Ordering::Acquire) == 0 {
            return;
        }
        let mut state = self.inner.state.lock();
        if let Some(removed) = state.by_request.remove(request_id) {
            self.inner
                .total
                .fetch_sub(removed.len(), crate::sync::Ordering::Release);
        }
    }

    /// Splits `in_flight` into `(fetching, handling, in_human_pause)` counts.
    /// Each paused request is counted once in `in_human_pause` and excluded
    /// from both `fetching` and `handling`.
    pub(crate) fn split_in_flight(&self, in_flight: &[&InFlightRequest]) -> (usize, usize, usize) {
        let handlers = in_flight.len();
        if handlers == 0 {
            return (0, 0, 0);
        }
        if self.inner.total.load(crate::sync::Ordering::Acquire) == 0 {
            let fetching = in_flight
                .iter()
                .filter(|request| request.phase == InFlightPhase::Fetching)
                .count();
            return (fetching, handlers - fetching, 0);
        }
        let state = self.inner.state.lock();
        let mut fetching = 0_usize;
        let mut in_human_pause = 0_usize;
        for request in in_flight {
            if state
                .by_request
                .get(&request.request_id)
                .is_some_and(|tokens| !tokens.is_empty())
            {
                in_human_pause += 1;
            } else if request.phase == InFlightPhase::Fetching {
                fetching += 1;
            }
        }
        (
            fetching,
            handlers - in_human_pause - fetching,
            in_human_pause,
        )
    }
}

/// The crawl's requests in flight, each as its progress shows it, by work
/// item ID: its delivery adds and removes each, and each attempt says when
/// it goes on from fetching to handling. With them, the crawl's requests
/// by state as its Run state last counted them, which the delivery shows
/// in the same change as the requests that left.
#[derive(Debug, Default)]
pub(crate) struct InFlight {
    /// Each shared with the values of the Run's progress that show it.
    requests: BTreeMap<String, Arc<InFlightRequest>>,
    /// Active Human pauses per request ID, shared with [`InFlightPart`] and
    /// `HandlerLease`.
    paused: PausedRequests,
    /// Active waits for a navigation gate's permit per request, keyed by
    /// monotonic wait ID with their optional reason and setting (ADR 0102).
    permit_waits: BTreeMap<String, BTreeMap<u64, Option<InFlightWait>>>,
    /// Monotonic wait ID counter for [`Self::permit_waits`].
    next_wait_id: u64,
    /// How many waits for the Resource governor's admission each request's
    /// handler pages have under way, with the kind of work waited for
    /// (ADR 0040).
    admission_waits: BTreeMap<String, (usize, goodfetch_protocol::governor::WorkKind)>,
    /// Attempts whose lease already expired while an admission wait was under
    /// way, kept until the attempt's outcome settles so `handler_lost` names
    /// the governor wait without racing the wait's drop (ADR 0040).
    expired_in_admission_wait: BTreeMap<String, goodfetch_protocol::governor::WorkKind>,
    /// Domains whose attempts are currently awaiting a newly opened or
    /// replacement Session (browser context or proxy), keyed by request ID
    /// (ADR 0102; #1145).
    opening_sessions: BTreeMap<String, String>,
    /// The non-`session` wait groups last computed by the delivery loop.
    other_waits: BTreeMap<&'static str, WaitGroup>,
    /// The undrawn domains last computed by the delivery loop.
    undrawn_domains: Vec<String>,
    /// The crawl's requests by state, once its Run state opened.
    counted: Option<Arc<Tally>>,
}

/// The crawl's requests in flight, shared by its delivery and its
/// attempts; an async lock, never held across another await.
pub(crate) type SharedInFlight = Arc<crate::sync::AsyncMutex<InFlight>>;

impl InFlight {
    /// Creates an [`InFlight`] sharing `paused` with its delivery and
    /// handler leases.
    pub(crate) fn with_paused(paused: PausedRequests) -> Self {
        Self {
            paused,
            ..Self::default()
        }
    }

    /// `request` began.
    pub(crate) fn began(&mut self, run: &CrawlRun, request: InFlightRequest) {
        let request = Arc::new(request);
        let before = self
            .requests
            .insert(request.request_id.clone(), Arc::clone(&request));
        if before != Some(request) {
            self.show(run);
        }
    }

    /// The request `id` went on to `phase`.
    pub(crate) fn went_on(&mut self, run: &CrawlRun, id: &str, phase: InFlightPhase) {
        let Some(request) = self.requests.get_mut(id) else {
            return;
        };
        if request.phase != phase {
            Arc::make_mut(request).phase = phase;
            self.show(run);
        }
    }

    /// A page of the request `id`'s handler began to wait for a navigation
    /// gate's permit, optionally naming `wait` (reason and setting): returns
    /// the wait ID to pass back to [`Self::permit_wait_ended`].
    pub(crate) fn permit_wait_began(
        &mut self,
        run: &CrawlRun,
        id: &str,
        wait: Option<InFlightWait>,
    ) -> u64 {
        self.next_wait_id = self.next_wait_id.wrapping_add(1);
        let wait_id = self.next_wait_id;
        self.permit_waits
            .entry(id.to_owned())
            .or_default()
            .insert(wait_id, wait);
        self.sync_permit_wait(run, id);
        wait_id
    }

    /// A wait [`InFlight::permit_wait_began`] counted ended.
    pub(crate) fn permit_wait_ended(&mut self, run: &CrawlRun, id: &str, wait_id: u64) {
        let empty = self.permit_waits.get_mut(id).is_some_and(|waits| {
            waits.remove(&wait_id);
            waits.is_empty()
        });
        if empty {
            self.permit_waits.remove(id);
        }
        self.sync_permit_wait(run, id);
    }

    /// Updates `id`'s phase and `waiting` reason/setting from its active
    /// permit waits, publishing only when either field changed.
    fn sync_permit_wait(&mut self, run: &CrawlRun, id: &str) {
        let (phase, waiting) = match self.permit_waits.get(id) {
            Some(waits) if !waits.is_empty() => {
                let detail = waits.values().rev().find_map(Clone::clone);
                (InFlightPhase::WaitingForPermit, detail)
            }
            _ => {
                let next = if self.admission_waits.contains_key(id) {
                    InFlightPhase::WaitingForAdmission
                } else {
                    InFlightPhase::Handling
                };
                (next, None)
            }
        };
        let Some(request) = self.requests.get_mut(id) else {
            return;
        };
        if request.phase != phase || request.waiting != waiting {
            let entry = Arc::make_mut(request);
            entry.phase = phase;
            entry.waiting = waiting;
            self.show(run);
        }
    }

    /// A page of the request `id`'s handler began waiting for the Resource
    /// governor's admission for `kind` (ADR 0040): `run.progress` shows
    /// `waiting_for_admission` while the lease keeps running.
    pub(crate) fn admission_wait_began(
        &mut self,
        run: &CrawlRun,
        id: &str,
        kind: goodfetch_protocol::governor::WorkKind,
    ) {
        let entry = self
            .admission_waits
            .entry(id.to_owned())
            .or_insert((0, kind));
        entry.0 += 1;
        entry.1 = kind;
        self.went_on(run, id, InFlightPhase::WaitingForAdmission);
    }

    /// A wait [`InFlight::admission_wait_began`] counted ended; if `expired`
    /// is true, remembers `kind` so `handler_lost` details name the wait.
    pub(crate) fn admission_wait_ended(
        &mut self,
        run: &CrawlRun,
        id: &str,
        kind: goodfetch_protocol::governor::WorkKind,
        expired: bool,
    ) {
        if expired {
            self.expired_in_admission_wait.insert(id.to_owned(), kind);
        }
        let left = self.admission_waits.get_mut(id).map(|(waits, _)| {
            *waits = waits.saturating_sub(1);
            *waits
        });
        if left == Some(0) {
            self.admission_waits.remove(id);
            let next = if self.permit_waits.contains_key(id) {
                InFlightPhase::WaitingForPermit
            } else {
                InFlightPhase::Handling
            };
            self.went_on(run, id, next);
        }
    }

    /// Whether request `id` is currently waiting for governor admission or its
    /// lease expired during one, consuming any recorded expired wait.
    pub(crate) fn take_admission_wait_loss(
        &mut self,
        id: &str,
    ) -> Option<goodfetch_protocol::governor::WorkKind> {
        self.admission_waits
            .get(id)
            .map(|(_, kind)| *kind)
            .or_else(|| self.expired_in_admission_wait.remove(id))
    }

    /// Updates the delivery loop's non-`session` wait groups and undrawn
    /// domains, merging any attempts currently awaiting a newly opened or
    /// replacement Session into the `session` wait group (ADR 0102; #1145).
    pub(crate) fn show_waits(
        &mut self,
        run: &CrawlRun,
        other_waits: BTreeMap<&'static str, WaitGroup>,
        undrawn_domains: Vec<String>,
    ) {
        self.other_waits = other_waits;
        self.undrawn_domains = undrawn_domains;
        self.publish_waits(run);
    }

    /// The attempt `id` for `domain_key` began waiting for a newly opened or
    /// replacement Session to open (ADR 0102; #1145).
    pub(crate) fn session_open_began(&mut self, run: &CrawlRun, id: &str, domain_key: &str) {
        self.opening_sessions
            .insert(id.to_owned(), domain_key.to_owned());
        self.publish_waits(run);
    }

    /// The attempt `id` finished waiting for its Session to open.
    pub(crate) fn session_open_ended(&mut self, run: &CrawlRun, id: &str) {
        if self.opening_sessions.remove(id).is_some() {
            self.publish_waits(run);
        }
    }

    /// Publishes the merged `waiting` groups (`other_waits` plus `session`
    /// from `undrawn_domains` and `opening_sessions`) to `run.progress`.
    fn publish_waits(&self, run: &CrawlRun) {
        let mut groups = self.other_waits.clone();
        let mut waiting_for_session = self.undrawn_domains.clone();
        waiting_for_session.extend(self.opening_sessions.values().cloned());
        if let Some(group) = session_wait_group(&waiting_for_session) {
            groups.insert(SESSION, group);
        }
        let waiting: Vec<WaitGroup> = groups.into_values().collect();
        run.progress().set_part(WAITING, encoded!(&waiting));
    }

    /// The requests `ended` ended, their outcomes written, and the
    /// crawl's Run state counts its requests by state as `counted`: one
    /// change of the Run's progress, so no value shows a request both in
    /// flight and ended, or neither.
    pub(crate) fn settled<'a>(
        &mut self,
        run: &CrawlRun,
        ended: impl IntoIterator<Item = &'a str>,
        counted: Arc<Tally>,
    ) {
        let mut changed = false;
        let mut cleared_session_wait = false;
        for id in ended {
            self.permit_waits.remove(id);
            self.admission_waits.remove(id);
            self.expired_in_admission_wait.remove(id);
            self.paused.clear(id);
            cleared_session_wait |= self.opening_sessions.remove(id).is_some();
            changed |= self.requests.remove(id).is_some();
        }
        if cleared_session_wait {
            self.publish_waits(run);
        }
        let same = self
            .counted
            .as_ref()
            .is_some_and(|shown| Arc::ptr_eq(shown, &counted));
        if changed || !same {
            self.counted = Some(counted);
            self.show(run);
        }
    }

    /// Tells the Run's progress that the requests in flight changed, and
    /// hands it those there are now, unencoded.
    fn show(&self, run: &CrawlRun) {
        run.progress().set_typed_part(
            IN_FLIGHT,
            TypedPart::new(InFlightPart {
                requests: self.requests.values().cloned().collect(),
                paused: self.paused.clone(),
                counted: self.counted.clone(),
                work: run.identity().metrics().counted_work().clone(),
            }),
        );
    }
}

/// The typed `inFlight` part of a value of the Run's progress: the
/// requests in flight at one change of them, by work item ID, which the
/// value holds until a reader takes it, with the crawl's requests by
/// state as its Run state counted them at that change.
#[derive(Debug)]
struct InFlightPart {
    requests: Vec<Arc<InFlightRequest>>,
    /// Live Human pause counts shared with [`InFlight`] and `HandlerLease`.
    paused: PausedRequests,
    /// None until the crawl's Run state opened.
    counted: Option<Arc<Tally>>,
    /// Where each serialization of them counts.
    work: CountedWork,
}

impl InFlightPart {
    /// Those of its requests that `keep` keeps, in their order, and the
    /// JSON value of `inFlight` that lists them: the one serialization of
    /// the requests in flight a value read costs.
    fn listed(
        &self,
        mut keep: impl FnMut(&InFlightRequest) -> bool,
    ) -> (Vec<&InFlightRequest>, Value) {
        let kept: Vec<&InFlightRequest> = self
            .requests
            .iter()
            .map(Arc::as_ref)
            .filter(|request| keep(request))
            .collect();
        self.work.count(Row::InFlightSerializations);
        let listed = encoded!(&kept);
        (kept, listed)
    }
}

impl PartValue for InFlightPart {
    fn encoded(&self) -> Value {
        self.listed(|_| true).1
    }
}

/// The crawl's part of its Run's progress: `requests`, its requests by
/// state, which of them are in flight, and its `sitemaps`.
///
/// A live crawl's come from its Run state, with no read of the run file
/// (#2167): the requests in flight and the counts are those of one change
/// the delivery showed, so a value is one moment of the crawl. A request
/// leased that `inFlight` does not show yet is counted pending, as it was
/// a moment before, and one whose attempt ended stays in flight until its
/// outcome is written and counted.
///
/// Where no Run state gives the counts, for a Run no engine works, a
/// crawl that has not opened its Run state yet and a Run's last value,
/// they are read from committed state. The live parts were then taken at
/// another moment than the committed state, so the committed state decides
/// which requests are in flight: `inFlight` keeps those it leases at the
/// same attempt, split by phase in `requests`, and `concurrency` counts
/// their handlers.
pub(crate) struct CrawlProgress;

/// How many requests `count` is, as a progress shows it.
fn shown(count: usize) -> u64 {
    u64::try_from(count).unwrap_or(u64::MAX)
}

/// Puts in `progress` the crawl's requests by state, `counted` with those
/// `in_flight` split by phase (counting active Human pauses from `paused`
/// while `!progress.last`), `inFlight` as `listed` lists them,
/// `concurrency`'s handlers, and its `sitemaps`, when it has any.
fn put(
    progress: &mut RunProgress,
    (in_flight, listed): (&[&InFlightRequest], Value),
    paused: Option<&PausedRequests>,
    mut counted: RequestProgress,
    sitemaps: &[SitemapReport],
    sources: &[SourceReport],
) {
    let (fetching, handling, in_human_pause) = match paused {
        Some(paused) if !progress.last => paused.split_in_flight(in_flight),
        _ => {
            let fetching = in_flight
                .iter()
                .filter(|request| request.phase == InFlightPhase::Fetching)
                .count();
            (fetching, in_flight.len() - fetching, 0)
        }
    };
    let handlers = in_flight.len();
    if let Some(concurrency) = progress.kind_parts.get_mut(CONCURRENCY) {
        concurrency["handlers"] = Value::from(shown(handlers));
    }
    progress.kind_parts.insert(IN_FLIGHT.to_owned(), listed);
    counted.fetching = shown(fetching);
    counted.handling = shown(handling);
    counted.in_human_pause = shown(in_human_pause);
    progress
        .kind_parts
        .insert(REQUESTS.to_owned(), encoded!(&counted));
    if !sitemaps.is_empty() {
        progress
            .kind_parts
            .insert(SITEMAPS.to_owned(), encoded!(sitemaps));
    }
    if !sources.is_empty() {
        progress
            .kind_parts
            .insert(SOURCES.to_owned(), encoded!(sources));
    }
}

impl CrawlProgress {
    /// Fills a live crawl's part of `progress` from `part`, the requests
    /// in flight and the counts of its Run state at one change, with no
    /// read of the run file; answers whether `part` held the counts.
    fn fill_live(part: &InFlightPart, progress: &mut RunProgress) -> bool {
        let Some(counted) = &part.counted else {
            return false;
        };
        let (in_flight, listed) = part.listed(|_| true);
        let (requests, sitemaps, sources) = counted.progress_snapshot(in_flight.len());
        put(
            progress,
            (&in_flight, listed),
            Some(&part.paused),
            requests,
            sitemaps,
            sources,
        );
        true
    }

    /// Fills `progress` from committed SQLite state when no live `Tally` is
    /// available or when `progress.last` is set, still using `live` (when
    /// present) to filter in-flight requests and count `in_human_pause` while
    /// `!progress.last`.
    fn fill_committed(
        connection: &Connection,
        live: Option<&InFlightPart>,
        progress: &mut RunProgress,
    ) -> rusqlite::Result<()> {
        if !run_row::is_of_kind(connection, RunKind::Crawl)? {
            return Ok(());
        }
        let (ended, _) = crate::report::ended(connection)?;
        let (pending, leased) = work_items::pending_and_leased(connection)?;
        let (in_flight, listed) = live.map_or_else(
            || (Vec::new(), Value::Array(Vec::new())),
            |part| {
                part.listed(|request| {
                    leased.contains(&(request.request_id.clone(), request.attempt))
                })
            },
        );
        let starting = leased.len() - in_flight.len();
        let requests = RequestProgress {
            pending: pending + shown(starting),
            fetching: 0,
            handling: 0,
            in_human_pause: 0,
            succeeded: ended.succeeded,
            failed: ended.failed,
            skipped: ended.skipped,
            blocked: ended.blocked,
            unchanged: ended.unchanged,
            gone: ended.gone,
            by_skip_reason: ended.by_skip_reason,
            by_error_code: ended.by_error_code,
            by_block_cause: ended.by_block_cause,
        };
        let sitemaps = goodfetch_frontier::sitemap::reports(connection)?;
        let sources = goodfetch_frontier::syndication::reports(connection)?;
        put(
            progress,
            (&in_flight, listed),
            live.map(|part| &part.paused),
            requests,
            &sitemaps,
            &sources,
        );
        Ok(())
    }
}

impl ProgressPart for CrawlProgress {
    fn fill(
        &self,
        connection: &Connection,
        typed: &TypedParts,
        progress: &mut RunProgress,
    ) -> rusqlite::Result<()> {
        let live = typed
            .get(IN_FLIGHT)
            .and_then(TypedPart::value::<InFlightPart>);
        if let Some(part) = live
            && !progress.last
            && Self::fill_live(part, progress)
        {
            return Ok(());
        }
        Self::fill_committed(connection, live, progress)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Leased requests waiting for a Session of the pool report the `session`
    /// waiting reason in `run.progress()`, counting every waiting request and
    /// capping listed domains at [`HELD_DOMAINS`] (ADR 0102; #1145).
    ///
    /// Covers: story:8-225
    #[test]
    fn session_wait_group_reports_session_reason_and_bounds_domains() {
        assert_eq!(session_wait_group(&[]), None);

        let waiting = vec![
            "b.test".to_owned(),
            "a.test".to_owned(),
            "b.test".to_owned(),
        ];
        let group = session_wait_group(&waiting).expect("non-empty waits emit a session group");
        assert_eq!(
            group,
            WaitGroup {
                reason: SESSION.to_owned(),
                count: 3,
                domains: vec![
                    HeldDomain {
                        domain: "a.test".to_owned(),
                        next_admitted_at: None,
                    },
                    HeldDomain {
                        domain: "b.test".to_owned(),
                        next_admitted_at: None,
                    },
                ],
                more_domains: 0,
                setting: None,
            }
        );

        let many: Vec<String> = (0..HELD_DOMAINS + 3)
            .map(|i| format!("d{i:02}.test"))
            .collect();
        let capped = session_wait_group(&many).expect("capped group");
        assert_eq!(
            (
                capped.reason.as_str(),
                capped.count,
                capped.domains.len(),
                capped.more_domains,
            ),
            (SESSION, (HELD_DOMAINS + 3) as u64, HELD_DOMAINS, 3)
        );
    }

    fn sample_in_flight(id: &str, phase: InFlightPhase) -> InFlightRequest {
        InFlightRequest {
            request_id: id.to_owned(),
            url: format!("https://example.test/{id}"),
            attempt: 1,
            phase,
            tier: None,
            started_at: SystemTime::UNIX_EPOCH,
            waiting: None,
        }
    }

    fn blank_progress(last: bool) -> RunProgress {
        RunProgress {
            run_id: goodfetch_protocol::run::RunId::parse("run-1").expect("valid run id"),
            run_instance: None,
            position: 1,
            at: SystemTime::UNIX_EPOCH,
            lifecycle: goodfetch_protocol::run::Lifecycle::Running,
            writer: goodfetch_protocol::run::RunWriter::Live,
            epoch: 1,
            checkpoint_at: None,
            pauses: Vec::new(),
            message: None,
            storage: None,
            warning: None,
            stop_reason: None,
            last,
            raw_cdp_attaches: Vec::new(),
            kind_parts: serde_json::Map::new(),
        }
    }

    fn blank_counts(pending: u64) -> RequestProgress {
        RequestProgress {
            pending,
            fetching: 0,
            handling: 0,
            in_human_pause: 0,
            succeeded: 0,
            failed: 0,
            skipped: 0,
            blocked: 0,
            unchanged: 0,
            gone: 0,
            by_skip_reason: Vec::new(),
            by_error_code: Vec::new(),
            by_block_cause: Vec::new(),
        }
    }

    fn read_requests(progress: &RunProgress) -> RequestProgress {
        serde_json::from_value(progress.kind_parts[REQUESTS].clone())
            .expect("requests part decodes")
    }

    /// `PausedRequests` and `put()` count each paused in-flight request once
    /// in `in_human_pause`, exclude it from both `fetching` and `handling`,
    /// tolerate stale `leave` after `clear`, and report `0` when
    /// `progress.last` is true (ADRs 0092 and 0102).
    #[test]
    fn paused_requests_splits_in_flight_dedups_and_zeroes_on_last() {
        let paused = PausedRequests::default();
        let r1 = sample_in_flight("req-1", InFlightPhase::Fetching);
        let r2 = sample_in_flight("req-2", InFlightPhase::Fetching);
        let r3 = sample_in_flight("req-3", InFlightPhase::Handling);
        let items = [&r1, &r2, &r3];

        let eval = |last: bool| {
            let mut progress = blank_progress(last);
            put(
                &mut progress,
                (&items, Value::Array(Vec::new())),
                Some(&paused),
                blank_counts(4),
                &[],
                &[],
            );
            let req = read_requests(&progress);
            (req.fetching, req.handling, req.in_human_pause)
        };

        assert_eq!(eval(false), (2, 1, 0));

        // Paused Fetching item leaves `fetching` and moves to `in_human_pause`.
        let r1_a = paused.enter("req-1");
        assert_eq!(eval(false), (1, 1, 1));

        // Multiple pauses on the same request ID count once.
        let r1_b = paused.enter("req-1");
        assert_eq!(eval(false), (1, 1, 1));

        // Paused Handling item leaves `handling` and moves to `in_human_pause`.
        let r3_a = paused.enter("req-3");
        assert_eq!(eval(false), (1, 0, 2));

        // Leaving one of req-1's two pauses keeps it paused until the second leaves.
        paused.leave("req-1", r1_a);
        assert_eq!(eval(false), (1, 0, 2));
        paused.leave("req-1", r1_b);
        assert_eq!(eval(false), (2, 0, 1));

        // `clear` removes req-3; a later stale `leave` must not underflow.
        paused.clear("req-3");
        assert_eq!(eval(false), (2, 1, 0));
        paused.leave("req-3", r3_a);
        let _r2_a = paused.enter("req-2");
        assert_eq!(eval(false), (1, 1, 1));

        // Final progress snapshots always report `in_human_pause: 0`.
        assert_eq!(eval(true), (2, 1, 0));
    }

    /// A late `PauseWaitGuard::drop` from an earlier settled attempt (`t1`)
    /// must not clobber a retry's live Human pause (`t2`) on the same
    /// `request_id`, and dropping `t2` twice must not underflow.
    #[test]
    fn stale_attempt_leave_after_clear_does_not_clobber_retry_pause() {
        let paused = PausedRequests::default();
        let req = sample_in_flight("req-1", InFlightPhase::Handling);

        let t1 = paused.enter("req-1");
        assert_eq!(paused.split_in_flight(&[&req]), (0, 0, 1));

        paused.clear("req-1");
        assert_eq!(paused.split_in_flight(&[&req]), (0, 1, 0));

        let t2 = paused.enter("req-1");
        assert_ne!(t1, t2);
        assert_eq!(paused.split_in_flight(&[&req]), (0, 0, 1));

        // Stale Attempt 1 drop must leave Attempt 2's live pause intact.
        paused.leave("req-1", t1);
        assert_eq!(paused.split_in_flight(&[&req]), (0, 0, 1));

        // Attempt 2's own leave clears the pause; duplicate leave is a no-op.
        paused.leave("req-1", t2);
        assert_eq!(paused.split_in_flight(&[&req]), (0, 1, 0));
        paused.leave("req-1", t2);
        assert_eq!(paused.split_in_flight(&[&req]), (0, 1, 0));
    }

    /// The committed fallback in `CrawlProgress::fill` counts `in_human_pause`
    /// from the live `InFlightPart` while `!progress.last` and reports `0` on
    /// final (`progress.last == true`) snapshots.
    #[test]
    fn committed_fallback_counts_in_human_pause_only_when_not_last() {
        #[expect(
            clippy::disallowed_methods,
            reason = "unit test opens in-memory SQLite fixture"
        )]
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        conn.execute_batch("CREATE TABLE run (kind TEXT NOT NULL);")
            .expect("create run table");
        let schema_tables = [
            work_items::TABLES,
            goodfetch_frontier::sitemap::TABLES,
            goodfetch_frontier::syndication::TABLES,
        ];
        for stmt in schema_tables.iter().flat_map(|tables| tables.statements) {
            conn.execute_batch(stmt).expect("create table");
        }
        conn.prepare_cached("INSERT INTO run (kind) VALUES ('crawl')")
            .expect("prepare insert run row")
            .execute([])
            .expect("insert run row");
        conn.prepare_cached(
            "INSERT INTO work_items
                 (id, position, url, method, label, depth, status, attempts, retried_from, lease_epoch, domain_key, priority)
             VALUES
                 ('req-1', 1, 'https://example.test/1', 'GET', 'page', 0, 'leased', 1, 0, 1, 'example.test', 0)",
        )
        .expect("prepare insert leased work item")
        .execute([])
        .expect("insert leased work item");

        let paused = PausedRequests::default();
        let _token = paused.enter("req-1");
        let part = InFlightPart {
            requests: vec![Arc::new(sample_in_flight("req-1", InFlightPhase::Fetching))],
            paused,
            counted: None,
            work: CountedWork::default(),
        };

        let mut live = blank_progress(false);
        CrawlProgress::fill_committed(&conn, Some(&part), &mut live).expect("fill live fallback");
        let live_req = read_requests(&live);
        assert_eq!(
            (
                live_req.fetching,
                live_req.handling,
                live_req.in_human_pause
            ),
            (0, 0, 1)
        );

        let mut last = blank_progress(true);
        CrawlProgress::fill_committed(&conn, Some(&part), &mut last).expect("fill last fallback");
        let last_req = read_requests(&last);
        assert_eq!(
            (
                last_req.fetching,
                last_req.handling,
                last_req.in_human_pause
            ),
            (1, 0, 0)
        );
    }
}
