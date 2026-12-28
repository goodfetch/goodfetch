//! What the crawl keeps of its pending work items (#2169): each change to
//! one that the run file's readers may not see yet ([`KeptChange`] in the
//! shared [`CommitOverlay`]), and, at a level that batches attempts, while
//! they fit within the Run's memory budget (`run_state.memory.budget`) beside
//! the Frontier's visits and scheduled revisits, every pending work item
//! whole ([`Whole`]), so a lease reads nothing from the run file. Once they
//! no longer fit, they spill for good: the crawl reads the pending work items
//! from the run file again, beside the changes it keeps, which it went on
//! keeping all along.

use std::collections::{BTreeSet, HashMap};
use std::hash::RandomState;

use goodfetch_counted_work::CountedWork;
use goodfetch_engine::admission::Waiting;
use goodfetch_frontier::{BudgetGuard, BudgetHolder, LANE_SOURCE, Place, SharedBudget};
use rusqlite::Connection;

use super::overlay::{CommitOverlay, OverlayEntry};
use super::{ResidentMap, lease_heap_bytes, parsed_url_bytes, tree_bytes};
use crate::work_items::{self, Again, Leased};

/// A work item, as its lease reads what the crawl kept of it.
pub(super) enum Leasing {
    /// Known pending: its lease takes this row.
    Kept(Box<Leased>),
    /// Leased, ended or merged: no lease takes it.
    Unleasable,
    /// Nothing kept: a read finds it as it is.
    Unknown,
}

/// An uncommitted change to a work item that run-file readers may not see yet:
/// at a level that batches attempts, a write is answered once it is in the
/// open batch (ADR 0142). In-flight claims are stored as pinned entries in
/// [`CommitOverlay`].
enum KeptChange {
    /// It ended, or a rule merged it.
    Gone,
    /// It waits as its next lease takes it: a retry, or a work item an attempt
    /// added.
    Pending(Box<Leased>),
}

/// The work items whose latest change the run file's readers may not see
/// yet, tracked in a [`CommitOverlay`], and every pending one whole while
/// they fit within the Run's memory budget. A change answered once
/// `committed` commits were acknowledged is in a batch that commits after
/// them, so a read that starts once more have been acknowledged sees it.
pub(super) struct Kept {
    overlay: CommitOverlay<String, KeptChange>,
    whole: Option<Whole>,
}

impl Kept {
    /// Keeps every pending work item of `whole`, when the crawl opened
    /// with them all in memory.
    pub(super) fn new(whole: Option<Whole>) -> Self {
        Self {
            overlay: CommitOverlay::new(),
            whole,
        }
    }

    /// Forgets each change a read that starts once `committed` commits
    /// were acknowledged sees: a claim stays until its attempt settles.
    pub(super) fn seen(&mut self, committed: u64) {
        self.overlay.seen(committed);
    }

    /// Forgets every change but the claims: the open batch is in the file.
    pub(super) fn sealed(&mut self) {
        self.overlay.sealed();
    }

    /// Whether a read may still find `id` pending though it is not.
    pub(super) fn holds(&self, id: &str) -> bool {
        matches!(
            self.overlay.get(id),
            Some(
                OverlayEntry::Pinned
                    | OverlayEntry::Uncommitted {
                        value: KeptChange::Gone,
                        ..
                    }
            )
        )
    }

    /// How many work items a read may still find pending though they are
    /// not.
    pub(super) fn held(&self) -> usize {
        self.overlay
            .values()
            .filter(|entry| {
                matches!(
                    entry,
                    OverlayEntry::Pinned
                        | OverlayEntry::Uncommitted {
                            value: KeptChange::Gone,
                            ..
                        }
                )
            })
            .count()
    }

    /// Each work item pending of `key`, or of every key when `None`, that
    /// a read may not find so.
    pub(super) fn pending<'a>(&'a self, key: Option<&'a str>) -> impl Iterator<Item = &'a Waiting> {
        self.overlay
            .uncommitted_values()
            .filter_map(move |change| match change {
                KeptChange::Pending(leased) if key.is_none_or(|key| leased.waiting.key == key) => {
                    Some(&leased.waiting)
                }
                _ => None,
            })
    }

