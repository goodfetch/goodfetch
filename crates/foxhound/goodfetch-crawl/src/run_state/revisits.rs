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
use goodfetch_frontier::{Place, SharedBudget, hash_table_bytes};
use rusqlite::Connection;

use super::{
    ResidentBytes, RunState, StateError, lease_heap_bytes, revisit_text_bytes, tree_bytes,
};
use crate::work_items::{CountedAs, Failure, Leased};

/// A visit and the lease it prepared. The complete schedule and the open
/// batch share the row and its lease, including validators and Payload.
/// A row loaded on resume reads its lease from the run file on admission.
struct Visit {
    scheduled: ScheduledRevisit,
    next: Option<Arc<Leased>>,
}

impl Visit {
    /// Both maps own the same key and visit. Only the due indexes own
    /// additional copies of their text.
    fn indexed(self) -> (Arc<str>, Arc<Self>) {
        (
            Arc::from(self.scheduled.row.work_item.as_str()),
            Arc::new(self),
        )
    }

    fn bytes(&self) -> u64 {
        let row = &self.scheduled.row;
        let lease = self
            .next
            .as_ref()
            .map_or(0, |next| size_of::<Leased>() + lease_heap_bytes(next));
        let held = size_of::<Self>() + revisit_text_bytes(row) + row.work_item.len() + lease;
        u64::try_from(held).unwrap_or(u64::MAX)
    }

    fn indexed_bytes(&self) -> u64 {
        let row = &self.scheduled.row;
        let indexes = if row.next_visit_at.is_some() {
            row.domain_key.len() + 2 * row.work_item.len()
        } else {
            0
        };
        self.bytes()
            .saturating_add(u64::try_from(indexes).unwrap_or(u64::MAX))
    }
}

fn due_order(entry: &DueEntry) -> (u64, &str, &str) {
    (entry.next_visit_at, &entry.domain_key, &entry.work_item)
}

/// What the Run state holds of its Continuous crawl revisits.
pub(super) struct RevisitTracker {
    /// Whether `crawl.continuous` is enabled for this Run.
    pub(super) enabled: bool,
    /// Full in-memory schedule while within `run_state.memory.budget`; `None`
    /// once spilled (or when `budget == 0`), in which case due windows are
    /// read from the run file through a reader.
    whole: Option<WholeRevisits>,
    /// Only changes made at `seen_commits` can still be invisible to readers.
    unwritten: BTreeMap<Arc<str>, Arc<Visit>>,
    /// What a spill leaves behind. Budget checks must stay independent
    /// of the number of visits in the open batch.
    unwritten_bytes: u64,
    /// Prune once per acknowledged batch, even when no visit is due.
    seen_commits: u64,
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

type ByPlace = (bool, Place, String);

/// A domain owns one key and one tree even with a single visit. Only
/// the affected domain's size changes when a visit moves.
fn domain_bytes(key: &str, count: usize) -> u64 {
    if count == 0 {
        return 0;
    }
    (key.len() + tree_bytes::<ByPlace>(count)) as u64
}

/// Full in-memory revisit schedule within the Run's memory budget.
struct WholeRevisits {
    resident: ResidentBytes,
    /// Visits, index text and per-domain trees. The sizes of the three
    /// top-level collections are available directly when reporting.
    held: u64,
    rows: HashMap<Arc<str>, Arc<Visit>>,
    /// Global due index: `(next_visit_at_ms, domain_key, work_item_id)`.
    due_global: BTreeSet<DueKey>,
    /// A refill competes by lane and place, independent of the order of expiry.
    by_place: BTreeMap<String, BTreeSet<ByPlace>>,
}

impl WholeRevisits {
    fn new(budget: SharedBudget) -> Self {
        Self {
            resident: ResidentBytes::new(budget),
            held: 0,
            rows: HashMap::new(),
            due_global: BTreeSet::new(),
            by_place: BTreeMap::new(),
        }
    }

    fn remove(&mut self, work_item: &str) {
        if let Some(visit) = self.rows.remove(work_item) {
            self.remove_due(&visit.scheduled);
            self.held = self.held.saturating_sub(visit.indexed_bytes());
            self.report();
        }
    }

