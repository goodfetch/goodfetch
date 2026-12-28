//! A crawl's per-domain queues (ADRs 0004, 0005, 0021 and 0087), the gate
//! in admission Foxhound fills: each domain key's waiting requests in a
//! queue bounded at [`BOUND`], a `forefront` request ahead of every request
//! its domain held when it came, then highest priority first and then in
//! their order in the crawl. A free request slot goes to the ready domain
//! with the fewest of the Run's requests in flight, the first in turn among
//! those with as few, or at `crawl.domain_order: round_robin` to each ready
//! domain in turn, one request each (the `order` module): either way a
//! heavy domain never starves the others, and neither a priority nor
//! `forefront` crosses domains. A Continuous crawl shares the same bound
//! among first visits, sources and revisits. Each kind keeps its own
//! prefix because the share cap can change which kind wins the next
//! turn (ADR 0139). A Run refills a depleted prefix from the run file
//! before that domain's next admission.
//! A domain waiting out a `Retry-After` or a backoff is not ready: it keeps
//! its place, holds no capacity, and the next ready domain goes; so is a
//! domain the per-user Politeness holds, until its deadline or a wake
//! (the `politeness` module's rule, ADR 0053). A domain
//! that holds no request, none in flight and no wait is released, so the
//! state stays bounded.
//!
//! The waiting requests are the crawl's pending work items, which the run
//! file keeps; what the queues add is each domain's wait and backoff, which
//! they journal in their own table and open again from on a resume. The
//! backoff is the `politeness` module's: while the Run shares no Politeness,
//! its rule pacing nothing (ADR 0138), the queues back each domain off
//! themselves by that rule over the state they keep of it in memory, as an
//! ending of its requests says: the backoff under `politeness.backoff.*`, a
//! `Retry-After`, and a 429's halving of the count in flight.
//!
//! Size: one concern, the crawl's per-domain admission queues, lane ordering,
//! wait accounting and journal rows (`DomainQueues` and `DomainGates`).

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use goodfetch_engine::admission::{
    Admitted, Ended, Gate, Gates, Held, Journal, Keys, Placement, QueuedGroup, Refill, Waiting,
};
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::politeness::{Ending, SharedRule, milliseconds};
use goodfetch_engine::run_state::{BatchRows, BatchWriter, RunStateTables, SealedBatch};
use goodfetch_engine::settings::Resolved;
use goodfetch_protocol::foxhound::continuous::{
    CRAWL_CONTINUOUS, CRAWL_REVISIT_DOMAIN_SHARE, CRAWL_REVISIT_ORDER, RevisitDomainShare,
    RevisitOrder, RevisitOrderKind,
};
use rusqlite::Connection;
use tokio::time::Instant;

use crate::domain_key::DomainKeys;
use crate::politeness::{self, DomainRule, Limits, SharedEntropy};

mod order;

use order::{DomainOrder, Standing, Turn, Turns};

/// Lane index for first visits in [`Waiting::lane`].
pub const LANE_FIRST_VISIT: u8 = 0;

/// Lane index for sources (sitemaps, syndication feeds) in [`Waiting::lane`].
pub const LANE_SOURCE: u8 = 1;

/// Lane index for revisits in [`Waiting::lane`].
pub const LANE_REVISIT: u8 = 2;

const fn lane_bit(kind: RevisitOrderKind) -> u8 {
    1 << match kind {
        RevisitOrderKind::FirstVisits => LANE_FIRST_VISIT,
        RevisitOrderKind::Sources => LANE_SOURCE,
        RevisitOrderKind::Revisits => LANE_REVISIT,
    }
}

/// How many requests one domain's queue holds at most; the rest wait in
/// the run file until it drains.
pub(crate) const BOUND: usize = 64;

/// The table the queues journal each domain's wait in.
pub(crate) const TABLES: RunStateTables = RunStateTables {
    name: "goodfetch-frontier",
    statements: &["CREATE TABLE IF NOT EXISTS domains (
            key TEXT NOT NULL PRIMARY KEY,
            ready_at INTEGER,
            backoffs INTEGER NOT NULL
        ) STRICT"],
};

/// A request's rank within its domain and kind (ADRs 0004 and 0005).
/// Lower ranks go first. The latest `forefront` request precedes the
/// others, then higher priorities and earlier crawl positions win.
/// Compare IDs last to resolve any remaining tie.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
    forefront: Reverse<Option<i64>>,
    priority: Reverse<i64>,
    order: i64,
}

impl Place {
    /// The rank used both for a run-file refill and for live admission.
    #[must_use]
    pub fn of(request: &Waiting) -> Self {
        Self::new(request.forefront, request.priority, request.order)
    }

