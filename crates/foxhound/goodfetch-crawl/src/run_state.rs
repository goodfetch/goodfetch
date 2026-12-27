//! The crawl's Run state (ADR 0142): what a running crawl decides from,
//! held in memory and owned by one actor, the delivery loop, which is its
//! only caller, so nothing here sits under a lock.
//!
//! A lease waits for no write (#2168): each work item's row is the one
//! the crawl kept of a change the run file's readers may not see yet, a
//! retry or a work item an attempt added, else one read on a reader, or,
//! at a level that batches attempts, from every pending work item held
//! whole while they fit within the Run's memory budget, which reads
//! nothing (#2169; [`kept`]); the draw runs here, in memory, on it; and its claim is a writer's job the
//! loop queues and does not wait for, which leases only a work item still
//! as its row was read, and before which no later job runs. The crawl
//! keeps each work item it leased out of the pending ones it reads until
//! its attempt settles, and each one that ended or was merged until a
//! read sees that change. What a draw changes is written as rows the next
//! time the loop queues a job, a lease's or an outcome's, and once more
//! when the crawl has nothing left to lease, so a draw adds no job of its
//! own and the file follows memory by one job at most.
//!
//! It also owns ADR 0140's F3 whole (#2167): every admission, the writes
//! that claim work items and those that end their attempts go through it.
//! The visited set and the pending work items are still the run file's, so
//! those operations are jobs of the Run's run-state writer, each queued by
//! the loop in its own order ([`Stored`]); #2168 and #2169 move what they
//! read into memory behind the same operations. Every other task reaches
//! it over the loop's one mailbox ([`Asking`]) and queues none of these
//! jobs with the writer itself. Its operations name no run file's type,
//! and fail with [`StateError`]. One job of a running crawl is not its
//! own yet and stays with the page's task that queues it: a handler
//! attempt's lesson to the Frontier (#2169).
//!
//! It counts the crawl's requests by state ([`Tally`]): read once from
//! the run file as the crawl opens, then counted from what each job
//! answers that it changed, so a live crawl's progress is built from this
//! state and reads no count from the run file (#2167).
//!
//! Size: one concern, the single actor owning ADR 0140's F3 Run state
//! (pending leases, Session draws, tier choices, admission, attempt outcomes,
//! Partition handoff seals, tally and Continuous revisit scheduling) with its
//! sub-structures already split into sibling modules (`asks`, `kept`,
//! `revisits`, `stored`, `tally`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures_util::FutureExt as _;
use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;

use goodfetch_engine::admission::{Admission, Journal, Placement, Waiting};
use goodfetch_engine::governor::RunShare;
use goodfetch_engine::ledger::{ChargeError, RunCharging, UnjournaledCharges};
use goodfetch_engine::local_addresses::{SessionAddresses, Unavailable};
use goodfetch_engine::run_state::{BatchRows, BatchWriter, RunStateError};
use goodfetch_engine::runs::CompletenessReason;
use goodfetch_fetch_tier::{
    AttemptBytes, Choosing, HeldPlace, HttpFrom, PendingBytes, PooledSession, RunTier, TierChoice,
};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::session_pool::ServingSession;
use goodfetch_protocol::governor::WorkKind;
use goodfetch_protocol::page::SessionId;
use goodfetch_session_pool::{
    Changes, Effect, PoolKey, PoolNotices, PoolSettings, SendsFrom, SessionPool, SettleOutcome,
    Wanted,
};
use rusqlite::Connection;
use serde_json::Value;

use crate::attempt_outcome::{self, Ended, Ending, Outcome};
use crate::hooks::Hooks;
use crate::labels;
use crate::tier_choice::{
    AttemptPlan, ForcedOutcome, ForcedWallTest, Sampled, TierChoices, Unit, Weighed,
};
use crate::tier_race::Latencies;
use crate::work_items::{
    self, Again, AttemptKey, Changed, Claiming, Failure, Leased, Unsuccessful,
};
use goodfetch_frontier::LANE_SOURCE;
use goodfetch_frontier::queue_position::PendingBound;
use goodfetch_frontier::revisit::{DueEntry, RevisitRow, ScheduledRevisit};
use kept::{Kept, Leasing};
use revisits::RevisitTracker;

pub(crate) mod admission;
mod asks;
mod budget;
mod kept;
mod revisits;
mod stored;
mod tally;
pub(crate) mod teacher;

pub(crate) use asks::{
    Ask, Asked, Asking, Escalated, LendPhase, Message, PartitionCommand, PermitAsk, Question,
    mailbox,
};
use budget::AnalysisBudget;
pub(crate) use stored::{Opening, QueuedEnd, Ran, Stored, Unkeyed, Within};
pub(crate) use tally::Tally;

/// Whether the Run's pending-analysis byte budget admits the next dispatch
/// turn, holds it until pending bytes decrease, or detected a concurrent
/// release during wake arming and asks the loop to re-check immediately
/// (spec #2194).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnalysisAdmission {
    /// Budget admits dispatch (or dispatch is currently gated on something
    /// else); any pending wake flag has been disarmed.
    Allowed,
    /// Budget cannot admit the next attempt; the wake flag is armed and the
    /// caller should wait on [`RunState::wait_for_analysis_budget`].
    Held,
    /// Pending bytes dropped between the initial check and arming the wake;
    /// the wake flag has been disarmed and the caller should loop immediately
    /// to attempt dispatch.
    RetryCheck,
}

/// Why the crawl's Run state did not take an operation.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StateError {
    /// The crawl ended: no loop owns its Run state any more.
    #[error("the crawl ended, so nothing takes its Run state's operations")]
    Closed,
    /// The run file did not take a write or give a read.
    #[error(transparent)]
    RunFile(#[from] RunStateError),
    /// A claim's charges were refused or could not be journaled.
    #[error(transparent)]
    Charge(#[from] ChargeError),
}

impl StateError {
    /// The same as the run file's own error, for a seam that speaks it:
    /// what is no run file's error reads as its writer closed.
    pub(crate) fn run_file(self) -> RunStateError {
        match self {
            Self::RunFile(error) | Self::Charge(ChargeError::State(error)) => error,
            Self::Closed | Self::Charge(_) => RunStateError::Closed,
        }
    }
}

/// The local addresses a Session drawn from the pool holds: `None`
/// without `egress.local_addresses` (ADR 0044).
pub(crate) type Local = Option<Result<SessionAddresses, Unavailable>>;

/// How an attempt's tier is chosen, settled as its Session is drawn.
pub(crate) enum Chosen {
    /// On this plan.
    Planned(AttemptPlan),
    /// As a race, unless its Label on its domain, which learned this plan,
    /// is due a sample, which it then takes.
    Racing(AttemptPlan),
}

/// A pinned browser cannot rotate, even when lending bars automatic reuse.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum PoolStatus {
    #[default]
    Ordinary,
    Exempt,
    Reserved,
}

/// A Session drawn from the pool for an attempt, as it runs in the
/// browser, with its local addresses.
pub(crate) struct DrawnSession {
    pub(crate) session: ServingSession,
    pub(crate) in_browser: PooledSession,
    pub(crate) local: Local,
    /// The client it sends from.
    pub(crate) sends_from: SendsFrom,
    pub(crate) status: PoolStatus,
    /// Whether this Session's pool holds a login (from `session.source`,
    /// `session.pool.sources`, or a Label's `login` step).
    pub(crate) holds_login: bool,
}

/// A work item leased, with the Session drawn for its attempt, how its
/// tier is chosen, and, for a sample whose `http` run is sent from the
/// transport (`fetch.http_from`), or a race whose first request is
/// (#2421), the Session drawn for that run or request, which shares
/// nothing with the first.
pub(crate) struct Drawn {
    pub(crate) leased: Leased,
    pub(crate) session: DrawnSession,
    pub(crate) chosen: Chosen,
    pub(crate) transport: Option<DrawnSession>,
    /// The Session whose own transport reads the site files the attempt
    /// reads, robots.txt and the AI-use signal files, when neither of the
    /// others sends from one (#2422), of the Run's pool when the attempt's
    /// pool holds a login (#2418); none when its pool has no room for one
    /// and none is open, and the attempt's Session reads them from its own
    /// transport, which never happens to a pool that holds a login.
    pub(crate) site_files: Option<DrawnSession>,
    /// Per-attempt byte ledger (holding the upfront `all_bodies` reservation
    /// when `crawl.analysis.budget_scope` is `all_bodies`, or an unreserved
    /// ledger under `waiting`; spec #2194).
    pub(crate) attempt_bytes: goodfetch_fetch_tier::AttemptBytes,
}

/// What the Run's settings say of a draw, resolved as the Run opened, and
/// the Run's wall clock as the draw's lease was asked.
pub(crate) struct Drawing<'a> {
    pub(crate) labels: &'a labels::Declared,
    pub(crate) settings: PoolSettings,
    pub(crate) run_tier: RunTier,
    /// The Run's `fetch.http_from`, which a Label's own setting overrides.
    pub(crate) http_from: HttpFrom,
    /// How forced non-browser tiers run their one-shot consent wall probe
    /// (ADR 0048; issue 1638).
    pub(crate) wall_test: ForcedWallTest,
    pub(crate) races: bool,
    /// The Run's Hooks in code: a Label a navigation or after-response Hook
    /// reaches never races ([`Hooks::lets_race`]).
    pub(crate) hooks: &'a Hooks,
    /// Whether the Run's crawl requests read site files, robots.txt or the
    /// AI-use signal files, and the Run has a transport to read them with.
    pub(crate) reads_site_files: bool,
    /// The wall clock, and in milliseconds since the Unix epoch.
    pub(crate) wall: (SystemTime, u64),
    /// The Run's share of the Resource governor, which a draw tries for a
    /// browser-page place before it opens a Session of the browser client
    /// (#2178).
    pub(crate) places: &'a RunShare,
}