    /// Takes the change kept of `id`, as its lease reads it.
    pub(super) fn leasing(&mut self, id: &str) -> Leasing {
        match self.overlay.get(id) {
            None => Leasing::Unknown,
            Some(OverlayEntry::Uncommitted {
                value: KeptChange::Pending(_),
                ..
            }) => match self.overlay.remove(id) {
                Some(OverlayEntry::Uncommitted {
                    value: KeptChange::Pending(leased),
                    ..
                }) => Leasing::Kept(leased),
                _ => Leasing::Unknown,
            },
            Some(_) => Leasing::Unleasable,
        }
    }

    /// Keeps `id` gone once `committed` commits were acknowledged, unless
    /// its attempt is in flight, whose settling says how it ended.
    pub(super) fn gone(&mut self, id: String, committed: u64) {
        self.overlay.advance_seen(committed);
        if let Some(whole) = &mut self.whole {
            whole.remove(&id);
        }
        self.overlay
            .insert_unless_pinned_or_clear_stale(id, KeptChange::Gone, committed);
    }

    /// Keeps the attempt of `leased` settled once `committed` commits were
    /// acknowledged: its work item pending again as its next lease takes
    /// it, retried or released as `again` says, else ended. Pending again,
    /// it spills every pending work item once they no longer fit within
    /// the budget (pruning the Frontier once on the over-budget slow path).
    pub(super) fn settled(&mut self, leased: Leased, again: Again, committed: u64) {
        self.overlay.advance_seen(committed);
        let id = leased.crawl_request.id.clone();
        let next = leased.after(again);
        if let Some(next) = &next {
            self.insert_whole(next.clone());
        }
        let change = match next {
            Some(next) => KeptChange::Pending(Box::new(next)),
            None => KeptChange::Gone,
        };
        self.overlay.settle(id, change, committed);
    }

    /// Keeps `leased` pending, as its next lease takes it, in a write
    /// answered once `committed` commits were acknowledged; answers how it
    /// waits for its domain's queue. Spills every pending work item once
    /// they no longer fit within the budget (pruning the Frontier once on
    /// the over-budget slow path).
    pub(super) fn added(&mut self, leased: Leased, committed: u64) -> Waiting {
        self.overlay.advance_seen(committed);
        self.insert_whole(leased.clone());
        let waiting = leased.waiting.clone();
        self.overlay.insert(
            waiting.id.clone(),
            KeptChange::Pending(Box::new(leased)),
            committed,
        );
        waiting
    }

    /// Keeps `id` leased until its attempt settles.
    pub(super) fn claimed(&mut self, id: String) {
        if let Some(whole) = &mut self.whole {
            whole.remove(&id);
        }
        self.overlay.pin(id);
    }

    /// Every pending work item, while they fit within the Run's memory
    /// budget: checks lock-free against [`SharedBudget`] on the fast path,
    /// prunes the Frontier once on the over-budget slow path, and spills for
    /// good if still over budget.
    pub(super) fn whole(&mut self) -> Option<&Whole> {
        if self
            .whole
            .as_ref()
            .is_some_and(|whole| !whole.resident.fits_or_prune())
        {
            self.spill();
        }
        self.whole.as_ref()
    }

    /// Lets every pending work item go from memory for good: a pending one
    /// the crawl did not hear of, or more than fit within the Run's memory
    /// budget. The run file's reads find them, beside the changes kept.
    pub(super) fn spill(&mut self) {
        if self.whole.take().is_some() {
            tracing::debug!("the crawl's pending work items spilled from memory to the run file");
        }
    }

