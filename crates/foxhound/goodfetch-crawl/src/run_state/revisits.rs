//! In-memory and spilled revisit schedule owned by the crawl's Run state
//! (ADR 0139, ADR 0142).
//!
//! Batch crawls allocate no revisit state and never query the schedule.
//!
//! On a Continuous crawl (`continuous == true`), it tracks every visited URL's
//! [`RevisitRow`] and due order in memory while within `run_state.memory.budget`,
//! and spills to the run file's `revisits` table (with an unwritten-batch
//! overlay) when the budget is 0 or exceeded — reading bounded windows through
//! the covering index and counting each reader fill on
//! `F3.revisits_due_window_reads`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::SystemTime;

use goodfetch_engine::admission::{Placement, Waiting};
use goodfetch_frontier::queue_position::QueuePosition;
use goodfetch_frontier::revisit::{
    self, DUE_WINDOW_LIMIT, DueEntry, DueKey, DueWindow, RevisitRow, ScheduledRevisit,
};
use goodfetch_frontier::{Place, SharedBudget};
use rusqlite::Connection;

use super::{RunState, StateError};
use crate::work_items::{CountedAs, Failure, Leased};

/// Estimated bytes held in memory for one cached revisit entry.
const ENTRY_BYTES: u64 = 256
    + size_of::<(bool, Place)>() as u64
    + size_of::<QueuePosition>() as u64
    + size_of::<Option<Arc<Leased>>>() as u64;

/// A visit and the lease it prepared. The complete schedule and the open
/// batch share the lease, including its Payload and the outcome to reopen.
/// A row loaded on resume reads its lease from the run file on admission.
#[derive(Clone)]
struct Visit {
    scheduled: ScheduledRevisit,
    next: Option<Arc<Leased>>,
}

impl Visit {
    fn bytes(&self) -> u64 {
        let Some(next) = &self.next else {
            return ENTRY_BYTES;
        };
        let outcome = next
            .revisit_previous_outcome
            .as_ref()
            .map_or(0, |(_, name)| name.len());
        let held = size_of::<Leased>() + super::lease_text_bytes(next) + outcome;
        ENTRY_BYTES.saturating_add(u64::try_from(held).unwrap_or(u64::MAX))
    }
}

/// What the Run state holds of its Continuous crawl revisits.
pub(super) struct RevisitTracker {
    /// Whether `crawl.continuous` is enabled for this Run.
    pub(super) enabled: bool,
    /// Full in-memory schedule while within `run_state.memory.budget`; `None`
    /// once spilled (or when `budget == 0`), in which case due windows are
    /// read from the run file through a reader.
    whole: Option<WholeRevisits>,
    /// Overlay of revisit rows written in open Run-state batches not yet
    /// acknowledged by readers, keyed by `work_item` ID with the commit count
    /// at which the write ran.
    unwritten: BTreeMap<String, (Visit, u64)>,
    /// What a spill leaves behind. Budget checks must stay independent
    /// of the number of visits in the open batch.
    unwritten_bytes: u64,
    /// First schedule date not offered to the gate. An empty schedule
    /// stays asleep until a visit, a site hint or a push supplies a date.
    next_due: Option<u64>,
    /// Keys with eligible work beyond their gate's resident prefixes.
    outside: HashMap<String, Tails>,
    /// Only accepted or leased revisits are excluded from due windows.
    active: HashMap<String, ActiveRevisit>,
    /// Domains for which `revisit_domain_behind` has already been warned once.
    behind_domains: HashSet<String>,
}

#[derive(Default)]
struct Tails {
    sources: Option<QueuePosition>,
    pages: Option<QueuePosition>,
}

enum ActiveRevisit {
    Queued(String, QueuePosition),
    InFlight,
}