/// A work item leased whose Session is still to be drawn: its pool, how
/// its tier is chosen, and the clients its draw wants.
struct Planned {
    leased: Leased,
    key: PoolKey,
    chosen: Chosen,
    sends_from: SendsFrom,
    /// Whether a Session of the transport is drawn beside it (#2421).
    from_transport: bool,
}

/// The tier choices whose count of requests served moved since the run
/// file last heard of them, by Label and domain key: the latest of each.
#[derive(Default)]
pub(crate) struct Counted(BTreeMap<(String, String), Unit>);

impl Counted {
    /// Whether none moved.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl BatchRows for Counted {
    fn write(self, writer: &BatchWriter<'_>) -> rusqlite::Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        let mut record = writer.statement(crate::tier_choice::RECORD)?;
        for ((label, domain_key), unit) in self.0 {
            record.write((label, domain_key, crate::tier_choice::encoded(&unit)))?;
        }
        Ok(())
    }
}

/// What the Run's Labels learned under `auto`, with the counts the run
/// file has not heard of yet.
#[derive(Default)]
pub(crate) struct Learned {
    choices: TierChoices,
    /// The choices that counted a request since the run file last heard
    /// of them.
    counted: Counted,
}

impl Learned {
    /// What a crawl that learned `choices` goes on from.
    pub(crate) fn from(choices: TierChoices) -> Self {
        Self {
            choices,
            counted: Counted::default(),
        }
    }

    /// How an attempt of a request of `label` at `url` on `domain_key`,
    /// its HTTP sent as `http_from` says, runs at `now` (milliseconds since
    /// the Unix epoch). A choice whose count of requests served moved is
    /// kept for the run file, so a resumed crawl goes on counting toward
    /// its refresh.
    pub(crate) fn serve(
        &mut self,
        label: &str,
        domain_key: &str,
        url: &str,
        (http_from, now): (HttpFrom, u64),
    ) -> AttemptPlan {
        let (plan, unit) = self
            .choices
            .serve_attempt(label, domain_key, url, http_from, now);
        if let Some(unit) = unit {
            self.counted
                .0
                .insert((label.to_owned(), domain_key.to_owned()), unit.clone());
        }
        plan
    }

    /// Whether `label` on `domain_key` learned to keep Filter-list blocking
    /// off (ADR 0047; issue 1637).
    pub(crate) fn blocking_off(&self, label: &str, domain_key: &str) -> bool {
        self.choices.blocking_off(label, domain_key)
    }

    /// How an attempt of `label` on `domain_key` runs under a forced tier.
    pub(crate) fn serve_forced(
        &self,
        label: &str,
        domain_key: &str,
        choice: TierChoice,
        wall_test: ForcedWallTest,
    ) -> AttemptPlan {
        self.choices
            .serve_forced(label, domain_key, choice, wall_test)
    }

    /// Records the outcome of a forced tier's one-shot browser sample.
    pub(crate) fn record_forced(
        &mut self,
        label: &str,
        domain_key: &str,
        outcome: ForcedOutcome,
    ) -> Unit {
        let unit = self
            .choices
            .record_forced(label, domain_key, outcome)
            .clone();
        self.counted
            .0
            .remove(&(label.to_owned(), domain_key.to_owned()));
        unit
    }

    /// Takes the sample `sampled`, as the weighing judged its runs at
    /// `now` and whether it needed Filter-list blocking off (`blocking_off`);
    /// answers what its Label on its domain now learned, which its
    /// attempt's outcome writes into the run file in place of any count
    /// kept for it.
    pub(crate) fn classify(
        &mut self,
        sampled: &Sampled,
        weighed: Weighed,
        blocking_off: bool,
        now: u64,
    ) -> Unit {
        let unit = self
            .choices
            .classify(sampled, weighed, blocking_off, now)
            .clone();
        self.counted
            .0
            .remove(&(sampled.label.clone(), sampled.domain_key.clone()));
        unit
    }

    /// Samples `label` on `domain_key` again at once, its transport having
    /// been refused (#2419); answers the unit its choice was dropped for,
    /// which its attempt's outcome writes into the run file in place of
    /// any count kept for it.
    pub(crate) fn invalidate(&mut self, label: &str, domain_key: &str) -> Option<Unit> {
        let unit = self.choices.invalidate(label, domain_key).cloned();
        if unit.is_some() {
            self.counted
                .0
                .remove(&(label.to_owned(), domain_key.to_owned()));
        }
        unit
    }

    /// The choices that counted a request since the last call, for the
    /// run file.
    pub(crate) fn counted(&mut self) -> Counted {
        std::mem::take(&mut self.counted)
    }
}

/// Limit the merged candidates of each queue, then restore domain turn
/// order when refilling all domains together.
fn in_queue_order(mut waiting: Vec<Waiting>, bound: PendingBound, in_order: bool) -> Vec<Waiting> {
    let rank = |waiting: &Waiting| {
        (
            std::cmp::Reverse(waiting.forefront.then_some(waiting.order)),
            std::cmp::Reverse(waiting.priority),
            waiting.order,
        )
    };
    waiting.sort_by(|a, b| a.key.cmp(&b.key).then_with(|| rank(a).cmp(&rank(b))));
    let separate = matches!(bound, PendingBound::PerLane(_));
    let mut key = String::new();
    let mut taken = [0; 2];
    waiting.retain(|item| {
        if key != item.key {
            key.clone_from(&item.key);
            taken = [0; 2];
        }
        let lane = usize::from(separate && item.lane == LANE_SOURCE);
        taken[lane] += 1;
        taken[lane] <= bound.count()
    });
    if in_order {
        waiting.sort_by_key(|waiting| waiting.order);
    }
    waiting
}

/// Text retained by a pending or prepared lease. Count the ID in the
/// index, request, waiting item and queue position, plus the Payload.
fn lease_text_bytes(leased: &Leased) -> usize {
    let request = &leased.crawl_request;
    4 * request.id.len()
        + request.url.len()
        + request.label.len()
        + request.method.as_str().len()
        + leased.waiting.key.len()
        + request.body.as_ref().map_or(0, |body| body.bytes().len())
        + request.payload.as_ref().map_or(0, value_bytes)
}

fn value_bytes(value: &Value) -> usize {
    size_of::<Value>()
        + match value {
            Value::String(text) => text.len(),
            Value::Array(items) => items.iter().map(value_bytes).sum(),
            Value::Object(fields) => fields
                .iter()
                .map(|(name, value)| size_of::<String>() + name.len() + value_bytes(value))
                .sum(),
            Value::Null | Value::Bool(_) | Value::Number(_) => 0,
        }
}

/// The crawl's Run state, which its delivery loop owns.
pub(crate) struct RunState {
    pool: SessionPool,
    /// Browser holds, indexed by the exact attempt including its retry epoch.
    browser_holds: HashMap<AttemptKey<String>, SessionId>,
    pending_lends: BTreeMap<SessionId, PendingLend>,
    learned: Learned,
    latencies: Latencies,
    /// Its requests by state. Each value of the Run's progress shares the
    /// counts it was shown, so a change copies them once and no reader
    /// waits for the loop.
    tally: Arc<Tally>,
    stored: Stored,
    /// Its pending work items as the run file's readers may not see them
    /// yet, and every one whole while they fit within the Run's memory
    /// budget (#2169).
    kept: Kept,
    /// Continuous crawl revisit schedule (disabled on batch crawls, ADR 0139).
    revisits: RevisitTracker,
    /// The claims queued with the run-state writer whose answers the crawl
    /// has not heard yet: no page waits for one (#2168). Only `&mut self`
    /// reaches them, so their lock is never contended: it only lets a
    /// shared Run state cross threads.
    claims: crate::sync::AsyncMutex<FuturesUnordered<Claim>>,
    /// The work items leased whose request needs the browser and waits
    /// for a Session of the browser client to have room, or for a
    /// browser-page place, in the order they were leased (#2178).
    undrawn: VecDeque<Planned>,
    /// How many proxy-tier escalations/rotations each work item has used
    /// so far (spec #600), cleared once it succeeds or ends terminally.
    escalations: BTreeMap<String, usize>,
    /// Work items that already received one free sample-comparison
    /// re-admission after a transport refusal (#2419; ADR 0093; #1145).
    transport_refusals: BTreeSet<String>,
    /// Per-Run pending-analysis byte budget gating Lease issuance (spec #2194).
    analysis_budget: AnalysisBudget,
}

struct PendingLend {
    request: std::sync::Weak<asks::LendRequest>,
    /// Taken once the Session is exclusive, before binding begins.
    ready: Option<tokio::sync::oneshot::Sender<()>>,
}

/// The Sessions an ended attempt held, passed to [`RunState::settle_sessions`].
#[derive(Clone, Copy)]
pub(crate) struct AttemptSessions<'a> {
    pub(crate) session: &'a ServingSession,
    pub(crate) escalated: Option<&'a ServingSession>,
    pub(crate) transport: Option<&'a ServingSession>,
    pub(crate) site_files: Option<&'a ServingSession>,
    pub(crate) transport_answered: bool,
}