    fn report(&mut self) {
        let tables = hash_table_bytes::<(Arc<str>, Arc<Visit>)>(self.rows.capacity())
            + tree_bytes::<DueKey>(self.due_global.len())
            + tree_bytes::<(String, BTreeSet<ByPlace>)>(self.by_place.len());
        self.resident.set(self.held.saturating_add(tables as u64));
    }

    fn remove_due(&mut self, scheduled: &ScheduledRevisit) {
        let row = &scheduled.row;
        let position = scheduled.position;
        if let Some(due) = row.next_visit_at {
            self.due_global
                .remove(&(due, row.domain_key.clone(), row.work_item.clone()));
            if let Some(domain_set) = self.by_place.get_mut(&row.domain_key) {
                let before = domain_bytes(&row.domain_key, domain_set.len());
                domain_set.remove(&(position.source, position.place(), row.work_item.clone()));
                let released = before - domain_bytes(&row.domain_key, domain_set.len());
                self.held = self.held.saturating_sub(released);
                if domain_set.is_empty() {
                    self.by_place.remove(&row.domain_key);
                }
            }
        }
    }

    fn insert(&mut self, id: Arc<str>, visit: Arc<Visit>, beside: u64) -> bool {
        let row = &visit.scheduled.row;
        self.remove(&row.work_item);
        self.held = self.held.saturating_add(visit.indexed_bytes());
        if let Some(due) = row.next_visit_at {
            self.due_global
                .insert((due, row.domain_key.clone(), row.work_item.clone()));
            let places = self.by_place.entry(row.domain_key.clone()).or_default();
            let before = domain_bytes(&row.domain_key, places.len());
            places.insert((
                visit.scheduled.position.source,
                visit.scheduled.position.place(),
                row.work_item.clone(),
            ));
            let growth = domain_bytes(&row.domain_key, places.len()) - before;
            self.held = self.held.saturating_add(growth);
        }
        self.rows.insert(id, visit);
        self.report();
        self.resident.fits(beside)
    }