    pub(crate) fn new(forefront: bool, priority: i64, order: i64) -> Self {
        Self {
            forefront: Reverse(forefront.then_some(order)),
            priority: Reverse(priority),
            order,
        }
    }
}

/// Continuous-crawl lanes and share counters, boxed out of [`Domain`] so
/// batch crawls pay only a pointer for them (#3488).
#[derive(Debug, Default)]
struct RevisitLanes {
    sources: BTreeSet<(Place, String)>,
    revisits: BTreeSet<(Place, String)>,
    /// Starts on this domain while first visits were waiting, for enforcing
    /// `crawl.revisit.domain_share` (ADR 0004, ADR 0139).
    contested_starts: u64,
    /// Revisit starts on this domain while first visits were waiting.
    contested_revisit_starts: u64,
}

impl RevisitLanes {
    fn waiting_len(&self) -> usize {
        self.sources.len() + self.revisits.len()
    }

    fn is_empty(&self) -> bool {
        self.sources.is_empty() && self.revisits.is_empty()
    }
}

/// One domain's queue and state.
#[derive(Debug, Default)]
struct Domain {
    /// Waiting first-visit requests (the only lane used on batch crawls).
    first_visits: BTreeSet<(Place, String)>,
    /// Continuous-crawl source/revisit lanes and contested start counters;
    /// allocated lazily only when `crawl.continuous` is active.
    revisit: Option<Box<RevisitLanes>>,
    /// One bit per kind whose prefix may leave a tail in the run file.
    /// An arrival after that prefix might skip an unseen request, even
    /// when a previous admission has made space for it.
    outside: u8,
    in_flight: usize,
    ready_at: Option<Instant>,
    backoffs: u32,
    /// Until when the shared Politeness holds it, unless a wake comes
    /// first, and why; never journaled, since the Politeness file keeps
    /// its cause.
    held_until: Option<Instant>,
    held: Option<Held>,
    /// Whether the run file holds a row of it.
    journaled: bool,
    /// The Politeness rule's state of it, while the Run shares none: its
    /// backoff, the moment it waits until and the ceiling a 429 left it,
    /// its moments in milliseconds of wall time. Boxed lazily so healthy
    /// domains with clear state pay only a pointer (#3488).
    limits: Option<Box<Limits>>,
    /// The wait it was last counted under, by its place in
    /// [`DomainQueues::waits`], while it has waiting requests, and until
    /// when that wait lasts, if it ends by itself.
    counted: Option<(usize, Option<Instant>)>,
    /// Its turn, while it takes one ([`Turns`]).
    turn: Option<Turn>,
}

impl Domain {
    fn lane(&self, kind: RevisitOrderKind) -> Option<&BTreeSet<(Place, String)>> {
        match kind {
            RevisitOrderKind::FirstVisits => Some(&self.first_visits),
            RevisitOrderKind::Sources => self.revisit.as_deref().map(|lanes| &lanes.sources),
            RevisitOrderKind::Revisits => self.revisit.as_deref().map(|lanes| &lanes.revisits),
        }
    }

    fn lane_mut(&mut self, kind: RevisitOrderKind) -> &mut BTreeSet<(Place, String)> {
        match kind {
            RevisitOrderKind::FirstVisits => &mut self.first_visits,
            RevisitOrderKind::Sources => &mut self.revisit.get_or_insert_default().sources,
            RevisitOrderKind::Revisits => &mut self.revisit.get_or_insert_default().revisits,
        }
    }