/// Cloneable handle for queueing attempt outcomes and lost-outcome fallbacks
/// from detached settlement futures without exposing [`Stored`].
#[derive(Clone)]
pub(crate) struct OutcomeWriter(Stored);

impl OutcomeWriter {
    /// Builds a [`attempt_outcome::DiscoveredFeeds`] bundle when feeds were
    /// discovered on a committed page.
    pub(crate) fn discovered_feeds(
        &self,
        feeds: Vec<String>,
        label: String,
    ) -> Option<attempt_outcome::DiscoveredFeeds> {
        self.0.discovered_feeds(feeds, label)
    }

    /// Builds an [`Ending::Source`] for a completed sitemap or syndication read.
    pub(crate) fn source_read(
        &self,
        attempt: AttemptKey<String>,
        document: attempt_outcome::SourceDocument,
        options: attempt_outcome::SourceReadOptions,
    ) -> Ending {
        self.0.source_read(attempt, document, options)
    }

    /// Queues an ended attempt's [`Outcome`] on the run-state writer.
    pub(crate) async fn end(&self, outcome: Outcome) -> QueuedEnd {
        self.0.end(outcome).await
    }

    /// Ends an attempt whose primary outcome job failed.
    pub(crate) async fn end_lost(
        &self,
        attempt: AttemptKey<String>,
        unsuccessful: Unsuccessful,
        ended_at: SystemTime,
    ) -> Result<Ran<(Ended, Changed)>, StateError> {
        self.0.end_lost(attempt, unsuccessful, ended_at).await
    }

    /// Commits acknowledged by the run-state writer so far.
    pub(crate) fn commits(&self) -> u64 {
        self.0.commits()
    }

    /// Whether the run-state writer's sync policy can prove durable batch
    /// consumption without forcing a flush.
    pub(crate) fn can_prove_durable_batch(&self) -> bool {
        self.0.can_prove_durable_batch()
    }
}

/// A claim queued with the run-state writer: answers the IDs it did not
/// lease.
pub(crate) type Claim = Pin<Box<dyn Future<Output = Result<Vec<String>, ChargeError>> + Send>>;

impl RunState {
    pub(crate) fn owned(
        pool: SessionPool,
        choices: TierChoices,
        (tally, whole, revisits): Opening,
        stored: Stored,
        owner: goodfetch_engine::sync::StateOwner,
    ) -> Self {
        Self {
            pool,
            browser_holds: HashMap::new(),
            pending_lends: BTreeMap::new(),
            learned: Learned::from(choices),
            latencies: Latencies::default(),
            tally: Arc::new(tally),
            stored,
            kept: Kept::new(whole),
            revisits: RevisitTracker::from_opened(revisits),
            claims: crate::sync::AsyncMutex::owned(FuturesUnordered::new(), owner),
            undrawn: VecDeque::new(),
            escalations: BTreeMap::new(),
            transport_refusals: BTreeSet::new(),
            analysis_budget: AnalysisBudget::unlimited(),
        }
    }

    /// Configures the Run's pending-analysis byte budget from `pending`.
    pub(crate) fn configure_analysis_budget(&mut self, pending: PendingBytes) {
        self.analysis_budget = AnalysisBudget::of(
            pending.scope(),
            pending.max_pending_bytes(),
            pending.max_body_size(),
            pending,
        );
    }

    /// How many bodies the next attempt to dispatch needs reserved together
    /// under the analysis byte budget: the next undrawn item's plan when one
    /// waits, 2 when tier racing is enabled and two bodies fit in an empty
    /// budget, else 1.
    pub(crate) fn needed_analysis_bodies(&self, races: bool) -> u64 {
        if !self.undrawn.is_empty() {
            self.next_undrawn_bodies()
        } else if races && self.analysis_budget.fits_when_empty(2) {
            2
        } else {
            1
        }
    }

    /// Checks whether the pending-analysis byte budget admits an attempt
    /// needing `needed_bodies` when `active_in_flight` attempts are active and
    /// the loop `can_dispatch`, maintaining the Dekker arm/recheck/disarm wake
    /// protocol so no budget release is missed between check and select.
    pub(crate) fn check_analysis_admission(
        &self,
        active_in_flight: usize,
        needed_bodies: u64,
        can_dispatch: bool,
    ) -> AnalysisAdmission {
        if !can_dispatch {
            self.analysis_budget.disarm_wake();
            return AnalysisAdmission::Allowed;
        }
        if self
            .analysis_budget
            .allows_plan(active_in_flight, needed_bodies)
        {
            self.analysis_budget.disarm_wake();
            return AnalysisAdmission::Allowed;
        }
        self.analysis_budget.arm_wake();
        if self
            .analysis_budget
            .allows_plan(active_in_flight, needed_bodies)
        {
            self.analysis_budget.disarm_wake();
            return AnalysisAdmission::RetryCheck;
        }
        AnalysisAdmission::Held
    }

    /// Resolves when pending analysis bytes decrease after
    /// [`check_analysis_admission`](Self::check_analysis_admission) returned
    /// [`AnalysisAdmission::Held`].
    pub(crate) async fn wait_for_analysis_budget(&self) {
        self.analysis_budget.notified().await;
    }

    /// How many new Leases (each holding `bodies_per_lease` bodies together)
    /// the pending-analysis byte budget admits now, capped by `room`, given
    /// `in_flight` active attempts.
    pub(crate) fn max_analysis_leases(
        &self,
        in_flight: usize,
        room: usize,
        bodies_per_lease: u64,
    ) -> usize {
        self.analysis_budget
            .max_leases(in_flight, room, bodies_per_lease)
    }

    /// Pre-reserves analysis budget slots for up to `count` attempts before
    /// claiming or redrawing: undrawn items use their planned body count in
    /// queue order, while fresh claims reserve `bodies_per_lease` bodies each.
    pub(crate) fn reserve_analysis_leases(
        &self,
        count: usize,
        bodies_per_lease: u64,
    ) -> Vec<AttemptBytes> {
        if self.undrawn.is_empty() {
            std::iter::from_fn(|| self.analysis_budget.try_reserve(bodies_per_lease, false))
                .take(count)
                .collect()
        } else {
            self.reserve_undrawn(count)
        }
    }

    /// Records a transport-refusal sample-comparison re-admission for
    /// `work_item`, answering `true` the first time so the sample run does
    /// not spend `crawl.retry.max` (ADR 0093; #1145) and `false` if already
    /// used.
    pub(crate) fn record_transport_refusal(&mut self, work_item: &str) -> bool {
        self.transport_refusals.insert(work_item.to_owned())
    }

    /// Drops the transport-refusal mark for `work_item` once it ends.
    pub(crate) fn clear_transport_refusal(&mut self, work_item: &str) {
        self.transport_refusals.remove(work_item);
    }

    /// How many proxy-tier escalations or rotations `work_item` has used
    /// so far in this Run.
    fn escalations_used(&self, work_item: &str) -> usize {
        self.escalations.get(work_item).copied().unwrap_or_default()
    }

    /// Records one proxy-tier escalation or rotation for `work_item`.
    fn record_escalation(&mut self, work_item: &str) {
        *self.escalations.entry(work_item.to_owned()).or_default() += 1;
    }

    /// Drops the escalation counter for `work_item` once it ends.
    fn clear_escalations(&mut self, work_item: &str) {
        self.escalations.remove(work_item);
    }

    /// Returns a cloneable [`OutcomeWriter`] handle for detached settlement
    /// futures.
    pub(crate) fn outcome_writer(&self) -> OutcomeWriter {
        OutcomeWriter(self.stored.clone())
    }

    /// Where the delivery loop hears what the end of a batch moved of the
    /// crawl's pending requests.
    pub(crate) fn taught(&self) -> Arc<teacher::Taught> {
        self.stored.taught()
    }

    /// The Frontier's invariants, where the crawl's pages note what they
    /// teach.
    pub(crate) fn frontier(&self) -> Arc<goodfetch_frontier::Invariants> {
        self.stored.frontier()
    }

    /// Removes forgotten `identities` from the Frontier's unwritten visit
    /// cache, if active.
    pub(crate) fn forget_unwritten_visits(&self, identities: &[String]) {
        if let Some(unwritten) = self.stored.frontier().unwritten() {
            unwritten.forget(identities);
        }
    }

    /// The crawl's `revisit.forget_after` window in milliseconds, if enabled.
    pub(crate) fn forget_after_ms(&self) -> Option<u64> {
        self.stored.frontier().forget_after_ms()
    }

    /// Commits acknowledged by the run-state writer so far.
    pub(crate) fn commits(&self) -> u64 {
        self.stored.commits()
    }

    /// The [`PartitionRouter`] attached to this crawl's invariants, if this Run
    /// is a Partition of a Partitioned crawl (ADR 0054).
    pub(crate) fn partition_router(&self) -> Option<&Arc<dyn crate::partition::PartitionRouter>> {
        self.stored.partition_router()
    }

    /// The crawl's shared [`crate::invariants::Invariants`].
    pub(crate) fn invariants(&self) -> &crate::invariants::Invariants {
        self.stored.invariants()
    }

    /// How this crawl keys request URLs into per-domain queues.
    pub(crate) fn keys(&self) -> &goodfetch_engine::admission::Keys {
        self.stored.keys()
    }