/// Full in-memory revisit schedule within the Run's memory budget.
struct WholeRevisits {
    budget: SharedBudget,
    bytes: u64,
    rows: HashMap<String, Visit>,
    /// Global due index: `(next_visit_at_ms, domain_key, work_item_id)`.
    due_global: BTreeSet<(u64, String, String)>,
    /// A refill competes by lane and place, independent of the order of expiry.
    by_place: BTreeMap<String, BTreeSet<(bool, Place, String)>>,
}

impl WholeRevisits {
    fn new(budget: SharedBudget) -> Self {
        Self {
            budget,
            bytes: 0,
            rows: HashMap::new(),
            due_global: BTreeSet::new(),
            by_place: BTreeMap::new(),
        }
    }

    fn remove(&mut self, work_item: &str) {
        if let Some(visit) = self.rows.remove(work_item) {
            self.remove_due(&visit.scheduled);
            self.bytes = self.bytes.saturating_sub(visit.bytes());
        }
    }

    fn within(&self, beside: u64) -> bool {
        let cap = self.budget.bytes();
        cap > 0 && !self.budget.under_pressure() && self.bytes.saturating_add(beside) <= cap
    }

    fn remove_due(&mut self, scheduled: &ScheduledRevisit) {
        let row = &scheduled.row;
        let position = scheduled.position;
        if let Some(due) = row.next_visit_at {
            self.due_global
                .remove(&(due, row.domain_key.clone(), row.work_item.clone()));
            if let Some(domain_set) = self.by_place.get_mut(&row.domain_key) {
                domain_set.remove(&(position.source, position.place(), row.work_item.clone()));
                if domain_set.is_empty() {
                    self.by_place.remove(&row.domain_key);
                }
            }
        }
    }

    fn insert(&mut self, visit: Visit, beside: u64) -> bool {
        let row = &visit.scheduled.row;
        self.remove(&row.work_item);
        self.bytes = self.bytes.saturating_add(visit.bytes());
        if let Some(due) = row.next_visit_at {
            self.due_global
                .insert((due, row.domain_key.clone(), row.work_item.clone()));
            self.by_place
                .entry(row.domain_key.clone())
                .or_default()
                .insert((
                    visit.scheduled.position.source,
                    visit.scheduled.position.place(),
                    row.work_item.clone(),
                ));
        }
        self.rows.insert(row.work_item.clone(), visit);
        self.within(beside)
    }

    fn arrivals(&self, from: DueKey, now_ms: u64) -> DueWindow {
        let mut window = DueWindow::default();
        for (due, key, id) in self.due_global.range(from..) {
            if *due > now_ms || window.entries.len() == DUE_WINDOW_LIMIT {
                window.next = Some((*due, key.clone(), id.clone()));
                break;
            }
            if let Some(visit) = self.rows.get(id)
                && let Some(entry) = visit.scheduled.due_entry(now_ms)
            {
                window.entries.push(entry);
            }
        }
        window
    }

    fn refill(&self, key: &str, from: QueuePosition, now_ms: u64) -> DueWindow<QueuePosition> {
        let mut window = DueWindow {
            entries: Vec::new(),
            next: None,
        };
        if let Some(places) = self.by_place.get(key) {
            let start = (from.source, from.place(), String::new());
            for (source, _, id) in places.range(start..) {
                if *source != from.source {
                    break;
                }
                if let Some(visit) = self.rows.get(id)
                    && let Some(entry) = visit.scheduled.due_entry(now_ms)
                {
                    if window.entries.len() == DUE_WINDOW_LIMIT {
                        window.next = Some(entry.position);
                        break;
                    }
                    window.entries.push(entry);
                }
            }
        }
        window
    }
}

/// Opening state read once when a crawl opens/resumes.
pub(crate) struct OpenedRevisits {
    enabled: bool,
    whole: Option<WholeRevisits>,
}

impl OpenedRevisits {
    /// Disabled tracker for batch crawls (zero queries, zero allocations).
    pub(super) fn disabled() -> Self {
        Self {
            enabled: false,
            whole: None,
        }
    }