    fn arrivals(&self, from: DueKey, now_ms: u64) -> DueWindow {
        let mut window = DueWindow::default();
        for (due, key, id) in self.due_global.range(from..) {
            if *due > now_ms || window.entries.len() == DUE_WINDOW_LIMIT {
                window.next = Some((*due, key.clone(), id.clone()));
                break;
            }
            if let Some(visit) = self.rows.get(id.as_str())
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
                if let Some(visit) = self.rows.get(id.as_str())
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
        let mut whole = WholeRevisits::new(budget);
        if !whole.resident.fits(beside) {
            return Ok(Self {
                enabled: true,
                whole: None,
            });
        }
        let complete = revisit::load_schedule(connection, |scheduled| {
            let (id, visit) = Visit {
                scheduled,
                next: None,
            }
            .indexed();
            whole.insert(id, visit, beside)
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
            seen_commits: 0,
            next_due: opened.enabled.then_some(0),
            outside: HashMap::new(),
            active: HashMap::new(),
            behind_domains: HashSet::new(),
        }
    }

    /// Drops unwritten-batch overlay entries that readers can now see.
    fn seen(&mut self, committed: u64) {
        if committed > self.seen_commits {
            self.sealed();
            self.seen_commits = committed;
        }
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
        // The schedule already counts every shared visit and lookup key.
        let held = self
            .whole
            .as_ref()
            .map_or(self.unwritten_bytes, |whole| whole.resident.bytes());
        let tree = tree_bytes::<(Arc<str>, Arc<Visit>)>(self.unwritten.len());
        held.saturating_add(tree as u64)
    }

    fn visit(&self, work_item: &str) -> Option<&Visit> {
        self.unwritten
            .get(work_item)
            .or_else(|| self.whole.as_ref()?.rows.get(work_item))
            .map(Arc::as_ref)
    }

    /// Records a committed (or unchanged/failed/gone) attempt's updated
    /// [`RevisitRow`] and caches its [`Leased`] template while in memory.
    fn record_committed(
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

    pub(super) fn settled(&mut self, work_item: &str) {
        self.active.remove(work_item);
    }

    /// Recheck the schedule after other parts of the Frontier grow.
    pub(super) fn spill_if_over_budget(&mut self, beside: impl FnOnce() -> u64) {
        if self
            .whole
            .as_ref()
            .is_some_and(|whole| !whole.resident.fits(beside()))
        {
            self.spill();
        }
    }

    /// A file window can still contain the previous date of a changed visit.
    fn shadows(&self, id: &str) -> bool {
        self.whole.is_none() && self.unwritten.contains_key(id)
    }

    /// A committed row cannot compete with the same ID's newer date. Offer
    /// changes in the open batch once, independently of the number of reads.
    fn unwritten_window(&self, domain: Option<&str>, first: u64, now_ms: u64) -> DueWindow<u64> {
        let mut window = DueWindow::default();
        if self.whole.is_some() {
            return window;
        }
        for visit in self.unwritten.values() {
            let scheduled = &visit.scheduled;
            if domain.is_some_and(|key| scheduled.row.domain_key != key) {
                continue;
            }
            if let Some(at) = scheduled.row.next_visit_at.filter(|&at| at >= first) {
                if at > now_ms {
                    window.next = Some(window.next.map_or(at, |date: u64| date.min(at)));
                } else if let Some(entry) = scheduled.due_entry(now_ms) {
                    window.entries.push(entry);
                }
            }
        }
        window
            .entries
            .sort_unstable_by(|a, b| due_order(a).cmp(&due_order(b)));
        window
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

    pub(super) fn remove_domain(&mut self, domain_key: &str) {
        self.outside.remove(domain_key);
        self.active.retain(
            |_, active| !matches!(active, ActiveRevisit::Queued(key, _) if key == domain_key),
        );
    }

    /// A site hint changes the date while keeping the prepared lease.
    fn update_schedule(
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
        self.seen(committed);
        if let Some(due) = visit.scheduled.row.next_visit_at {
            self.next_due = Some(self.next_due.map_or(due, |next| next.min(due)));
        }
        let (id, visit) = visit.indexed();
        if let Some(whole) = &mut self.whole
            && !whole.insert(Arc::clone(&id), Arc::clone(&visit), beside())
        {
            self.spill();
        }
        // A late answer may already be visible to readers.
        if committed < self.seen_commits {
            return;
        }
        self.unwritten_bytes = self.unwritten_bytes.saturating_add(visit.bytes());
        // A map replacement keeps the old key. Remove it first so that
        // the overlay and the schedule still share the new allocation.
        self.remove_unwritten(&id);
        self.unwritten.insert(id, visit);
    }

    fn remove_unwritten(&mut self, id: &str) {
        if let Some(visit) = self.unwritten.remove(id) {
            self.unwritten_bytes = self.unwritten_bytes.saturating_sub(visit.bytes());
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
            self.remove_unwritten(id);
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
    pub(crate) fn scheduled_revisit(&self, id: &str) -> Option<&ScheduledRevisit> {
        Some(&self.revisits.visit(id)?.scheduled)
    }

    pub(crate) fn revisit_row(&self, id: &str) -> Option<&RevisitRow> {
        Some(&self.scheduled_revisit(id)?.row)
    }

    /// The Run's pending cache and the schedule share a single budget.
    pub(crate) fn record_revisit(
        &mut self,
        leased: Leased,
        row: RevisitRow,
        outcome: CountedAs,
        committed: u64,
    ) {
        self.revisits
            .record_committed(leased, row, outcome, committed, || {
                self.stored.frontier_bytes()
            });
    }

    /// A pending request can displace an accepted revisit. Save its place
    /// for the next refill before offering another request to the gate.
    pub(crate) fn enqueue_pending(
        &mut self,
        items: impl IntoIterator<Item = Waiting>,
        mut place: impl FnMut(Waiting) -> Placement,
    ) {
        for item in items {
            self.revisits.enqueued(place(item));
        }
    }

    /// A due source can displace a pending one. Restore each affected
    /// queue before the next admission, even if a page still waits there.
    #[must_use]
    pub(crate) fn drop_unleased_revisits(
        &mut self,
        mut withdraw: impl FnMut(&str, &str),
    ) -> BTreeSet<String> {
        let mut keys = BTreeSet::new();
        self.revisits.active.retain(|id, active| match active {
            ActiveRevisit::Queued(key, position) => {
                withdraw(key, id);
                if position.source {
                    keys.insert(key.clone());
                }
                false
            }
            ActiveRevisit::InFlight => true,
        });
        self.revisits.outside.clear();
        keys
    }

    pub(crate) fn bring_revisit_forward(&mut self, scheduled: ScheduledRevisit, committed: u64) {
        self.revisits
            .update_schedule(scheduled, committed, || self.stored.frontier_bytes());
    }

    pub(crate) fn forget_revisits(&mut self, work_items: &[String]) {
        self.revisits.forget(work_items);
    }

    pub(crate) fn has_queued_revisits(&self) -> bool {
        self.revisits
            .active
            .values()
            .any(|entry| matches!(entry, ActiveRevisit::Queued(..)))
    }

    pub(crate) fn has_queued_revisit_for(&self, domain_key: &str) -> bool {
        self.revisits
            .active
            .values()
            .any(|entry| matches!(entry, ActiveRevisit::Queued(key, _) if key == domain_key))
    }

    /// Warn once per domain for the duration of a Run.
    pub(crate) fn mark_revisit_domain_behind(&mut self, domain_key: &str) -> bool {
        self.revisits.behind_domains.insert(domain_key.to_owned())
    }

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
        if self.revisits.enabled && ended < asked {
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
        self.revisits.seen(self.stored.commits());
        let Some(first) = self.revisits.next_due.filter(|&due| due <= now_ms) else {
            return Ok(());
        };
        self.revisits
            .spill_if_over_budget(|| self.stored.frontier_bytes());
        let batch = self.revisits.unwritten_window(None, first, now_ms);
        let mut changes = batch.entries.into_iter().peekable();
        let mut from = (first, String::new(), String::new());
        let next = loop {
            let window = if let Some(whole) = &self.revisits.whole {
                whole.arrivals(from, now_ms)
            } else {
                self.stored.revisit_due_window(from, now_ms).await?
            };
            for entry in window.entries {
                if self.revisits.shadows(&entry.work_item) {
                    continue;
                }
                while let Some(earlier) =
                    changes.next_if(|item| due_order(item) < due_order(&entry))
                {
                    self.revisits.queue_due(earlier, &mut place);
                }
                self.revisits.queue_due(entry, &mut place);
            }
            match window.next {
                Some(cursor) if cursor.0 <= now_ms => from = cursor,
                wake => break wake.map(|(due, _, _)| due),
            }
        };
        for entry in changes {
            self.revisits.queue_due(entry, &mut place);
        }
        self.revisits.next_due = next.into_iter().chain(batch.next).min();
        Ok(())
    }

    pub(crate) fn has_deferred_revisits(&self, key: &str) -> bool {
        self.revisits.outside.contains_key(key)
    }

    /// The gate still owns the other lanes, their share and the next turn.
    pub(crate) async fn refill_revisits(
        &mut self,
        key: &str,
        now_ms: u64,
        mut place: impl FnMut(Waiting) -> Placement,
    ) -> Result<(), StateError> {
        self.revisits.seen(self.stored.commits());
        let Some(tails) = self.revisits.outside.remove(key) else {
            return Ok(());
        };
        self.revisits
            .spill_if_over_budget(|| self.stored.frontier_bytes());
        for mut from in [tails.sources, tails.pages].into_iter().flatten() {
            let mut offered = 0;
            loop {
                let window = if let Some(whole) = &self.revisits.whole {
                    whole.refill(key, from, now_ms)
                } else {
                    self.stored
                        .revisit_refill(key.to_owned(), from, now_ms)
                        .await
                        .inspect_err(|_| self.revisits.recheck())?
                };
                for entry in window.entries {
                    if self.revisits.active.contains_key(&entry.work_item)
                        || self.revisits.shadows(&entry.work_item)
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
        for entry in self.revisits.unwritten_window(Some(key), 0, now_ms).entries {
            self.revisits.queue_due(entry, &mut place);
        }
        Ok(())
    }

    /// First schedule date the gate has not yet considered, also after a spill.
    pub(crate) fn next_revisit_due_at(&self) -> Option<u64> {
        self.revisits.next_due
    }
}