    /// Exports and removes moving `domains` from the sealed run file and
    /// re-reads the exact post-handoff [`Tally`] (ADR 0054 and ADR 0142).
    pub(crate) async fn export_and_remove_domains(
        &self,
        domains: Vec<String>,
    ) -> Result<(Vec<crate::partition::DomainHandoffSnapshot>, Tally), StateError> {
        self.stored.export_and_remove_domains(domains).await
    }

    /// Installs a handed-off domain's snapshot into this Partition's run file
    /// (ADR 0054).
    pub(crate) async fn install_domain_handoff(
        &self,
        snapshot: crate::partition::DomainHandoffSnapshot,
    ) -> Result<crate::work_items::InstalledHandoff, StateError> {
        self.stored.install_domain_handoff(snapshot).await
    }

    /// Lists every distinct domain key persisted in the sealed run file
    /// (ADR 0054 and ADR 0142).
    pub(crate) async fn distinct_domains(&self) -> Result<Vec<String>, StateError> {
        self.stored.distinct_domains().await
    }

    /// Flushes any accumulated tier-choice counts to the run file.
    pub(crate) async fn flush_counted(&self, counted: Counted) -> Result<(), StateError> {
        self.stored.count(counted).await
    }

    /// Closes the crawl's intake when no work item is pending or leased.
    pub(crate) async fn close_if_drained(
        &self,
        counted: Counted,
        unwritten: (Failure, u32),
        ended_at: SystemTime,
    ) -> Result<(Option<Vec<CompletenessReason>>, Changed), StateError> {
        self.stored
            .close_if_drained(counted, unwritten, ended_at)
            .await
    }

    /// Returns leased work items to pending without counting them.
    pub(crate) async fn release(&self) -> Result<(), StateError> {
        self.stored.release().await
    }

    /// Writes `journal`, what the per-domain queues changed.
    pub(crate) async fn journal(&self, journal: Journal) -> Result<(), StateError> {
        self.stored.journal(journal).await
    }

    /// Keys any unkeyed pending work items, offering each to `admission` and
    /// sealing keyed rounds.
    pub(crate) async fn key_unkeyed(
        &mut self,
        admission: &mut Admission,
        found: Unkeyed,
    ) -> Result<bool, StateError> {
        self.stored
            .key_unkeyed(admission, found, |placement| {
                self.revisits.enqueued(placement);
            })
            .await
    }

    /// Leases and fails each unsent work item whose site refused it.
    pub(crate) async fn end_unsent(
        &self,
        unsent: Vec<(String, Failure)>,
        ended_at: SystemTime,
    ) -> Result<Ran<Changed>, StateError> {
        self.stored.end_unsent(unsent, ended_at).await
    }

    /// Applies any pending post-ack drained-domain tally decrements queued on
    /// `Invariants` after `commit_drained_domain` deleted source rows (#4475).
    pub(crate) fn apply_drained_tally_deltas(&mut self) {
        let deltas = self.stored.invariants().take_drained_tally_deltas();
        if deltas.is_empty() {
            return;
        }
        let tally = Arc::make_mut(&mut self.tally);
        for delta in deltas {
            tally.apply_drained_domain(delta.deleted_pending, &delta.outcome_decrements);
        }
    }

    /// Subtracts pending work items purged during incoming Partition handoff
    /// installation because their identities were already present in
    /// `seen_fingerprints` (#4512).
    pub(crate) fn apply_purged_pending(&mut self, purged_pending: i64) {
        if purged_pending <= 0 {
            return;
        }
        Arc::make_mut(&mut self.tally).apply_drained_domain(purged_pending, &[]);
    }