    /// Reads persisted `revisits` rows on Continuous crawl open/resume,
    /// keeping them in memory when within `budget` beside `beside` bytes.
    ///
    /// # Errors
    ///
    /// Returns SQLite errors from reading `revisits`.
    pub(super) fn read(
        connection: &Connection,
        budget: Option<SharedBudget>,
        beside: u64,
    ) -> rusqlite::Result<Self> {
        let Some(budget) = budget else {
            return Ok(Self {
                enabled: true,
                whole: None,
            });
        };
        let cap = budget.bytes();
        if cap == 0 || beside > cap {
            return Ok(Self {
                enabled: true,
                whole: None,
            });
        }
        let mut whole = WholeRevisits::new(budget);
        let complete = revisit::load_schedule(connection, |scheduled| {
            whole.insert(
                Visit {
                    scheduled,
                    next: None,
                },
                beside,
            )
        })?;
        Ok(Self {
            enabled: true,
            whole: complete.then_some(whole),
        })
    }
}

impl RevisitTracker {
    /// Builds the tracker from [`OpenedRevisits`].
    pub(super) fn from_opened(opened: OpenedRevisits) -> Self {
        Self {
            enabled: opened.enabled,
            whole: opened.whole,
            unwritten: BTreeMap::new(),
            unwritten_bytes: 0,
            next_due: opened.enabled.then_some(0),
            outside: HashMap::new(),
            active: HashMap::new(),
            behind_domains: HashSet::new(),
        }
    }

    /// Drops unwritten-batch overlay entries that readers can now see.
    pub(super) fn seen(&mut self, committed: u64) {
        self.unwritten.retain(|_, (visit, wrote)| {
            if *wrote >= committed {
                return true;
            }
            self.unwritten_bytes = self.unwritten_bytes.saturating_sub(visit.bytes());
            false
        });
    }

    /// Drops all unwritten-batch overlay entries after `seal()`.
    pub(super) fn sealed(&mut self) {
        self.unwritten.clear();
        self.unwritten_bytes = 0;
    }

    /// Spills the cached in-memory revisit schedule under memory pressure or
    /// budget exhaustion, keeping the unwritten-batch overlay until sealed.
    pub(super) fn spill(&mut self) {
        self.whole = None;
    }

    /// Approximate bytes retained by the in-memory revisit schedule and
    /// unwritten-batch overlay.
    pub(super) fn bytes(&self) -> u64 {
        if let Some(whole) = &self.whole {
            // The complete schedule already counts the shared leases.
            let rows = u64::try_from(self.unwritten.len()).unwrap_or(u64::MAX);
            return whole.bytes.saturating_add(rows.saturating_mul(ENTRY_BYTES));
        }
        self.unwritten_bytes
    }

    fn visit(&self, work_item: &str) -> Option<&Visit> {
        self.unwritten
            .get(work_item)
            .map(|(visit, _)| visit)
            .or_else(|| self.whole.as_ref()?.rows.get(work_item))
    }

    pub(super) fn scheduled(&self, work_item: &str) -> Option<&ScheduledRevisit> {
        Some(&self.visit(work_item)?.scheduled)
    }

    pub(super) fn previous_row(&self, work_item: &str) -> Option<&RevisitRow> {
        self.scheduled(work_item).map(|scheduled| &scheduled.row)
    }

    /// Records a committed (or unchanged/failed/gone) attempt's updated
    /// [`RevisitRow`] and caches its [`Leased`] template while in memory.
    pub(super) fn record_committed(
        &mut self,
        leased: Leased,
        row: RevisitRow,
        outcome: CountedAs,
        committed: u64,
        beside: impl FnOnce() -> u64,
    ) {
        if !self.enabled {
            return;
        }
        self.active.remove(&row.work_item);
        let position = leased.queue_position();
        let mut next = leased.for_revisit();
        next.revisit_row = None;
        next.revisit_previous_outcome = (!position.source).then_some(outcome);
        let visit = Visit {
            scheduled: ScheduledRevisit { row, position },
            next: Some(Arc::new(next)),
        };
        self.update(visit, committed, beside);
    }