    /// Bytes currently retained by the uncommitted overlay alone, excluding
    /// allocations already shared with `whole`.
    pub(super) fn overlay_bytes(&self) -> u64 {
        let table = self.overlay.table_bytes();
        let entries: usize = self
            .overlay
            .iter()
            .map(|(id, entry)| {
                id.len()
                    + match entry {
                        OverlayEntry::Uncommitted {
                            value: KeptChange::Pending(leased),
                            ..
                        } => {
                            // Only the parsed URL is shared with the complete cache.
                            let shared = if self.whole.is_some() {
                                parsed_url_bytes(leased)
                            } else {
                                0
                            };
                            size_of::<Leased>() + lease_heap_bytes(leased) - shared
                        }
                        OverlayEntry::Pinned
                        | OverlayEntry::Uncommitted {
                            value: KeptChange::Gone,
                            ..
                        } => 0,
                    }
            })
            .sum();
        u64::try_from(table + entries).unwrap_or(u64::MAX)
    }

    /// Removes all pending work items belonging to `domain_key` from memory
    /// after `domain_key` has been handed off to another Partition (ADR 0054).
    pub(super) fn remove_domain(&mut self, domain_key: &str) {
        self.overlay.retain(|_, entry| match entry {
            OverlayEntry::Uncommitted {
                value: KeptChange::Pending(leased),
                ..
            } => leased.waiting.key != domain_key,
            OverlayEntry::Pinned
            | OverlayEntry::Uncommitted {
                value: KeptChange::Gone,
                ..
            } => true,
        });
        if let Some(whole) = &mut self.whole {
            whole.remove_domain(domain_key);
        }
    }

    /// Inserts `leased` into `whole` when resident and spills if `whole` no
    /// longer fits within the shared budget (pruning the Frontier once on the
    /// over-budget slow path).
    fn insert_whole(&mut self, leased: Leased) {
        if self
            .whole
            .as_mut()
            .is_some_and(|whole| !whole.insert(leased) || !whole.resident.fits_or_prune())
        {
            self.spill();
        }
    }
}

type Ranked = (Place, String);
type Queues = ResidentMap<String, BTreeSet<Ranked>>;

fn place(waiting: &Waiting) -> Ranked {
    (Place::of(waiting), waiting.id.clone())
}

/// The pending row and its queue position each own an ID.
fn indexed_heap_bytes(leased: &Leased) -> usize {
    lease_heap_bytes(leased) + leased.crawl_request.id.len() + leased.waiting.id.len()
}

/// The least memory holds of a pending work item: its row's slot and its
/// place's in its queue.
const ROW_BYTES: usize = size_of::<(String, Leased)>() + size_of::<Ranked>();

/// Every pending work item that is not leased, as its next lease takes it,
/// each in its domain's queue, within the Run's memory budget, which it
/// shares with the Frontier's visits and scheduled revisits: it updates its
/// dedicated [`BudgetGuard`] as its footprint changes, and zeroes it on drop.
pub(crate) struct Whole {
    rows: ResidentMap<String, Leased>,
    queues: Queues,
    /// Only Continuous crawls need a separate prefix for sources.
    sources: Option<Queues>,
    /// The bytes held past the maps' tables: the rows' heap data and each
    /// queue's key and tree.
    held: usize,
    resident: BudgetGuard,
}