    fn first_visits_waiting(&self) -> bool {
        !self.first_visits.is_empty() || self.outside & lane_bit(RevisitOrderKind::FirstVisits) != 0
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "contested start counts are bounded well below 2^53"
    )]
    fn share_allows_revisit(&self, domain_share: f64) -> bool {
        let (starts, revisits) = self
            .revisit
            .as_deref()
            .map_or((0, 0), |r| (r.contested_starts, r.contested_revisit_starts));
        domain_share > 0.0 && (revisits + 1) as f64 <= domain_share * (starts + 1) as f64 + 1e-12
    }

    /// Trim a longest lane, breaking ties against the later eligible kind.
    /// With at least three slots no kind loses its head. With fewer slots
    /// a capped revisit must yield to a kind that can take the next turn.
    fn longest_after(
        &self,
        incoming: RevisitOrderKind,
        order: RevisitOrder,
        domain_share: f64,
    ) -> RevisitOrderKind {
        order
            .kinds()
            .into_iter()
            .max_by_key(|&kind| {
                let len = self.lane(kind).map_or(0, BTreeSet::len) + usize::from(kind == incoming);
                let capped = len == 1
                    && kind == RevisitOrderKind::Revisits
                    && (incoming == RevisitOrderKind::FirstVisits || self.first_visits_waiting())
                    && !self.share_allows_revisit(domain_share);
                (len, capped)
            })
            .unwrap_or(incoming)
    }

    fn offer(
        &mut self,
        request: &Waiting,
        kind: RevisitOrderKind,
        trim: Option<RevisitOrderKind>,
        bound: usize,
    ) -> Placement {
        let place = Place::of(request);
        if (self.outside & lane_bit(kind) != 0 || trim == Some(kind))
            && self
                .lane(kind)
                .and_then(BTreeSet::last)
                .is_none_or(|(last, id)| (place, &request.id) > (*last, id))
        {
            self.outside |= lane_bit(kind);
            return Placement::Declined;
        }
        let placement = if let Some(trim) = trim
            && let Some((_, id)) = self.lane_mut(trim).pop_last()
        {
            self.outside |= lane_bit(trim);
            Placement::Displaced(id)
        } else {
            Placement::Queued
        };
        let requests = self.lane_mut(kind);
        requests.insert((place, request.id.clone()));
        // A reader may stop exactly at the bound without offering a tail.
        if requests.len() == bound {
            self.outside |= lane_bit(kind);
        }
        placement
    }

    /// Once the last known request of a truncated kind goes, its unseen
    /// head must compete before the domain gets another turn.
    fn take_drained_lanes(&mut self) -> bool {
        let before = self.outside;
        for kind in RevisitOrder::DEFAULT.kinds() {
            if self.outside & lane_bit(kind) != 0 && self.lane(kind).is_none_or(BTreeSet::is_empty)
            {
                self.outside &= !lane_bit(kind);
            }
        }
        self.outside != before
    }

    fn limits_clear(&self) -> bool {
        self.limits.as_deref().is_none_or(Limits::is_clear)
    }
}

/// Why a domain's waiting requests wait, as a Run's progress groups them:
/// ready, then held for each reason, by its place in
/// [`DomainQueues::waits`].
const WAITS: [Option<Held>; 5] = [
    None,
    Some(Held::Concurrency),
    Some(Held::Delay),
    Some(Held::BackOff),
    Some(Held::PolitenessFile),
];

/// The place of `held` in [`WAITS`].
fn place_of(held: Option<Held>) -> usize {
    match held {
        None => 0,
        Some(Held::Concurrency) => 1,
        Some(Held::Delay) => 2,
        Some(Held::BackOff) => 3,
        Some(Held::PolitenessFile) => 4,
    }
}

/// The domains counted under one wait, and their waiting requests.
#[derive(Debug, Default)]
struct Waits {
    requests: usize,
    domains: BTreeSet<String>,
}

fn domain_is_ready(domain: &Domain, now: Instant) -> bool {
    domain.held_until.is_none_or(|held_until| held_until <= now)
        && domain.ready_at.is_none_or(|ready_at| ready_at <= now)
        && !domain_is_full(domain)
}

/// Whether as many of its requests are in flight as the ceiling a 429
/// left it admits.
fn domain_is_full(domain: &Domain) -> bool {
    domain
        .limits
        .as_deref()
        .is_some_and(|limits| limits.is_full(domain.in_flight))
}

/// When it is ready, whatever the moment: once its hold and its wait
/// are over, and only once one of its requests ends while it is full.
fn domain_standing(domain: &Domain) -> Standing {
    if domain_is_full(domain) {
        return Standing::Full;
    }
    match [domain.ready_at, domain.held_until]
        .into_iter()
        .flatten()
        .max()
    {
        Some(from) => Standing::From(from),
        None => Standing::Ready,
    }
}

/// Total requests waiting across all lanes of this domain.
fn domain_waiting_len(domain: &Domain) -> usize {
    domain.first_visits.len()
        + domain
            .revisit
            .as_deref()
            .map_or(0, RevisitLanes::waiting_len)
}

/// Whether no request waits in any lane of this domain.
fn domain_waiting_empty(domain: &Domain) -> bool {
    domain.first_visits.is_empty() && domain.revisit.as_deref().is_none_or(RevisitLanes::is_empty)
}

/// Pops the next request to admit under `order` and `domain_share`
/// (ADR 0004, ADR 0139).
fn domain_pop_next(
    domain: &mut Domain,
    continuous: bool,
    order: RevisitOrder,
    domain_share: f64,
) -> Option<String> {
    if !continuous {
        return domain.first_visits.pop_first().map(|(_, id)| id);
    }
    let first_visits_waiting = domain.first_visits_waiting();
    if !first_visits_waiting && let Some(revisit) = domain.revisit.as_deref_mut() {
        revisit.contested_starts = 0;
        revisit.contested_revisit_starts = 0;
    }
    let revisit_allowed = !first_visits_waiting || domain.share_allows_revisit(domain_share);

    let chosen = order.kinds().into_iter().find(|&kind| {
        if kind == RevisitOrderKind::Revisits && !revisit_allowed {
            return false;
        }
        domain.lane(kind).is_some_and(|lane| !lane.is_empty())
    })?;
    let (_, id) = domain.lane_mut(chosen).pop_first()?;
    if first_visits_waiting {
        let revisit = domain.revisit.get_or_insert_default();
        revisit.contested_starts = revisit.contested_starts.saturating_add(1);
        if chosen == RevisitOrderKind::Revisits {
            revisit.contested_revisit_starts = revisit.contested_revisit_starts.saturating_add(1);
        }
    }
    Some(id)
}