    /// Marks an unsuccessful revisit attempt as no longer active in flight.
    pub(super) fn settled_unsuccessful(&mut self, work_item: &str) {
        self.active.remove(work_item);
    }

    /// Whether the tracker holds its full schedule in memory (0 SQL reads).
    pub(super) fn holds_whole(&mut self, beside: impl FnOnce() -> u64) -> bool {
        if self
            .whole
            .as_ref()
            .is_some_and(|whole| !whole.within(beside()))
        {
            self.spill();
        }
        self.whole.is_some()
    }

    /// A committed row cannot compete with the same ID's newer date. Offer
    /// changes in the open batch once, independently of the number of reads.
    fn offer_unwritten(
        &mut self,
        domain: Option<&str>,
        first: u64,
        now_ms: u64,
        mut next: Option<u64>,
        mut place: impl FnMut(Waiting) -> Placement,
    ) -> Option<u64> {
        let mut due = Vec::new();
        for (visit, _) in self.unwritten.values() {
            let scheduled = &visit.scheduled;
            if domain.is_some_and(|key| scheduled.row.domain_key != key) {
                continue;
            }
            if let Some(at) = scheduled.row.next_visit_at.filter(|&at| at >= first) {
                if at > now_ms {
                    next = Some(next.map_or(at, |date| date.min(at)));
                } else if let Some(entry) = scheduled.due_entry(now_ms) {
                    due.push(entry);
                }
            }
        }
        due.sort_unstable_by(|a, b| {
            (a.next_visit_at, &a.domain_key, &a.work_item).cmp(&(
                b.next_visit_at,
                &b.domain_key,
                &b.work_item,
            ))
        });
        for entry in due {
            self.queue_due(entry, &mut place);
        }
        next
    }

    /// Retain the earliest missing place in each of the two kinds of
    /// scheduled work. A pending source can displace a scheduled source.
    fn defer(&mut self, key: String, position: QueuePosition) {
        let tails = self.outside.entry(key).or_default();
        let first = if position.source {
            &mut tails.sources
        } else {
            &mut tails.pages
        };
        if first.is_none_or(|old| position.place() < old.place()) {
            *first = Some(position);
        }
    }

    pub(super) fn enqueued(&mut self, placement: Placement) {
        if let Placement::Displaced(id) = placement
            && let Some((key, position)) = self.dequeue(&id)
        {
            self.defer(key, position);
        }
    }

    fn queue_due(&mut self, entry: DueEntry, place: impl FnOnce(Waiting) -> Placement) {
        if self.active.contains_key(&entry.work_item) {
            return;
        }
        let id = entry.work_item.clone();
        let key = entry.domain_key.clone();
        let position = entry.position;
        match place(entry.into_waiting()) {
            Placement::Declined => self.defer(key, position),
            accepted => {
                self.enqueued(accepted);
                self.active.insert(id, ActiveRevisit::Queued(key, position));
            }
        }
    }

    /// Whether any due revisit is currently queued waiting in `admission`
    /// (not yet leased in flight).
    pub(super) fn has_queued(&self) -> bool {
        self.active
            .values()
            .any(|active| matches!(active, ActiveRevisit::Queued(..)))
    }

    /// Whether `domain_key` currently has a due revisit queued waiting in `admission`.
    pub(super) fn has_queued_for(&self, domain_key: &str) -> bool {
        self.active
            .values()
            .any(|active| matches!(active, ActiveRevisit::Queued(key, _) if key == domain_key))
    }

    /// Marks `domain_key` as having fallen behind under Politeness, returning
    /// `true` only the first time for this domain.
    pub(super) fn mark_behind(&mut self, domain_key: &str) -> bool {
        self.behind_domains.insert(domain_key.to_owned())
    }