    /// Up to `bound` candidates per queue for one domain or all domains.
    /// Continuous crawls keep sources and first visits separate until admission.
    ///
    /// Merge retries and arrivals with the run file's pending work, excluding
    /// claims, endings and merges the reader may still see as pending. This
    /// keeps the batch open (ADR 0142) and skips the read entirely while
    /// every pending work item fits in memory (#2169).
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) async fn waiting(
        &mut self,
        key: Option<String>,
        bound: usize,
    ) -> Result<Vec<Waiting>, StateError> {
        self.apply_drained_tally_deltas();
        let invariants = self.stored.invariants();
        let has_draining = invariants.has_draining_out();
        let has_held = invariants.has_held_incoming();
        if (has_draining || has_held)
            && key.as_deref().is_some_and(|k| {
                (has_draining && invariants.is_draining_out(k))
                    || (has_held && invariants.is_held_incoming(k))
            })
        {
            return Ok(Vec::new());
        }
        self.kept.seen(self.stored.commits());
        // A queue's entire prefix could be held by the current batch.
        let read = bound.saturating_add(self.kept.held());
        let continuous = self.revisits.enabled();
        let mut waiting = if let Some(whole) = self.kept.whole(|| self.stored.frontier_bytes()) {
            whole.waiting(key.as_deref(), read)
        } else {
            self.stored
                .waiting(key.clone(), PendingBound::for_run(continuous, read), true)
                .await?
        };
        let invariants = self.stored.invariants();
        waiting.retain(|waiting| {
            !self.kept.holds(&waiting.id)
                && (!has_draining || !invariants.is_draining_out(&waiting.key))
                && (!has_held || !invariants.is_held_incoming(&waiting.key))
        });
        let mut known: HashSet<String> = waiting.iter().map(|waiting| waiting.id.clone()).collect();
        for pending in self.kept.pending(key.as_deref()) {
            if (!has_draining || !invariants.is_draining_out(&pending.key))
                && (!has_held || !invariants.is_held_incoming(&pending.key))
                && known.insert(pending.id.clone())
            {
                waiting.push(pending.clone());
            }
        }
        Ok(in_queue_order(
            waiting,
            PendingBound::for_run(continuous, bound),
            key.is_none(),
        ))
    }

    /// Whether a work item is pending, as the crawl knows them, with no
    /// seal (ADR 0142): one it knows pending in a change a read does not
    /// see yet, else one the run file's read finds pending that the crawl
    /// did not lease, end or see merged since.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) async fn any_pending(&mut self) -> Result<bool, StateError> {
        self.apply_drained_tally_deltas();
        let invariants = self.stored.invariants();
        if invariants.has_draining_out() || invariants.has_held_incoming() {
            return Ok(true);
        }
        self.kept.seen(self.stored.commits());
        if self.kept.pending(None).next().is_some() {
            return Ok(true);
        }
        let read = self.kept.held().saturating_add(1);
        let pending = if let Some(whole) = self.kept.whole(|| self.stored.frontier_bytes()) {
            whole.pending(read)
        } else {
            self.stored.pending(read).await?
        };
        Ok(pending.iter().any(|id| !self.kept.holds(id)))
    }

    /// Writes the open batch and answers once it is in the file, so a read
    /// that follows sees every write answered before it, every claim
    /// included.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) async fn seal(&mut self) -> Result<(), StateError> {
        self.stored.seal().await?;
        self.kept.sealed();
        self.revisits.sealed();
        self.heard()
    }

    /// Previous [`RevisitRow`] for `id` held in memory, if any.
    pub(crate) fn revisit_row(&self, id: &str) -> Option<&RevisitRow> {
        self.revisits.previous_row(id)
    }

    pub(crate) fn scheduled_revisit(&self, id: &str) -> Option<&ScheduledRevisit> {
        self.revisits.scheduled(id)
    }

    /// Records a committed (or unchanged/failed/gone) attempt's revisit row in
    /// memory (ADR 0139).
    pub(crate) fn record_revisit(
        &mut self,
        leased: Leased,
        row: RevisitRow,
        outcome: crate::work_items::CountedAs,
        committed: u64,
    ) {
        self.revisits
            .record_committed(leased, row, outcome, committed, || {
                self.stored.frontier_bytes()
            });
    }

    /// Marks an unsuccessful revisit attempt as no longer active.
    pub(crate) fn revisit_unsuccessful(&mut self, id: &str) {
        self.revisits.settled_unsuccessful(id);
    }

    /// What a pending item displaced when it entered its queue.
    pub(crate) fn enqueued(&mut self, placement: Placement) {
        self.revisits.enqueued(placement);
    }

    pub(crate) async fn enqueue_due_revisits(
        &mut self,
        now_ms: u64,
        mut place: impl FnMut(Waiting) -> Placement,
    ) -> Result<(), StateError> {
        let due = self
            .due_revisits(None, now_ms, goodfetch_frontier::revisit::DUE_WINDOW_LIMIT)
            .await?;
        for waiting in due {
            self.revisits.queue_due(waiting, &mut place);
        }
        Ok(())
    }

    /// Reads candidates from memory or, after a spill, through a bounded
    /// window (`F3.revisits_due_window_reads`). A candidate may still lose
    /// its place to another request in the same domain.
    async fn due_revisits(
        &mut self,
        domain_key: Option<&str>,
        now_ms: u64,
        limit: usize,
    ) -> Result<Vec<Waiting>, StateError> {
        if !self.revisits.enabled() {
            return Ok(Vec::new());
        }
        self.revisits.seen(self.stored.commits());
        let entries = if self.revisits.holds_whole(|| self.stored.frontier_bytes()) {
            self.revisits
                .due_window_in_memory(domain_key, now_ms, limit)
        } else {
            let from_disk = self
                .stored
                .revisit_due_window(domain_key.map(str::to_owned), now_ms, limit)
                .await?;
            self.revisits
                .merge_due_window(from_disk, domain_key, now_ms, limit)
        };
        Ok(entries.into_iter().map(DueEntry::into_waiting).collect())
    }

    /// Returns the earliest `next_visit_at` across all unqueued revisits (ms
    /// since Unix epoch), reading memory when within budget or the index when
    /// spilled.
    pub(crate) async fn next_revisit_due_at(&mut self) -> Result<Option<u64>, StateError> {
        if !self.revisits.enabled() {
            return Ok(None);
        }
        self.revisits.seen(self.stored.commits());
        if self.revisits.holds_whole(|| self.stored.frontier_bytes()) {
            Ok(self.revisits.earliest_due_in_memory())
        } else {
            let from_disk = self.stored.revisit_earliest_due().await?;
            Ok(self.revisits.merge_earliest_due(from_disk))
        }
    }

    /// O(1) in-memory earliest `next_visit_at`, or `None` if disabled/spilled.
    pub(crate) fn next_revisit_due_in_memory(&self) -> Option<u64> {
        if !self.revisits.enabled() {
            return None;
        }
        self.revisits.earliest_due_in_memory()
    }

    /// Cancels queued-but-unleased revisits when `run.finish` is called.
    pub(crate) fn drop_unleased_revisits(&mut self, admission: &mut Admission) {
        self.revisits
            .drop_unleased(|key, id| admission.withdraw(key, id));
    }

    /// A site hint or verified push can bring the next visit forward
    /// without changing its place in the domain's queue.
    pub(crate) fn bring_revisit_forward(&mut self, scheduled: ScheduledRevisit, committed: u64) {
        self.revisits
            .update_schedule(scheduled, committed, || self.stored.frontier_bytes());
    }

    /// Removes forgotten work items from the in-memory revisit schedule
    /// (`crawl.continuous.forget_after`, ADR 0139).
    pub(crate) fn forget_revisits(&mut self, work_items: &[String]) {
        self.revisits.forget(work_items);
    }

    /// Whether any due revisit is queued waiting in `admission`.
    pub(crate) fn has_queued_revisits(&self) -> bool {
        self.revisits.has_queued()
    }

    /// Whether `domain_key` has a due revisit queued waiting in `admission`.
    pub(crate) fn has_queued_revisit_for(&self, domain_key: &str) -> bool {
        self.revisits.has_queued_for(domain_key)
    }

    /// Records that `domain_key` fell behind under Politeness, returning `true`
    /// only the first time for that domain.
    pub(crate) fn mark_revisit_domain_behind(&mut self, domain_key: &str) -> bool {
        self.revisits.mark_behind(domain_key)
    }

    /// Lets the crawl's pending work items go from memory for good: some
    /// may be pending that it did not hear of, as a work item keyed once
    /// the crawl is idle. Its reads find them in the run file from then
    /// on (#2169).
    pub(crate) fn spill(&mut self) -> &mut Self {
        self.kept.spill();
        self
    }

    /// Whether each attempt commits in a batch of its own (`per_attempt`).
    pub(crate) fn per_attempt(&self) -> bool {
        self.stored.per_attempt()
    }

    /// Highest commit counter durably synced to disk (`synced == true`).
    pub(crate) fn synced_commits(&self) -> tokio::sync::watch::Receiver<u64> {
        self.stored.synced_commits()
    }

    /// How long to wait for natural durable batch proof before withholding a
    /// staged `crawl.retry.rate_limit` recovery.
    pub(crate) fn durable_proof_wait(&self) -> Duration {
        self.stored.durable_proof_wait()
    }

    /// Finalizes a staged `crawl.retry.rate_limit` retry back to terminal
    /// `Blocked(RateLimit)` when durable batch proof did not arrive in time.
    pub(crate) async fn finalize_unproved_rate_limit_block(
        &self,
        id: String,
        ended_at: SystemTime,
    ) -> Result<Ran<Changed>, StateError> {
        self.stored
            .finalize_unproved_rate_limit_block(id, ended_at)
            .await
    }

    /// Responds to a Resource governor memory-pressure transition (ADR 0142,
    /// #4780):
    /// - When `under_pressure` is `false`, clears the pressure flag so retained
    ///   state may grow within `run_state.memory.budget` again.
    /// - When `under_pressure` is `true` with all batch thresholds disabled on
    ///   the batched path, seals pending changes FIRST before evicting committed
    ///   state.
    /// - When `under_pressure` is `true` with an active batch threshold, evicts
    ///   committed state without bringing the scheduled batch seal forward.
    ///
    /// # Errors
    ///
    /// Returns a run-file error if sealing pending state fails.
    pub(crate) async fn handle_memory_pressure(
        &mut self,
        under_pressure: bool,
    ) -> Result<(), StateError> {
        if self.stored.per_attempt() {
            return Ok(());
        }
        if !under_pressure {
            if self.stored.under_memory_pressure() {
                self.stored.set_memory_pressure(false);
            }
            return Ok(());
        }
        if !self.stored.has_batch_threshold() && self.stored.has_open_batch() {
            self.seal().await?;
        }
        self.stored.set_memory_pressure(true);
        self.kept.spill();
        self.revisits.spill();
        self.stored.evict_committed();
        Ok(())
    }

    /// Enforces `run_state.memory.budget` on the batched path when all batch
    /// thresholds are `none` (ADR 0142, #4780): after an atomic group has been
    /// allowed to cross the budget, seals pending state before evicting
    /// committed state down to budget (or completely while under governor
    /// memory pressure). When any batch threshold is active, returns without
    /// bringing the scheduled seal forward.
    ///
    /// # Errors
    ///
    /// Returns a run-file error if sealing pending state fails.
    pub(crate) async fn enforce_memory_budget(&mut self) -> Result<(), StateError> {
        if self.stored.per_attempt()
            || self.stored.has_batch_threshold()
            || !self.stored.has_open_batch()
        {
            return Ok(());
        }
        let retained = self
            .stored
            .frontier_bytes()
            .saturating_add(self.kept.bytes())
            .saturating_add(self.revisits.bytes())
            .saturating_add(self.stored.open_batch_bytes());
        let under_pressure = self.stored.under_memory_pressure();
        if !under_pressure && retained <= self.stored.memory_budget() {
            return Ok(());
        }
        self.seal().await?;
        if under_pressure {
            self.kept.spill();
            self.revisits.spill();
            self.stored.evict_committed();
        } else {
            self.stored.prune_frontier();
            let _ = self.kept.whole(|| self.stored.frontier_bytes());
            let _ = self.revisits.holds_whole(|| {
                self.stored
                    .frontier_bytes()
                    .saturating_add(self.kept.bytes())
            });
        }
        Ok(())
    }

    /// Keeps each of `ids` out of [`waiting`](Self::waiting) until a read
    /// sees the change a job of the writer made to it: it ended, or a rule
    /// merged it (ADR 0142), in the commit after those the writer had
    /// acknowledged when the job ran, given with it (#2679). One whose
    /// attempt is in flight stays leased until it settles.
    pub(crate) fn gone(&mut self, ids: impl IntoIterator<Item = (String, u64)>) {
        for (id, committed) in ids {
            self.kept.gone(id, committed);
        }
    }

    /// Takes how the attempt of `leased` settled, once its outcome's job
    /// answered, which ran once `committed` commits were acknowledged: its
    /// work item waits again as `again` says, as its next lease takes it,
    /// or else it ended.
    pub(crate) fn settled(&mut self, leased: Leased, again: Again, committed: u64) {
        self.kept
            .settled(leased, again, committed, || self.stored.frontier_bytes());
    }

    /// Takes `added`, the work items a job of the writer that ran once
    /// `committed` commits were acknowledged added or made pending again,
    /// keyed, as each one's next lease takes it, and answers how each waits
    /// for its domain's queue, in order.
    pub(crate) fn added(&mut self, added: Vec<Leased>, committed: u64) -> Vec<Waiting> {
        added
            .into_iter()
            .map(|leased| {
                self.kept
                    .added(leased, committed, || self.stored.frontier_bytes())
            })
            .collect()
    }

    /// Hears each claim the writer answered: one that failed fails the
    /// crawl's next operation, as a claim the loop waited for would have,
    /// and a work item one did not lease is traced, its attempt ending
    /// with its lease lost.
    fn heard(&mut self) -> Result<(), StateError> {
        let claims = self.claims.get_mut();
        let mut lost = false;
        while let Some(Some(answered)) = claims.next().now_or_never() {
            for id in answered? {
                tracing::debug!(work_item = %id, "a claim found its work item no longer as it was read");
                lost = true;
            }
        }
        if lost {
            // Memory no longer knows how that work item stands.
            self.kept.spill();
        }
        Ok(())
    }

    /// Counts what a job of the run file `changed` of the crawl's requests
    /// by state.
    pub(crate) fn changed(&mut self, changed: Changed) {
        if !changed.is_empty() {
            Arc::make_mut(&mut self.tally).change(changed);
        }
    }

    /// The crawl's requests by state as counted now, for a value of its
    /// Run's progress to share.
    pub(crate) fn tally(&self) -> Arc<Tally> {
        Arc::clone(&self.tally)
    }

    /// Answers `question`, what another task asks of the crawl's Run
    /// state: an escalated attempt's draw from memory
    /// ([`RunState::escalated`]), any other from the run file
    /// ([`Stored::answer`]), counting what its write changed: the work
    /// items it added, each keyed, for the loop to offer their domains'
    /// queues, when the loop waited for the write itself.
    pub(crate) async fn answer(&mut self, question: Question) -> Option<Vec<Waiting>> {
        let ask = match question {
            Question::Lend { request, phase } => {
                self.lend(request, phase).await;
                return None;
            }
            Question::Stored(ask) => *ask,
            Question::Escalated { escalated, answer } => {
                let drawn = self.escalated(&escalated);
                // The attempt no longer waits for it: it served nothing.
                if let Err(drawn) = answer.send(drawn) {
                    self.browser_holds.remove(&escalated.attempt);
                    self.pool.settle(
                        &drawn.session,
                        &escalated.domain_key,
                        Effect::Neutral,
                        &escalated.settings,
                        escalated.now,
                    );
                    self.resolve_lends();
                }
                return None;
            }
        };
        let (added, changed) = self.stored.answer(ask).await?;
        self.changed(changed);
        // The ask was answered just now: its job ran before at most the
        // commits acknowledged now, and a later stamp only keeps it a
        // commit longer.
        let committed = self.stored.commits();
        Some(self.added(added, committed))
    }

    async fn lend(&mut self, request: std::sync::Weak<asks::LendRequest>, phase: LendPhase) {
        self.resolve_lends();
        let Some(caller) = request.upgrade() else {
            return;
        };
        let session = &caller.session;
        if self.browser_holds.get(&caller.attempt) != Some(session) || caller.lease.check().is_err()
        {
            return;
        }
        match phase {
            LendPhase::Reserve(ready) => {
                if self.pool.reserve_for_lend(session) {
                    self.pending_lends.insert(
                        session.clone(),
                        PendingLend {
                            request,
                            ready: Some(ready),
                        },
                    );
                    self.resolve_lends();
                }
            }
            LendPhase::Bound(answer) => {
                if !self.pending_lends.get(session).is_some_and(|pending| {
                    pending.ready.is_none() && pending.request.ptr_eq(&request)
                }) {
                    return;
                }
                let session = session.clone();
                drop(caller);
                self.pending_lends.remove(&session);
                let Some(changes) = self.pool.lend_changes(&session) else {
                    self.pool.finish_reservation(&session, false);
                    return;
                };
                let result = self.stored.commit_lend(changes, request).await;
                // A committed loan stays withdrawn even if its caller went
                // away while the writer was acknowledging the transaction.
                self.pool.finish_reservation(&session, result.is_ok());
                let _ = answer.send(result);
            }
        }
    }

    /// The requester must still hold this Session even when its lease
    /// outlives settlement. A cancelled bind frees the next draw too.
    fn resolve_lends(&mut self) {
        self.pending_lends.retain(|session, pending| {
            let live = pending.request.upgrade().is_some_and(|caller| {
                self.browser_holds.get(&caller.attempt) == Some(session)
                    && caller.lease.check().is_ok()
            });
            if !live
                || (self.pool.ready_to_lend(session)
                    && pending
                        .ready
                        .take()
                        .is_some_and(|ready| ready.send(()).is_err()))
            {
                self.pool.finish_reservation(session, false);
                return false;
            }
            true
        });
    }

    /// Draws the Session whose client is its browser that an attempt which
    /// escalated from a Session's own transport runs again in (#2416), as
    /// `escalated` says: as a lease's draw does, so one already open serves
    /// it while the pool has no room, and the pool keeps it for the run
    /// file as it keeps any draw. The attempt holds the browser-page place
    /// its page takes, so the draw may open a Session for it (#2178).
    fn escalated(&mut self, escalated: &Escalated) -> DrawnSession {
        self.resolve_lends();
        let wanted = Wanted {
            domain_key: &escalated.domain_key,
            host: &escalated.host,
            sends_from: SendsFrom::Browser,
        };
        let session = self
            .pool
            .draw(
                &escalated.pool,
                &wanted,
                &escalated.settings,
                escalated.now,
                || true,
            )
            .or_else(|| self.pool.hold_refusal(&escalated.pool))
            .expect("invariant: a draw holding a place gets a Session or a pinned refusal");
        let drawn = self.drawn_session(
            (&escalated.labels, &escalated.pool),
            session,
            (SendsFrom::Browser, escalated.place.clone()),
        );
        if drawn.status != PoolStatus::Reserved {
            self.browser_holds
                .insert(escalated.attempt.clone(), drawn.session.id.clone());
        }
        drawn
    }

    /// Leases each pending work item of `asked`, by ID with the domain key
    /// its queue admitted it under, in that order, and draws, in memory,
    /// the Session that serves each and how its tier is chosen. Each one's
    /// row is the one the crawl kept of a change the run file's readers
    /// may not see yet, else read in one read transaction beside the
    /// writer; one whose attempt is in flight, or that ended or was merged
    /// in such a change, is left out. Its claim is one job of the
    /// run-state writer, queued now and, at a level that batches attempts,
    /// not waited for (#2168); at one where each attempt is a batch of its
    /// own, it is in the file before the fetch, as before. The claim also
    /// journals `charges`, what `run` charged for them (ADR 0138), and
    /// writes the rows the draws before it decided: what they changed in
    /// the pool, and each tier choice's count of requests served. Every
    /// job queued after it runs after it, its attempts' outcomes included,
    /// and a work item it finds changed since its row was read is not
    /// leased: its attempt's outcome then finds its lease lost.
    ///
    /// # Errors
    ///
    /// The run file's, or an earlier claim's that failed.
    pub(crate) async fn lease(
        &mut self,
        charging: &RunCharging,
        charges: UnjournaledCharges,
        asked: Vec<(String, String)>,
        mut reserved_bytes: Vec<AttemptBytes>,
        drawing: &Drawing<'_>,
    ) -> Result<Vec<Drawn>, StateError> {
        let leased = self.leasable(asked).await?;
        let job = self.claim(&leased);
        let claim = self
            .stored
            .queue_claim(charging, charges, leased.len(), job)
            .await?;
        self.claiming(claim, &leased);
        let mut drawn = Vec::with_capacity(leased.len());
        for leased in leased {
            let planned = self.plan(drawing, leased);
            let attempt_bytes = reserved_bytes.pop().expect(
                "invariant: caller pre-reserved one AttemptBytes per asked work item before claiming",
            );
            match self.draw(drawing, planned, attempt_bytes) {
                Ok(one) => drawn.push(one),
                Err(waits) => self.undrawn.push_back(*waits),
            }
        }
        Ok(drawn)
    }

    /// Pre-reserves analysis budget slots for up to `room` undrawn work items
    /// in queue order before calling [`redraw`](Self::redraw).
    fn reserve_undrawn(&self, room: usize) -> Vec<AttemptBytes> {
        let mut reserved = Vec::new();
        for planned in self.undrawn.iter().take(room) {
            let (bodies, keep) = chosen_bodies(&planned.chosen);
            let Some(bytes) = self.analysis_budget.try_reserve(bodies, keep) else {
                break;
            };
            reserved.push(bytes);
        }
        reserved
    }

    /// Draws again, in the order they were leased, the Sessions of at most
    /// `reserved_bytes.len()` work items whose request waits for a Session of
    /// the browser client to have room or for a browser-page place (#2178):
    /// those drawn now, each still waiting kept in its turn.
    pub(crate) fn redraw(
        &mut self,
        drawing: &Drawing<'_>,
        reserved_bytes: Vec<AttemptBytes>,
    ) -> Vec<Drawn> {
        let mut reserved = reserved_bytes.into_iter();
        let mut drawn = Vec::new();
        let mut still = VecDeque::with_capacity(self.undrawn.len());
        while let Some(planned) = self.undrawn.pop_front() {
            let Some(attempt_bytes) = reserved.next() else {
                still.push_back(planned);
                continue;
            };
            match self.draw(drawing, planned, attempt_bytes) {
                Ok(one) => drawn.push(one),
                Err(waits) => still.push_back(*waits),
            }
        }
        self.undrawn = still;
        drawn
    }

    /// How many work items leased wait for their Session to be drawn
    /// ([`redraw`](Self::redraw)).
    pub(crate) fn undrawn(&self) -> usize {
        self.undrawn.len()
    }

    /// How many bodies the next undrawn work item's plan holds together (or 1
    /// when none is undrawn).
    fn next_undrawn_bodies(&self) -> u64 {
        self.undrawn
            .front()
            .map_or(1, |planned| chosen_bodies(&planned.chosen).0)
    }

    /// The domain keys of the leased work items waiting for a Session of
    /// the pool, for `run.progress()`'s `session` waiting reason (ADR 0102;
    /// #1145).
    pub(crate) fn undrawn_domains(&self) -> Vec<String> {
        self.undrawn
            .iter()
            .map(|planned| planned.leased.waiting.key.clone())
            .collect()
    }

    /// Whether the work item `id` was leased and waits for its Session to
    /// be drawn.
    pub(crate) fn waits_to_draw(&self, id: &str) -> bool {
        self.undrawn
            .iter()
            .any(|planned| planned.leased.crawl_request.id == id)
    }

    /// Whether any undrawn leased work item belongs to `domain_key`.
    pub(crate) fn has_undrawn_for(&self, domain_key: &str) -> bool {
        self.undrawn
            .iter()
            .any(|planned| planned.leased.waiting.key == domain_key)
    }

    /// Removes all pending entries for `domain_key` from in-memory `kept`
    /// after `domain_key` has been handed off to another Partition (ADR 0054).
    pub(crate) fn remove_domain_pending(&mut self, domain_key: &str) {
        self.revisits.remove_domain(domain_key);
        self.kept.remove_domain(domain_key);
    }

    /// Replaces the in-memory `Tally` after a Partition domain handoff removed
    /// rows for handed-off domains from the run file (ADR 0054).
    pub(crate) fn replace_tally(&mut self, tally: Tally) {
        self.tally = Arc::new(tally);
    }

    /// Each pending work item of `asked`, by ID with the domain key its
    /// queue admitted it under, in that order, as its next lease takes it:
    /// the row the crawl kept of a change the run file's readers may not
    /// see yet, else the one read in one read transaction beside the
    /// writer. One whose attempt is in flight, or that ended or was merged
    /// in such a change, is left out.
    ///
    /// # Errors
    ///
    /// The run file's, or an earlier claim's that failed.
    pub(crate) async fn leasable(
        &mut self,
        asked: Vec<(String, String)>,
    ) -> Result<Vec<Leased>, StateError> {
        self.heard()?;
        self.kept.seen(self.stored.commits());
        let mut kept = HashMap::new();
        let mut unread = Vec::new();
        let mut unread_revisits = Vec::new();
        for (id, _) in &asked {
            if self.revisits.dequeue(id) {
                if let Some(leased) = self.revisits.cached_lease(id) {
                    kept.insert(id.clone(), leased);
                } else {
                    unread_revisits.push(id.clone());
                }
                continue;
            }
            match self.kept.leasing(id) {
                Leasing::Kept(leased) => {
                    kept.insert(id.clone(), *leased);
                }
                Leasing::Unleasable => {}
                Leasing::Unknown => unread.push(id.clone()),
            }
        }
        let mut read: HashMap<String, Leased> = if unread.is_empty() {
            HashMap::new()
        } else if let Some(whole) = self.kept.whole(|| self.stored.frontier_bytes()) {
            whole.leasable(&unread)
        } else {
            self.stored
                .leasable(unread)
                .await?
                .into_iter()
                .map(|leased| (leased.crawl_request.id.clone(), leased))
                .collect()
        };
        if !unread_revisits.is_empty() {
            for leased in self.stored.leasable_revisits(unread_revisits).await? {
                read.insert(leased.crawl_request.id.clone(), leased);
            }
        }
        let mut reopened = Vec::new();
        let leased = asked
            .into_iter()
            .filter_map(|(id, key)| {
                let mut leased = kept.remove(&id).or_else(|| read.remove(&id))?;
                if leased.is_revisit {
                    self.revisits.leased(id);
                    if let Some(prev) = leased.revisit_previous_outcome.take() {
                        reopened.push(prev);
                    }
                }
                // A work item keyed in a batch the read does not see yet
                // reads with no key: its queue's is the one it was keyed
                // under.
                leased.waiting.key = key;
                Some(leased)
            })
            .collect();
        if !reopened.is_empty() {
            self.changed(Changed {
                reopened,
                ..Changed::default()
            });
        }
        Ok(leased)
    }

    /// The job that claims `leased`, as [`leasable`](Self::leasable) read
    /// them, and writes the rows the draws before it decided: what they
    /// changed in the pool, and each tier choice's count of requests
    /// served. It answers the IDs it did not lease: each one changed since
    /// its row was read.
    pub(crate) fn claim(
        &mut self,
        leased: &[Leased],
    ) -> impl FnOnce(&Connection) -> rusqlite::Result<Vec<String>> + Send + 'static {
        let claims: Vec<Claiming> = leased
            .iter()
            .map(|leased| Claiming {
                key: leased.attempt_key().owned(),
                revisit: leased.is_revisit,
            })
            .collect();
        let changes = self.pool.changes();
        let counted = self.learned.counted();
        move |connection| {
            if !changes.is_empty() {
                changes.write(connection)?;
            }
            counted.write(&BatchWriter::over(connection))?;
            work_items::claim(connection, &claims)
        }
    }

    /// Takes `claim`, the queued [`claim`](Self::claim) of `leased`, which
    /// the crawl hears at its next operation, and keeps each of `leased`
    /// leased until its attempt settles.
    pub(crate) fn claiming(&mut self, claim: Claim, leased: &[Leased]) {
        self.claims.get_mut().push(claim);
        for leased in leased {
            self.kept.claimed(leased.crawl_request.id.clone());
        }
    }

    /// Drains session-rotation warnings and retired closable session IDs from
    /// the Session pool.
    pub(crate) fn drain_pool_notices(&mut self) -> PoolNotices {
        self.pool.drain_notices()
    }

    /// Marks `domain_key` as moved to the browser tier in the Session pool
    /// (ADR 0021).
    pub(crate) fn moved_to_browser(&mut self, domain_key: &str) {
        self.pool.moved_to_browser(domain_key);
    }

    /// Settles every Session an attempt held and answers the pool's changes and
    /// whether the request should be re-admitted on the replacement Session
    /// without spending `crawl.retry.max` (ADR 0021; spec #600).
    pub(crate) fn settle_sessions(
        &mut self,
        sessions: AttemptSessions<'_>,
        leased: &Leased,
        effect: Effect,
        pool_settings: &PoolSettings,
        now: SystemTime,
    ) -> (Changes, bool) {
        let waiting = &leased.waiting;
        if !self.browser_holds.is_empty() {
            self.browser_holds.remove(&leased.attempt_key().owned());
        }
        let (escalated_outcome, on_session, on_transport) = match sessions.escalated {
            Some(escalated) => (
                Some(
                    self.pool
                        .settle(escalated, &waiting.key, effect, pool_settings, now),
                ),
                Effect::Neutral,
                Effect::Neutral,
            ),
            None if sessions.transport_answered => (None, Effect::Neutral, effect),
            None => (None, effect, Effect::Neutral),
        };
        let session_outcome = self.pool.settle(
            sessions.session,
            &waiting.key,
            on_session,
            pool_settings,
            now,
        );
        let transport_outcome = sessions
            .transport
            .map_or(SettleOutcome::Unchanged, |transport| {
                self.pool
                    .settle(transport, &waiting.key, on_transport, pool_settings, now)
            });
        // The Session drawn only to read the attempt's site files: what they
        // answer says nothing of how its client fares (#2422).
        if let Some(reader) = sessions.site_files {
            let _ = self
                .pool
                .settle(reader, &waiting.key, Effect::Neutral, pool_settings, now);
        }
        self.resolve_lends();
        let changes = self.pool.changes();
        let settle_outcome = match escalated_outcome {
            Some(outcome) => outcome,
            None if session_outcome == SettleOutcome::Unchanged => transport_outcome,
            None => session_outcome,
        };
        let escalate_retry = if settle_outcome.should_re_admit(self.escalations_used(&waiting.id)) {
            self.record_escalation(&waiting.id);
            true
        } else {
            self.clear_escalations(&waiting.id);
            false
        };
        (changes, escalate_retry)
    }

    /// Chooses how the tier of `leased` is chosen, and so the client its
    /// Session is drawn for, as its Label and the Run's `fetch.tier` choose
    /// and, under `auto`, on the browser for a domain a Challenge moved
    /// there (ADR 0021), else, when the Run races its tiers, as a sample
    /// while its Label on its domain is due one, else as a race, else as
    /// its Label on its domain learned, its HTTP sent from the client its
    /// Label's `fetch.http_from`, else the Run's, says, or from the browser
    /// when its pool holds a login (#2418). A choice whose count of
    /// requests served moved is kept for the run file, so a resumed crawl
    /// goes on counting toward its refresh; it is counted once, however
    /// long its draw waits.
    fn plan(&mut self, drawing: &Drawing<'_>, leased: Leased) -> Planned {
        let request = &leased.crawl_request;
        let labels = drawing.labels;
        let key = labels.pool(&request.label);
        let http_from = labels.http_from(&request.label, drawing.http_from);
        let from = if http_from.from_transport() {
            SendsFrom::Transport
        } else {
            SendsFrom::Browser
        };
        let chosen = if let Some(kind) = leased.source {
            Chosen::Planned(AttemptPlan::Source(kind))
        } else {
            let to_browser = self.pool.browser(&leased.waiting.key);
            // A request keeping its URL's fragment is served only by a tier
            // that runs the page's scripts, which the engine's choice is then
            // (ADR 0120); the start refused it on any forced tier but those.
            let keeps_fragment = labels.keeps_fragment(&request.label);
            let browser = AttemptPlan::On(TierChoice {
                tier: FetchTier::Browser,
                forced: None,
            });
            let learned = &mut self.learned;
            let mut learned = || {
                learned.serve(
                    &request.label,
                    &leased.waiting.key,
                    &request.url,
                    (http_from, drawing.wall.1),
                )
            };
            match labels.choose(&request.label, drawing.run_tier.clone()) {
                Choosing::Engine if keeps_fragment => Chosen::Planned(browser),
                Choosing::Engine
                    if drawing.races
                        && !to_browser
                        && drawing.hooks.lets_race(&request.label)
                        && self.analysis_budget.fits_when_empty(2) =>
                {
                    Chosen::Racing(learned())
                }
                Choosing::Forced(choice) => Chosen::Planned(self.learned.serve_forced(
                    &request.label,
                    &leased.waiting.key,
                    choice,
                    drawing.wall_test,
                )),
                Choosing::Engine if to_browser => Chosen::Planned(browser),
                Choosing::Engine => Chosen::Planned(learned()),
            }
        };
        // The Session is drawn for the client its plan sends from, so it
        // never serves a request of the other one. A race, and a sample
        // that takes a Label's turn to race, serve their pages from the
        // browser; a race's first request leaves from where its Label
        // learned to leave from, a Session's own transport drawn beside
        // the race's when that is the transport (#2421). A forced non-browser
        // wall probe draws a transport Session beside the browser Session
        // when the forced tier sends from the transport (#1638).
        let sends_from = match &chosen {
            Chosen::Planned(plan) => plan.sends_from(from),
            Chosen::Racing(_) => SendsFrom::Browser,
        };
        let from_transport = match &chosen {
            Chosen::Planned(AttemptPlan::Sample(sampled))
            | Chosen::Racing(AttemptPlan::Sample(sampled)) => sampled.from == SendsFrom::Transport,
            Chosen::Planned(AttemptPlan::ForcedProbe(probe)) => {
                crate::tier_choice::sends_from(&probe.choice) == SendsFrom::Transport
            }
            Chosen::Racing(learned) => learned.sends_from(from) == SendsFrom::Transport,
            Chosen::Planned(_) => false,
        };
        Planned {
            leased,
            key,
            chosen,
            sends_from,
            from_transport,
        }
    }

    /// Draws the Session of the pool that serves `planned`, for the client
    /// its plan sends from, preferring one whose last request went to its
    /// host. A Session of the browser client opens only while a
    /// browser-page place can be had, which the draw tries the Run's share
    /// for and holds for that Session's first page; with none, and no open
    /// Session of that client with room, it answers `planned` back to wait
    /// (#2178), boxed, as only a request that waits pays for it. A sample
    /// whose `http` run is sent from the transport, and a race whose Label
    /// learned to send its HTTP from there, draw a second Session in the
    /// same draw, for that run or the race's first request (#2421). While the Run reads site files, an attempt whose
    /// Sessions all send from the browser draws, in the same draw, a
    /// Session of the transport to read them, one already open while there
    /// is one (#2422).
    fn draw(
        &mut self,
        drawing: &Drawing<'_>,
        planned: Planned,
        attempt_bytes: AttemptBytes,
    ) -> Result<Drawn, Box<Planned>> {
        self.resolve_lends();
        let (bodies, keep_reservation) = chosen_bodies(&planned.chosen);
        attempt_bytes.fit_plan(bodies, keep_reservation);
        let labels = drawing.labels;
        let (key, sends_from) = (&planned.key, planned.sends_from);
        let domain_key = planned.leased.waiting.key.as_str();
        let host = goodfetch_frontier::host_of(&planned.leased.crawl_request.url);
        let mut place = None;
        let wanted = Wanted {
            domain_key,
            host,
            sends_from,
        };
        let session = self
            .pool
            .draw(key, &wanted, &drawing.settings, drawing.wall.0, || {
                place = drawing.places.try_admit(WorkKind::BrowserPage);
                place.is_some()
            })
            .or_else(|| self.pool.hold_refusal(key));
        let Some(session) = session else {
            attempt_bytes.release_all();
            return Err(Box::new(planned));
        };
        let place = place.map(HeldPlace::holding).unwrap_or_default();
        let session = self.drawn_session((labels, key), session, (sends_from, place));
        let transport_wanted = Wanted {
            sends_from: SendsFrom::Transport,
            ..wanted
        };
        let transport = planned.from_transport.then(|| {
            let transport = self.transport(key, &transport_wanted, drawing);
            self.drawn_session((labels, key), transport, untaken(SendsFrom::Transport))
        });
        // A site file is never read from a browser page, nor from a client
        // other than a Session's own transport (#2422). A pool that holds a
        // login has its read by a Session of the Run's pool, drawn even
        // when it must make room, so its own Sessions' transports send
        // nothing (#2418).
        let login = labels.login(&planned.leased.crawl_request.label).is_some();
        let reading = if login { PoolKey::Run } else { key.clone() };
        let site_files =
            (drawing.reads_site_files && sends_from == SendsFrom::Browser && transport.is_none())
                .then(|| {
                    if login {
                        Some(self.transport(&reading, &transport_wanted, drawing))
                    } else {
                        self.pool.draw_reusing(
                            &reading,
                            domain_key,
                            SendsFrom::Transport,
                            &drawing.settings,
                            drawing.wall.0,
                        )
                    }
                })
                .flatten()
                .map(|reader| {
                    self.drawn_session((labels, &reading), reader, untaken(SendsFrom::Transport))
                });
        let Planned { leased, chosen, .. } = planned;
        if sends_from == SendsFrom::Browser && session.status != PoolStatus::Reserved {
            self.browser_holds
                .insert(leased.attempt_key().owned(), session.session.id.clone());
        }
        Ok(Drawn {
            leased,
            session,
            chosen,
            transport,
            site_files,
            attempt_bytes,
        })
    }

    /// A Session of the pool `key` drawn for `wanted`, a request sent from
    /// a Session's own transport, which takes no browser-page place.
    fn transport(
        &mut self,
        key: &PoolKey,
        wanted: &Wanted<'_>,
        drawing: &Drawing<'_>,
    ) -> ServingSession {
        self.pool
            .draw(key, wanted, &drawing.settings, drawing.wall.0, || true)
            .expect("invariant: a draw for a Session's own transport never waits for a place")
    }

    /// `session`, drawn from the pool `key` of `pools`, sending from
    /// `sends_from`, as it runs in the browser holding `place` for its
    /// first page, with its local addresses.
    fn drawn_session(
        &self,
        (labels, key): (&crate::labels::Declared, &PoolKey),
        session: ServingSession,
        (sends_from, place): (SendsFrom, HeldPlace),
    ) -> DrawnSession {
        let source = labels.pool_source_at(key, self.pool.source_ordinal(&session.id));
        let source_origin = (*key == PoolKey::Run && source.as_ref().is_some_and(Option::is_some))
            .then(|| labels.run_pool_sources_origin())
            .flatten();
        let in_browser = PooledSession {
            id: session.id.clone(),
            source,
            source_origin,
            address_ordinal: self.pool.address_ordinal(&session.id),
            proxy_kind: session.proxy_tier.kind(),
            place,
            local_cdp: None,
        };
        let local = self.pool.local_addresses(&session.id);
        let status = if sends_from != SendsFrom::Browser || !self.pool.is_exempt(key) {
            PoolStatus::Ordinary
        } else if self.pool.reserved_session(key).is_some() {
            PoolStatus::Reserved
        } else {
            PoolStatus::Exempt
        };
        let holds_login = labels.pool_holds_login(key);
        DrawnSession {
            session,
            in_browser,
            local,
            sends_from,
            status,
            holds_login,
        }
    }

    /// The choices a draw counted a request on since the last call, for
    /// the run file.
    pub(crate) fn counted(&mut self) -> Counted {
        self.learned.counted()
    }

    /// Whether `label` on `domain_key` learned to keep Filter-list blocking
    /// off (ADR 0047; issue 1637).
    pub(crate) fn blocking_off(&self, label: &str, domain_key: &str) -> bool {
        self.learned.blocking_off(label, domain_key)
    }

    /// Takes the sample `sampled`, as [`Learned::classify`] does.
    pub(crate) fn classify(
        &mut self,
        sampled: &Sampled,
        weighed: Weighed,
        blocking_off: bool,
        now: u64,
    ) -> Unit {
        self.learned.classify(sampled, weighed, blocking_off, now)
    }

    /// Records the outcome of a forced tier's one-shot browser sample
    /// ([`Learned::record_forced`]).
    pub(crate) fn record_forced(
        &mut self,
        label: &str,
        domain_key: &str,
        outcome: ForcedOutcome,
    ) -> Unit {
        self.learned.record_forced(label, domain_key, outcome)
    }

    /// Samples `label` on `domain_key` again at once, its transport having
    /// been refused ([`Learned::invalidate`]).
    pub(crate) fn invalidate(&mut self, label: &str, domain_key: &str) -> Option<Unit> {
        self.learned.invalidate(label, domain_key)
    }

    /// Takes `latency`, that of the first request of a race of `label` on
    /// `domain_key`.
    pub(crate) fn time(&mut self, label: &str, domain_key: &str, latency: Duration) {
        self.latencies.record(label, domain_key, latency);
    }

    /// How long a race of `label` on `domain_key` waits for its browser's
    /// navigation.
    pub(crate) fn race_delay(&self, label: &str, domain_key: &str) -> Duration {
        self.latencies.delay(label, domain_key)
    }
}

/// How many bodies an attempt's chosen plan holds together, and whether its
/// reservation stays held across sequential phases (`Sample`, `ForcedProbe`,
/// `ForcedSample`).
fn chosen_bodies(chosen: &Chosen) -> (u64, bool) {
    match chosen {
        Chosen::Planned(plan) => (
            plan.bodies_held_together(),
            plan.holds_reservation_across_phases(),
        ),
        Chosen::Racing(AttemptPlan::Sample(_)) => (1, true),
        Chosen::Racing(_) => (2, false),
    }
}

/// A draw of a Session sending from `sends_from` that holds no
/// browser-page place.
fn untaken(sends_from: SendsFrom) -> (SendsFrom, HeldPlace) {
    (sends_from, HeldPlace::default())
}

#[cfg(test)]
mod tests;