/// Whether it holds nothing more at `now`: no request waiting or in
/// flight, no wait, and no backoff or ceiling it keeps itself.
fn domain_is_drained(domain: &Domain, now: Instant) -> bool {
    domain_waiting_empty(domain)
        && domain.in_flight == 0
        && domain_is_ready(domain, now)
        && domain.limits_clear()
}

/// Why its requests wait at `now`, and until when, if that wait ends by
/// itself: its hold while it lasts, for want of room when no reason
/// was given; its backoff while it lasts; for want of room while it is
/// full; else nothing.
fn domain_waits_at(domain: &Domain, now: Instant) -> (Option<Held>, Option<Instant>) {
    match (domain.held_until, domain.ready_at) {
        (Some(until), _) if until > now => {
            (Some(domain.held.unwrap_or(Held::Concurrency)), Some(until))
        }
        (_, Some(ready_at)) if ready_at > now => (Some(Held::BackOff), Some(ready_at)),
        _ if domain_is_full(domain) => (Some(Held::Concurrency), None),
        _ => (None, None),
    }
}

/// A crawl's per-domain queues.
///
/// They keep what a Run's progress shows of their waits as each change
/// comes, so reading it costs the changes since the last read and not a
/// walk of every domain (#1547): each domain with waiting requests is
/// counted under the wait it was last found in, a domain whose hold, wake,
/// end or queue changed is found anew at the next read, and so is one
/// whose wait ended by itself, which `expiring` orders by its end.
#[derive(Debug)]
pub struct DomainQueues {
    keys: DomainKeys,
    bound: usize,
    domains: BTreeMap<String, Domain>,
    /// The turns of the domains with a request waiting.
    turns: Turns,
    idle: BTreeSet<String>,
    ids: BTreeSet<String>,
    changed: BTreeSet<String>,
    entropy: SharedEntropy,
    /// What the Run waits for under its settings, which the queues back
    /// each domain off by while it shares no Politeness.
    waiting_for: politeness::Waits,
    /// A wall time and the monotonic reading taken with it, which the
    /// queues read each moment's wall time from: the last their Run gave.
    anchor: Option<(SystemTime, Instant)>,
    /// The requests waiting in every domain's queue.
    waiting: usize,
    /// The domains counted under each wait of [`WAITS`].
    waits: [Waits; 5],
    /// The domains to count anew at the next read.
    recount: BTreeSet<String>,
    /// The counted domains whose wait ends by itself, by when it ends.
    expiring: BTreeSet<(Instant, String)>,
    /// Domains fenced during a Partition handoff (ADR 0054): excluded from
    /// `turns` so no waiting request under a fenced key is admitted until
    /// unfenced.
    fenced: BTreeSet<String>,
    /// Whether `crawl.continuous` is active (enables per-kind turn order and
    /// `domain_share` capping; off on batch crawls).
    continuous: bool,
    /// Per-domain turn order (`crawl.revisit.order`, ADR 0004, ADR 0139).
    revisit_order: RevisitOrder,
    /// Maximum revisit share while first visits wait (`crawl.revisit.domain_share`).
    revisit_domain_share: f64,
}

impl DomainQueues {
    /// Empty queues keyed by `keys`, each holding at most `bound`, whose
    /// Politeness rule draws its backoffs from `entropy`, waiting as the
    /// catalog's defaults say until they take a Run's settings.
    pub fn new(keys: DomainKeys, bound: usize, entropy: Entropy) -> Self {
        Self {
            keys,
            bound,
            domains: BTreeMap::new(),
            turns: Turns::new(DomainOrder::default()),
            idle: BTreeSet::new(),
            ids: BTreeSet::new(),
            changed: BTreeSet::new(),
            entropy: SharedEntropy::new(entropy.into()),
            waiting_for: politeness::Waits::default(),
            anchor: None,
            waiting: 0,
            waits: Default::default(),
            recount: BTreeSet::new(),
            expiring: BTreeSet::new(),
            fenced: BTreeSet::new(),
            continuous: false,
            revisit_order: RevisitOrder::DEFAULT,
            revisit_domain_share: RevisitDomainShare::DEFAULT.get(),
        }
    }