    /// An admitted revisit is outside the queue, even if the corresponding
    /// lease is no longer available. Only a successful lease puts it in flight.
    pub(super) fn dequeue(&mut self, id: &str) -> Option<(String, QueuePosition)> {
        let ActiveRevisit::Queued(..) = self.active.get(id)? else {
            return None;
        };
        match self.active.remove(id)? {
            ActiveRevisit::Queued(key, position) => Some((key, position)),
            ActiveRevisit::InFlight => None,
        }
    }

    pub(super) fn leased(&mut self, id: String) {
        self.active.insert(id, ActiveRevisit::InFlight);
    }

    /// The work item changed between admission and the lease read.
    pub(super) fn recheck(&mut self) {
        self.next_due = Some(0);
    }

    pub(super) fn cached_lease(&self, id: &str) -> Option<Leased> {
        let visit = self.visit(id)?;
        let mut lease = visit.next.as_deref()?.clone();
        lease.revisit_row = Some(visit.scheduled.row.clone());
        Some(lease)
    }

    /// Cancels all queued-but-unleased revisits (called on `run.finish()`).
    pub(super) fn drop_unleased(&mut self, mut withdraw: impl FnMut(&str, &str)) {
        self.active.retain(|id, active| match active {
            ActiveRevisit::Queued(key, _) => {
                withdraw(key, id);
                false
            }
            ActiveRevisit::InFlight => true,
        });
    }

    pub(super) fn remove_domain(&mut self, domain_key: &str) {
        self.outside.remove(domain_key);
        self.active.retain(
            |_, active| !matches!(active, ActiveRevisit::Queued(key, _) if key == domain_key),
        );
    }

    /// A site hint changes the date while keeping the prepared lease.
    pub(super) fn update_schedule(
        &mut self,
        scheduled: ScheduledRevisit,
        committed: u64,
        beside: impl FnOnce() -> u64,
    ) {
        if !self.enabled {
            return;
        }
        let next = self
            .visit(&scheduled.row.work_item)
            .and_then(|visit| visit.next.clone());
        self.update(Visit { scheduled, next }, committed, beside);
    }

    fn update(&mut self, visit: Visit, committed: u64, beside: impl FnOnce() -> u64) {
        if let Some(due) = visit.scheduled.row.next_visit_at {
            self.next_due = Some(self.next_due.map_or(due, |next| next.min(due)));
        }
        if let Some(whole) = &mut self.whole
            && !whole.insert(visit.clone(), beside())
        {
            self.spill();
        }
        self.unwritten_bytes = self.unwritten_bytes.saturating_add(visit.bytes());
        if let Some((old, _)) = self
            .unwritten
            .insert(visit.scheduled.row.work_item.clone(), (visit, committed))
        {
            self.unwritten_bytes = self.unwritten_bytes.saturating_sub(old.bytes());
        }
    }

    /// Removes forgotten work items from the in-memory revisit schedule
    /// (`crawl.continuous.forget_after`, ADR 0139).
    pub(super) fn forget(&mut self, work_items: &[String]) {
        if work_items.is_empty() {
            return;
        }
        for id in work_items {
            if let Some(whole) = &mut self.whole {
                whole.remove(id);
            }
            if let Some((visit, _)) = self.unwritten.remove(id) {
                self.unwritten_bytes = self.unwritten_bytes.saturating_sub(visit.bytes());
            }
            self.active.remove(id);
        }
    }
}

/// The gate may refuse either a pending item or an ended item due again.
pub(super) struct Refusal {
    pub(super) id: String,
    pub(super) failure: Failure,
    pub(super) until: SystemTime,
    pub(super) scheduled: bool,
}