impl Whole {
    /// Every pending work item the run file holds as the crawl opens, when
    /// they fit within `budget` beside what the Frontier already loaded;
    /// `None` when they do not, or when one has no domain key yet.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) fn read(
        connection: &Connection,
        budget: &SharedBudget,
        work: &CountedWork,
        continuous: bool,
    ) -> rusqlite::Result<Option<Self>> {
        if !budget.fits() {
            return Ok(None);
        }
        let room = budget.room_for(BudgetHolder::PendingWorkItems)
            / u64::try_from(ROW_BYTES).unwrap_or(u64::MAX);
        // One more than fit tells that they do not.
        let most = usize::try_from(room)
            .unwrap_or(usize::MAX)
            .saturating_add(1);
        let ids = work_items::pending(connection, most)?;
        if ids.len() == most {
            return Ok(None);
        }
        let mut whole = Self {
            rows: ResidentMap::with_capacity_and_hasher(ids.len(), RandomState::new()),
            queues: Queues::default(),
            sources: continuous.then(Queues::default),
            held: 0,
            resident: budget.holder(BudgetHolder::PendingWorkItems),
        };
        let complete =
            work_items::load_pending_leases(connection, &ids, work, continuous, |item| {
                whole.insert(item) && whole.resident.fits()
            })?;
        Ok((complete && whole.resident.fits()).then_some(whole))
    }

    fn queues_for(&mut self, waiting: &Waiting) -> &mut Queues {
        if waiting.lane == LANE_SOURCE
            && let Some(sources) = &mut self.sources
        {
            return sources;
        }
        &mut self.queues
    }

    /// Keeps `leased` pending in its domain's queue, in place of any row
    /// kept of it; answers `false` when it has no domain key yet.
    fn insert(&mut self, leased: Leased) -> bool {
        let key = &leased.waiting.key;
        if key.is_empty() {
            return false;
        }
        self.remove(&leased.crawl_request.id);
        let queue = self
            .queues_for(&leased.waiting)
            .entry(key.clone())
            .or_default();
        let len = queue.len();
        queue.insert(place(&leased.waiting));
        self.held +=
            indexed_heap_bytes(&leased) + tree_bytes::<Ranked>(len + 1) - tree_bytes::<Ranked>(len);
        if len == 0 {
            self.held += key.len();
        }
        self.rows.insert(leased.crawl_request.id.clone(), leased);
        self.resident.set(self.bytes());
        true
    }

    /// Lets every pending work item of `domain_key` go from memory after a
    /// Partition handoff (ADR 0054).
    pub(super) fn remove_domain(&mut self, domain_key: &str) {
        let ids: Vec<String> = self
            .rows
            .iter()
            .filter(|(_, leased)| leased.waiting.key == domain_key)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.remove(&id);
        }
    }

    /// Lets `id` go: it is no longer pending.
    fn remove(&mut self, id: &str) {
        let Some(leased) = self.rows.remove(id) else {
            return;
        };
        self.held -= indexed_heap_bytes(&leased);
        let key = &leased.waiting.key;
        let queues = self.queues_for(&leased.waiting);
        if let Some(queue) = queues.get_mut(key) {
            let len = queue.len();
            queue.remove(&place(&leased.waiting));
            if queue.is_empty() {
                queues.remove(key);
                self.held -= key.len();
            }
            self.held -= tree_bytes::<Ranked>(len) - tree_bytes::<Ranked>(len - 1);
        }
        self.resident.set(self.bytes());
    }

    /// Count allocated tables as well as row data and queue trees.
    fn bytes(&self) -> u64 {
        let tables = self.rows.allocation_size()
            + self.queues.allocation_size()
            + self.sources.as_ref().map_or(0, Queues::allocation_size);
        u64::try_from(self.held + tables).unwrap_or(u64::MAX)
    }

    /// Leading candidates of each queue for one domain or all domains.
    pub(super) fn waiting(&self, key: Option<&str>, bound: usize) -> Vec<Waiting> {
        let mut waiting = Vec::new();
        let mut append = |queue: &BTreeSet<Ranked>| {
            waiting.extend(
                queue
                    .iter()
                    .take(bound)
                    .filter_map(|(_, id)| self.rows.get(id))
                    .map(|leased| leased.waiting.clone()),
            );
        };
        for queues in std::iter::once(&self.queues).chain(self.sources.as_ref()) {
            if let Some(key) = key {
                if let Some(queue) = queues.get(key) {
                    append(queue);
                }
            } else {
                queues.values().for_each(&mut append);
            }
        }
        waiting
    }

    /// The IDs of at most `limit` pending work items.
    pub(super) fn pending(&self, limit: usize) -> Vec<String> {
        self.rows.keys().take(limit).cloned().collect()
    }

    /// Each pending work item of `ids`, by ID, as its next lease takes it.
    pub(super) fn leasable(&self, ids: &[String]) -> HashMap<String, Leased> {
        ids.iter()
            .filter_map(|id| Some((id.clone(), self.rows.get(id)?.clone())))
            .collect()
    }
}

#[cfg(test)]
mod tests;