    /// Configures Continuous crawl turn ordering and revisit share cap on these queues.
    #[must_use]
    pub const fn with_revisit_turn(mut self, order: RevisitOrder, domain_share: f64) -> Self {
        self.continuous = true;
        self.revisit_order = order;
        self.revisit_domain_share = domain_share;
        self
    }

    const fn normalized_lane(&self, raw: u8) -> RevisitOrderKind {
        match raw {
            LANE_SOURCE if self.continuous => RevisitOrderKind::Sources,
            LANE_REVISIT if self.continuous => RevisitOrderKind::Revisits,
            _ => RevisitOrderKind::FirstVisits,
        }
    }

    /// The wall time of the monotonic reading `at`, from the queues'
    /// anchor, which the first reading sets when their Run gave none.
    fn wall(&mut self, at: Instant) -> SystemTime {
        let (wall, read) = *self.anchor.get_or_insert((UNIX_EPOCH, at));
        if at >= read {
            goodfetch_engine::retry_after::saturating_add_wall(
                wall,
                at.saturating_duration_since(read),
            )
        } else {
            wall.checked_sub(read - at).unwrap_or(wall)
        }
    }

    /// `key` keeps its turn, as its state now stands.
    fn stand(&mut self, key: &str) {
        if self.fenced.contains(key) {
            return;
        }
        if let Some(domain) = self.domains.get_mut(key) {
            let standing = domain_standing(domain);
            self.turns
                .stand(&mut domain.turn, key, domain.in_flight, standing);
        }
    }

    /// How many domains it keeps state for; a released one counts no more.
    pub fn domains(&self) -> usize {
        self.domains.len()
    }

    /// The queue of `key` went from `before` waiting requests to `after`:
    /// the wait it is counted under counts them, a domain left with none is
    /// counted no more, and one that had none is counted at the next read.
    fn queue_changed(&mut self, key: &str, before: usize, after: usize) {
        self.waiting = self.waiting + after - before;
        if before == 0 && after > 0 {
            self.recount.insert(key.to_owned());
        }
        let Some(domain) = self.domains.get_mut(key) else {
            return;
        };
        let Some((place, ends)) = domain.counted else {
            return;
        };
        let waits = &mut self.waits[place];
        waits.requests = waits.requests + after - before;
        if after == 0 {
            waits.domains.remove(key);
            domain.counted = None;
            if let Some(ends) = ends {
                self.expiring.remove(&(ends, key.to_owned()));
            }
        }
    }

    /// Counts `key` under the wait it is in at `now`, in place of the one
    /// it was counted under; none when its queue holds nothing.
    fn recount(&mut self, key: &str, now: Instant) {
        let Some(domain) = self.domains.get_mut(key) else {
            return;
        };
        let requests = domain_waiting_len(domain);
        if let Some((place, ends)) = domain.counted.take() {
            let waits = &mut self.waits[place];
            waits.requests -= requests;
            waits.domains.remove(key);
            if let Some(ends) = ends {
                self.expiring.remove(&(ends, key.to_owned()));
            }
        }
        if requests == 0 {
            return;
        }
        let (held, ends) = domain_waits_at(domain, now);
        let place = place_of(held);
        domain.counted = Some((place, ends));
        let waits = &mut self.waits[place];
        waits.requests += requests;
        waits.domains.insert(key.to_owned());
        if let Some(ends) = ends {
            self.expiring.insert((ends, key.to_owned()));
        }
    }

    /// Releases each idle domain that holds nothing more at `now`: only a
    /// domain with no request waiting or in flight is idle.
    fn release_drained(&mut self, now: Instant) {
        let domains = &mut self.domains;
        let changed = &mut self.changed;
        self.idle.retain(|key| {
            let keep = domains
                .get(key)
                .is_some_and(|domain| !domain_is_drained(domain, now));
            if !keep
                && let Some((removed, domain)) = domains.remove_entry(key)
                && domain.journaled
            {
                changed.insert(removed);
            }
            keep
        });
    }