impl RunState {
    /// Record refused admissions before refilling their domains. Only an
    /// item actually claimed in the writer earns a new outcome.
    pub(crate) async fn end_unsent(
        &mut self,
        refused: impl IntoIterator<Item = (String, Failure, SystemTime)>,
        ended_at: SystemTime,
        on_error: impl Fn(&str) -> Option<u64> + Send + 'static,
    ) -> Result<usize, StateError> {
        let unsent: Vec<_> = refused
            .into_iter()
            .map(|(id, failure, until)| Refusal {
                scheduled: self.revisits.dequeue(&id).is_some(),
                id,
                failure,
                until,
            })
            .collect();
        let asked = unsent.len();
        let ran = self
            .stored
            .end_unsent(unsent, ended_at, self.revisits.enabled.then_some(on_error))
            .await?;
        let ended = ran.answer.ended.len();
        if ended < asked {
            self.revisits.recheck();
        }
        self.changed(ran.answer.changed);
        self.gone(ran.answer.ended.into_iter().map(|id| (id, ran.commits)));
        for (leased, row, outcome) in ran.answer.visits {
            self.record_revisit(leased, row, outcome, ran.commits);
        }
        Ok(ended)
    }

    /// Offer every expiry before choosing a domain. A held key retains
    /// its own queue, without blocking the next time window.
    pub(crate) async fn enqueue_due_revisits(
        &mut self,
        now_ms: u64,
        mut place: impl FnMut(Waiting) -> Placement,
    ) -> Result<(), StateError> {
        let Some(first) = self.revisits.next_due.filter(|&due| due <= now_ms) else {
            return Ok(());
        };
        self.revisits.seen(self.stored.commits());
        let resident = self.revisits.holds_whole(|| self.stored.frontier_bytes());
        let mut from = (first, String::new(), String::new());
        let next = loop {
            let window = if let Some(whole) = &self.revisits.whole {
                whole.arrivals(from, now_ms)
            } else {
                self.stored.revisit_due_window(from, now_ms).await?
            };
            for entry in window.entries {
                if resident || !self.revisits.unwritten.contains_key(&entry.work_item) {
                    self.revisits.queue_due(entry, &mut place);
                }
            }
            match window.next {
                Some(cursor) if cursor.0 <= now_ms => from = cursor,
                wake => break wake.map(|(due, _, _)| due),
            }
        };
        self.revisits.next_due = if resident {
            next
        } else {
            self.revisits
                .offer_unwritten(None, first, now_ms, next, place)
        };
        Ok(())
    }

    /// The gate still owns the other lanes, their share and the next turn.
    pub(crate) async fn refill_revisits(
        &mut self,
        key: &str,
        now_ms: u64,
        mut place: impl FnMut(Waiting) -> Placement,
    ) -> Result<(), StateError> {
        let Some(tails) = self.revisits.outside.remove(key) else {
            return Ok(());
        };
        self.revisits.seen(self.stored.commits());
        let resident = self.revisits.holds_whole(|| self.stored.frontier_bytes());
        for mut from in [tails.sources, tails.pages].into_iter().flatten() {
            let mut offered = 0;
            loop {
                let window = if let Some(whole) = &self.revisits.whole {
                    whole.refill(key, from, now_ms)
                } else {
                    self.stored
                        .revisit_refill(key.to_owned(), from, now_ms)
                        .await?
                };
                for entry in window.entries {
                    if self.revisits.active.contains_key(&entry.work_item)
                        || (!resident && self.revisits.unwritten.contains_key(&entry.work_item))
                    {
                        continue;
                    }
                    self.revisits.queue_due(entry, &mut place);
                    offered += 1;
                }
                let Some(next) = window.next else { break };
                if offered >= DUE_WINDOW_LIMIT {
                    self.revisits.defer(key.to_owned(), next);
                    break;
                }
                from = next;
            }
        }
        if !resident {
            self.revisits
                .offer_unwritten(Some(key), 0, now_ms, None, place);
        }
        Ok(())
    }

    /// First schedule date the gate has not yet considered, also after a spill.
    pub(crate) fn next_revisit_due_at(&self) -> Option<u64> {
        self.revisits.next_due
    }
}
