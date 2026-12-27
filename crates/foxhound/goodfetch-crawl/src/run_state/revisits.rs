//! In-memory and spilled revisit schedule owned by the crawl's Run state
//! (ADR 0139, ADR 0142).
//!
//! On a batch crawl (`continuous == false`), this tracker is [`Disabled`] and
//! performs zero allocations and zero queries.
//!
//! On a Continuous crawl (`continuous == true`), it tracks every visited URL's
//! [`RevisitRow`] and due order in memory while within `run_state.memory.budget`,
//! and spills to the run file's `revisits` table (with an unwritten-batch
//! overlay) when the budget is 0 or exceeded — reading bounded windows through
//! the covering index and counting each reader fill on
//! `F3.revisits_due_window_reads`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use goodfetch_engine::admission::{Placement, Waiting};
use goodfetch_frontier::SharedBudget;
use goodfetch_frontier::revisit::{
    self, DueEntry, PreviousState, QueuePosition, RevisitRow, ScheduledRevisit,
};
use rusqlite::Connection;

use crate::work_items::{CountedAs, Leased};

/// Estimated bytes held in memory for one cached revisit entry.
const ENTRY_BYTES: u64 =
    256 + size_of::<QueuePosition>() as u64 + size_of::<Option<Arc<Leased>>>() as u64;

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
    enabled: bool,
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
    /// Only accepted or leased revisits are excluded from due windows.
    active: HashMap<String, ActiveRevisit>,
    /// Domains for which `revisit_domain_behind` has already been warned once.
    behind_domains: HashSet<String>,
}

enum ActiveRevisit {
    Queued(String),
    InFlight,
}

/// Full in-memory revisit schedule within the Run's memory budget.
struct WholeRevisits {
    budget: SharedBudget,
    bytes: u64,
    rows: HashMap<String, Visit>,
    /// Global due index: `(next_visit_at_ms, domain_key, work_item_id)`.
    due_global: BTreeSet<(u64, String, String)>,
    /// Per-domain due index: `domain_key -> {(next_visit_at_ms, work_item_id)}`.
    due_by_domain: BTreeMap<String, BTreeSet<(u64, String)>>,
}

impl WholeRevisits {
    fn new(budget: SharedBudget) -> Self {
        Self {
            budget,
            bytes: 0,
            rows: HashMap::new(),
            due_global: BTreeSet::new(),
            due_by_domain: BTreeMap::new(),
        }
    }

    fn remove(&mut self, work_item: &str) {
        if let Some(visit) = self.rows.remove(work_item) {
            self.remove_due(&visit.scheduled.row);
            self.bytes = self.bytes.saturating_sub(visit.bytes());
        }
    }

    fn within(&self, beside: u64) -> bool {
        let cap = self.budget.bytes();
        cap > 0 && !self.budget.under_pressure() && self.bytes.saturating_add(beside) <= cap
    }