    fn apply_ending(&mut self, key: &str, now: Instant, ended: Ended, release_in_flight: bool) {
        let wall = self.wall(now);
        // The moment a shared Politeness named comes as `Until`, its rule
        // already applied; any other ending has the queues apply that rule
        // themselves, over the state they keep of the domain, as a Run
        // sharing no Politeness passes them every ending (ADR 0138).
        let ending = match ended {
            Ended::Done => Some(Ending::Done),
            Ended::BackOff(until) => Some(Ending::BackOff(until.map(|until| self.wall(until)))),
            Ended::Until(_) => None,
            Ended::TooManyRequests(until) => {
                Some(Ending::TooManyRequests(until.map(|until| self.wall(until))))
            }
        };
        let domain = self.domains.entry(key.to_owned()).or_default();
        if release_in_flight {
            domain.in_flight = domain.in_flight.saturating_sub(1);
        }
        if domain_waiting_empty(domain) && domain.in_flight == 0 {
            self.idle.insert(key.to_owned());
        }
        let backed_off = domain.backoffs > 0;
        let wall_now = milliseconds(wall);
        let others = u64::try_from(domain.in_flight).unwrap_or(u64::MAX);
        let wait_until = match ending {
            None => match ended {
                Ended::Until(until) => Some(until),
                _ => None,
            },
            Some(ending) => {
                // A request that ended well changes nothing of a domain
                // whose state is clear, so most endings draw no lock.
                if !(matches!(ending, Ending::Done) && domain.limits_clear()) {
                    let mut entropy = self.entropy.lock();
                    let limits = domain.limits.get_or_insert_default();
                    **limits =
                        limits.ended(others, ending, wall_now, &self.waiting_for, &mut entropy);
                }
                domain
                    .limits
                    .as_deref()
                    .and_then(|limits| limits.wait_duration(wall_now))
                    .map(|wait| goodfetch_engine::retry_after::saturating_add_instant(now, wait))
            }
        };
        domain.backoffs = match ended {
            Ended::Done => 0,
            Ended::BackOff(_) | Ended::TooManyRequests(_) if self.waiting_for.backs_off() => {
                domain.backoffs.saturating_add(1)
            }
            _ => domain.backoffs,
        };
        if let Some(until) = wait_until {
            domain.ready_at = Some(
                domain
                    .ready_at
                    .map_or(until, |ready_at| ready_at.max(until)),
            );
        } else if domain_is_ready(domain, now) {
            domain.ready_at = None;
        }
        if !self.fenced.contains(key) {
            let standing = domain_standing(domain);
            self.turns
                .stand(&mut domain.turn, key, domain.in_flight, standing);
        }
        if wait_until.is_some() || backed_off || domain.journaled {
            self.changed.insert(key.to_owned());
        }
        self.recount.insert(key.to_owned());
        self.release_drained(now);
    }
}

impl Gate for DomainQueues {
    fn key(&self, url: &str) -> String {
        self.keys.key(url)
    }

    fn keys(&self) -> Keys {
        let keys = self.keys.clone();
        Keys::new(move |url| keys.key(url))
    }

    fn bound(&self) -> usize {
        self.bound
    }

    fn enqueue(&mut self, request: Waiting) -> Placement {
        if self.bound == 0 || self.ids.contains(&request.id) {
            return Placement::Declined;
        }
        let lane = self.normalized_lane(request.lane);
        let domain = self.domains.entry(request.key.clone()).or_default();
        let before = domain_waiting_len(domain);
        let trim = (before == self.bound).then(|| {
            if self.continuous {
                domain.longest_after(lane, self.revisit_order, self.revisit_domain_share)
            } else {
                lane
            }
        });
        let placement = domain.offer(&request, lane, trim, self.bound);
        match &placement {
            Placement::Declined => return placement,
            Placement::Displaced(id) => {
                self.ids.remove(id);
            }
            Placement::Queued => {}
        }
        self.ids.insert(request.id);
        if before == 0 {
            self.idle.remove(&request.key);
            if !self.fenced.contains(&request.key) {
                let standing = domain_standing(domain);
                self.turns
                    .join(&mut domain.turn, &request.key, domain.in_flight, standing);
            }
        }
        let after = domain_waiting_len(domain);
        self.queue_changed(&request.key, before, after);
        placement
    }

    fn withdraw(&mut self, key: &str, id: &str) {
        let Some(domain) = self.domains.get_mut(key) else {
            return;
        };
        let before = domain_waiting_len(domain);
        if self.ids.contains(id) {
            domain.first_visits.retain(|(_, waiting)| waiting != id);
            if let Some(revisit) = domain.revisit.as_deref_mut() {
                revisit.sources.retain(|(_, waiting)| waiting != id);
                revisit.revisits.retain(|(_, waiting)| waiting != id);
            }
        }
        let after = domain_waiting_len(domain);
        if self.continuous {
            domain.take_drained_lanes();
        }
        if before == after {
            return;
        }
        self.ids.remove(id);
        if after == 0 {
            domain.outside = 0;
            self.turns.leave(&mut domain.turn);
            if domain.in_flight == 0 {
                self.idle.insert(key.to_owned());
            }
        }
        self.queue_changed(key, before, after);
    }

    fn fence_key(&mut self, key: &str) {
        self.fenced.insert(key.to_owned());
        if let Some(domain) = self.domains.get_mut(key) {
            self.turns.leave(&mut domain.turn);
        }
    }

    fn unfence_key(&mut self, key: &str) {
        if !self.fenced.remove(key) {
            return;
        }
        if let Some(domain) = self.domains.get_mut(key)
            && !domain_waiting_empty(domain)
        {
            let standing = domain_standing(domain);
            self.turns
                .join(&mut domain.turn, key, domain.in_flight, standing);
        }
    }

    fn remove_key(&mut self, key: &str) {
        self.fenced.remove(key);
        let Some(domain) = self.domains.get_mut(key) else {
            return;
        };
        let before = domain_waiting_len(domain);
        for (_, id) in std::mem::take(&mut domain.first_visits) {
            self.ids.remove(&id);
        }
        if let Some(revisit) = domain.revisit.as_deref_mut() {
            for (_, id) in std::mem::take(&mut revisit.sources) {
                self.ids.remove(&id);
            }
            for (_, id) in std::mem::take(&mut revisit.revisits) {
                self.ids.remove(&id);
            }
        }
        domain.outside = 0;
        self.turns.leave(&mut domain.turn);
        if domain.in_flight == 0 {
            self.idle.insert(key.to_owned());
        }
        self.queue_changed(key, before, 0);
    }

    fn in_flight(&self, key: &str) -> usize {
        self.domains.get(key).map_or(0, |domain| domain.in_flight)
    }

    fn known_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.domains.keys().cloned().collect();
        for key in &self.fenced {
            if !self.domains.contains_key(key) {
                keys.push(key.clone());
            }
        }
        keys
    }

    fn ready_at(&self, now: Instant) -> Option<Instant> {
        self.turns.ready_at(now)
    }

    fn next_key(&self, now: Instant) -> Option<String> {
        self.turns.next(now).map(str::to_owned)
    }

    fn waiting_under(&self, key: &str) -> usize {
        self.domains.get(key).map_or(0, domain_waiting_len)
    }

    fn hold(&mut self, key: &str, until: Instant, held: Held) {
        if let Some(domain) = self.domains.get_mut(key) {
            domain.held_until = Some(until);
            domain.held = Some(held);
            self.recount.insert(key.to_owned());
            self.stand(key);
        }
    }

    fn wake(&mut self, key: &str) {
        if let Some(domain) = self.domains.get_mut(key) {
            domain.held_until = None;
            domain.held = None;
            self.recount.insert(key.to_owned());
            self.stand(key);
        }
    }

    fn queued(&mut self, now: Instant, sample: usize) -> Vec<QueuedGroup> {
        while let Some((ends, _)) = self.expiring.first()
            && *ends <= now
        {
            if let Some((_, key)) = self.expiring.pop_first() {
                self.recount.insert(key);
            }
        }
        for key in std::mem::take(&mut self.recount) {
            self.recount(&key, now);
        }
        WAITS
            .iter()
            .zip(&self.waits)
            .filter(|(_, waits)| !waits.domains.is_empty())
            .map(|(held, waits)| QueuedGroup {
                held: *held,
                requests: waits.requests,
                keys: waits.domains.len(),
                sample: waits
                    .domains
                    .iter()
                    .take(sample)
                    .map(|key| {
                        let ends = self
                            .domains
                            .get(key)
                            .and_then(|domain| domain.counted)
                            .and_then(|(_, ends)| ends);
                        // A domain held for want of room waits for a wake,
                        // not for a known moment.
                        let shown = ends.filter(|_| *held != Some(Held::Concurrency));
                        (key.clone(), shown)
                    })
                    .collect(),
            })
            .collect()
    }

    fn waiting(&self) -> usize {
        self.waiting
    }

    fn rule(&self, settings: &Resolved) -> Option<SharedRule> {
        Some(SharedRule::new(DomainRule::of(
            settings,
            Arc::clone(&self.entropy),
        )))
    }

    fn admit(&mut self, now: Instant) -> Option<Admitted> {
        let key = self.turns.take(now)?;
        self.release_drained(now);
        let domain = self.domains.get_mut(&key)?;
        let before = domain_waiting_len(domain);
        let id = domain_pop_next(
            domain,
            self.continuous,
            self.revisit_order,
            self.revisit_domain_share,
        )?;
        domain.in_flight += 1;
        let refill = if domain_waiting_empty(domain) {
            domain.outside = 0;
            self.turns.leave(&mut domain.turn);
            Refill::QueueEmpty
        } else {
            let standing = domain_standing(domain);
            self.turns
                .join(&mut domain.turn, &key, domain.in_flight, standing);
            if self.continuous && domain.take_drained_lanes() {
                Refill::LaneDrained
            } else {
                Refill::None
            }
        };
        self.queue_changed(&key, before, before - 1);
        self.ids.remove(&id);
        Some(Admitted {
            id,
            key,
            refill,
            refused_until: None,
        })
    }

    fn ended(&mut self, key: &str, now: Instant, ended: Ended) {
        self.apply_ending(key, now, ended, true);
    }

    fn record_ending(&mut self, key: &str, now: Instant, ended: Ended) {
        self.apply_ending(key, now, ended, false);
    }

    fn journal(&mut self, wall: SystemTime, now: Instant) -> Option<Journal> {
        self.anchor = Some((wall, now));
        if self.changed.is_empty() {
            return None;
        }
        let rows: Vec<JournalRow> = std::mem::take(&mut self.changed)
            .into_iter()
            .map(|key| {
                let row = self.domains.get_mut(&key).and_then(|domain| {
                    let ready_at =
                        domain
                            .ready_at
                            .filter(|ready_at| *ready_at > now)
                            .map(|ready_at| {
                                milliseconds(goodfetch_engine::retry_after::saturating_add_wall(
                                    wall,
                                    ready_at.saturating_duration_since(now),
                                ))
                            });
                    domain.journaled = ready_at.is_some() || domain.backoffs > 0;
                    domain.journaled.then_some((ready_at, domain.backoffs))
                });
                (key, row)
            })
            .collect();
        Some(SealedBatch::of(JournalRows(rows)))
    }
}