    fn remove_due(&mut self, row: &RevisitRow) {
        if let Some(due) = row.next_visit_at {
            self.due_global
                .remove(&(due, row.domain_key.clone(), row.work_item.clone()));
            if let Some(domain_set) = self.due_by_domain.get_mut(&row.domain_key) {
                domain_set.remove(&(due, row.work_item.clone()));
                if domain_set.is_empty() {
                    self.due_by_domain.remove(&row.domain_key);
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
            self.due_by_domain
                .entry(row.domain_key.clone())
                .or_default()
                .insert((due, row.work_item.clone()));
        }
        self.rows.insert(row.work_item.clone(), visit);
        self.within(beside)
    }

    fn earliest_due(&self, active: &HashMap<String, ActiveRevisit>) -> Option<u64> {
        self.due_global
            .iter()
            .find(|(_, _, id)| !active.contains_key(id))
            .map(|(due, _, _)| *due)
    }

    fn due_window(
        &self,
        domain_key: Option<&str>,
        now_ms: u64,
        limit: usize,
        active: &HashMap<String, ActiveRevisit>,
    ) -> Vec<DueEntry> {
        match domain_key {
            Some(domain) => self
                .due_by_domain
                .get(domain)
                .into_iter()
                .flat_map(|set| set.iter())
                .take_while(|(due, _)| *due <= now_ms)
                .filter(|(_, id)| !active.contains_key(id))
                .take(limit)
                .filter_map(|(_, id)| self.rows.get(id)?.scheduled.due_entry(now_ms))
                .collect(),
            None => self
                .due_global
                .iter()
                .take_while(|(due, _, _)| *due <= now_ms)
                .filter(|(_, _, id)| !active.contains_key(id))
                .take(limit)
                .filter_map(|(_, _, id)| self.rows.get(id)?.scheduled.due_entry(now_ms))
                .collect(),
        }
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
            active: HashMap::new(),
            behind_domains: HashSet::new(),
        }
    }

    /// Whether Continuous crawl revisit tracking is active.
    pub(super) const fn enabled(&self) -> bool {
        self.enabled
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

    /// Returns previous schedule state for `work_item` from memory if known.
    pub(super) fn previous_state(&self, work_item: &str) -> Option<PreviousState> {
        self.previous_row(work_item).map(|row| PreviousState {
            interval_ms: row.interval_ms,
            visits: row.visits,
            changes: row.changes,
        })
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

    /// Earliest due timestamp in memory (when `whole` is `Some`), or overlay
    /// minimum merged with a reader's `from_disk` when spilled.
    pub(super) fn earliest_due_in_memory(&self) -> Option<u64> {
        self.whole.as_ref()?.earliest_due(&self.active)
    }

    /// Merges a reader's earliest due timestamp with the unwritten overlay.
    pub(super) fn merge_earliest_due(&self, from_disk: Option<u64>) -> Option<u64> {
        let overlay = self
            .unwritten
            .iter()
            .filter(|(id, _)| !self.active.contains_key(*id))
            .filter_map(|(_, (visit, _))| visit.scheduled.row.next_visit_at)
            .min();
        match (from_disk, overlay) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Due window from in-memory schedule (0 SQL reads).
    pub(super) fn due_window_in_memory(
        &self,
        domain_key: Option<&str>,
        now_ms: u64,
        limit: usize,
    ) -> Vec<DueEntry> {
        self.whole.as_ref().map_or_else(Vec::new, |whole| {
            whole.due_window(domain_key, now_ms, limit, &self.active)
        })
    }

    /// Merges a reader's due window with the unwritten overlay and excludes
    /// active/in-flight revisits.
    pub(super) fn merge_due_window(
        &self,
        mut from_disk: Vec<DueEntry>,
        domain_key: Option<&str>,
        now_ms: u64,
        limit: usize,
    ) -> Vec<DueEntry> {
        from_disk.retain(|entry| {
            !self.active.contains_key(&entry.work_item)
                && !self.unwritten.contains_key(&entry.work_item)
        });
        for (id, (visit, _)) in &self.unwritten {
            let scheduled = &visit.scheduled;
            if !self.active.contains_key(id)
                && domain_key.is_none_or(|key| scheduled.row.domain_key == key)
                && let Some(entry) = scheduled.due_entry(now_ms)
            {
                from_disk.push(entry);
            }
        }
        from_disk.sort_by(|a, b| {
            a.next_visit_at
                .cmp(&b.next_visit_at)
                .then_with(|| a.work_item.cmp(&b.work_item))
        });
        from_disk.truncate(limit);
        from_disk
    }

    /// First visits, retries and later revisits can all displace a revisit.
    pub(super) fn enqueued(&mut self, placement: Placement) {
        if let Placement::Displaced(id) = placement {
            self.dequeue(&id);
        }
    }

    pub(super) fn queue_due(&mut self, waiting: Waiting, place: impl FnOnce(Waiting) -> Placement) {
        let id = waiting.id.clone();
        let key = waiting.key.clone();
        let placement = place(waiting);
        if placement != Placement::Declined {
            self.enqueued(placement);
            self.active.insert(id, ActiveRevisit::Queued(key));
        }
    }

    /// Whether any due revisit is currently queued waiting in `admission`
    /// (not yet leased in flight).
    pub(super) fn has_queued(&self) -> bool {
        self.active
            .values()
            .any(|active| matches!(active, ActiveRevisit::Queued(_)))
    }

    /// Whether `domain_key` currently has a due revisit queued waiting in `admission`.
    pub(super) fn has_queued_for(&self, domain_key: &str) -> bool {
        self.active
            .values()
            .any(|active| matches!(active, ActiveRevisit::Queued(key) if key == domain_key))
    }

    /// Marks `domain_key` as having fallen behind under Politeness, returning
    /// `true` only the first time for this domain.
    pub(super) fn mark_behind(&mut self, domain_key: &str) -> bool {
        self.behind_domains.insert(domain_key.to_owned())
    }

    /// An admitted revisit is outside the queue, even if the corresponding
    /// lease is no longer available. Only a successful lease puts it in flight.
    pub(super) fn dequeue(&mut self, id: &str) -> bool {
        if matches!(self.active.get(id), Some(ActiveRevisit::Queued(_))) {
            self.active.remove(id);
            return true;
        }
        false
    }

    pub(super) fn leased(&mut self, id: String) {
        self.active.insert(id, ActiveRevisit::InFlight);
    }

    pub(super) fn cached_lease(&self, id: &str) -> Option<Leased> {
        let visit = self.visit(id)?;
        let mut lease = visit.next.as_deref()?.clone();
        lease.revisit_previous = self.previous_state(id)?;
        lease.revisit_row = Some(visit.scheduled.row.clone());
        Some(lease)
    }

    /// Cancels all queued-but-unleased revisits (called on `run.finish()`).
    pub(super) fn drop_unleased(&mut self, mut withdraw: impl FnMut(&str, &str)) {
        self.active.retain(|id, active| match active {
            ActiveRevisit::Queued(key) => {
                withdraw(key, id);
                false
            }
            ActiveRevisit::InFlight => true,
        });
    }

    pub(super) fn remove_domain(&mut self, domain_key: &str) {
        self.active
            .retain(|_, active| !matches!(active, ActiveRevisit::Queued(key) if key == domain_key));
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