/// A domain's key and its journal row: its wait's end in milliseconds of
/// wall time and its backoffs in a row, or none once released.
type JournalRow = (String, Option<(Option<i64>, u32)>);

/// The journal rows of the domains that changed, as memory holds them: a
/// Run-state batch's rows (ADR 0142).
struct JournalRows(Vec<JournalRow>);

impl BatchRows for JournalRows {
    fn write(self, writer: &BatchWriter<'_>) -> rusqlite::Result<()> {
        let mut held = writer.statement(
            "INSERT INTO domains (key, ready_at, backoffs) VALUES (?1, ?2, ?3)
             ON CONFLICT (key) DO UPDATE SET ready_at = ?2, backoffs = ?3",
        )?;
        let mut released = writer.statement("DELETE FROM domains WHERE key = ?1")?;
        for (key, row) in self.0 {
            match row {
                Some((ready_at, backoffs)) => held.write((&key, ready_at, backoffs))?,
                None => released.write([&key])?,
            }
        }
        Ok(())
    }
}

impl DomainQueues {
    /// Opens per-domain queues configured from `settings`, restoring persisted
    /// domain waits from `journal` anchored at `(wall, now)`.
    fn open(
        settings: &Resolved,
        journal: &Connection,
        wall: SystemTime,
        now: Instant,
        entropy: Entropy,
    ) -> rusqlite::Result<Self> {
        let mut queues = Self::new(DomainKeys::of(settings), BOUND, entropy);
        queues.waiting_for = politeness::Waits::of(settings);
        queues.turns = Turns::new(DomainOrder::of(settings));
        if settings.get::<bool>(&CRAWL_CONTINUOUS) {
            let order = RevisitOrder::read(settings.value(&CRAWL_REVISIT_ORDER))
                .unwrap_or(RevisitOrder::DEFAULT);
            let share = RevisitDomainShare::read(settings.value(&CRAWL_REVISIT_DOMAIN_SHARE))
                .unwrap_or(RevisitDomainShare::DEFAULT)
                .get();
            queues = queues.with_revisit_turn(order, share);
        }
        queues.anchor = Some((wall, now));
        let wall = milliseconds(wall);
        let mut rows = journal.prepare_cached("SELECT key, ready_at, backoffs FROM domains")?;
        let rows = rows.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, u32>(2)?,
            ))
        })?;
        for row in rows {
            let (key, ready_at, backoffs) = row?;
            let wait = ready_at
                .and_then(|ready_at| u64::try_from(ready_at.saturating_sub(wall)).ok())
                .filter(|wait| *wait > 0)
                .map(|wait| now + Duration::from_millis(wait));
            queues.idle.insert(key.clone());
            queues.domains.insert(
                key,
                Domain {
                    ready_at: wait,
                    backoffs,
                    journaled: true,
                    ..Domain::default()
                },
            );
        }
        Ok(queues)
    }
}

/// The gates Foxhound's composition passes in: each crawl's per-domain
/// queues, keyed under its `crawl.domain_keys` and served in its
/// `crawl.domain_order`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DomainGates;

impl Gates for DomainGates {
    fn keys(&self, settings: &Resolved) -> Keys {
        let keys = DomainKeys::of(settings);
        Keys::new(move |url| keys.key(url))
    }

    fn open(
        &self,
        settings: &Resolved,
        journal: &Connection,
        wall: SystemTime,
        now: Instant,
        entropy: Entropy,
    ) -> rusqlite::Result<Box<dyn Gate>> {
        Ok(Box::new(DomainQueues::open(
            settings, journal, wall, now, entropy,
        )?))
    }
}

#[cfg(test)]
mod tests;
