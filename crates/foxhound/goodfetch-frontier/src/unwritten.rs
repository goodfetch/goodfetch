//! The visits the run file does not hold yet, held in memory beside it
//! while the run-state writer batches (#2168): each identity a writer job
//! visited in a batch not committed yet, and each one a redirect chain
//! reached whose visit job is queued but has not run. A duplicate check
//! reads the run file and these under one lock, so a reader's snapshot,
//! which holds every batch committed before it began, and these together
//! are never behind the writer: a redirect hop is then judged on a reader,
//! and its page waits for no write.
//!
//! An identity the writer visited is tagged with the commits the writer
//! had acknowledged as its job ran: its batch is the next, so once more
//! commits are acknowledged the file holds it. It then stays, within
//! `run_state.memory.budget` (#2169): the file never takes a visit back,
//! so a duplicate check answers from memory and reads nothing, and past
//! the budget the visits the oldest batches wrote leave first and are read
//! from the file again. A learned identity stays by the same rule, and is
//! read again as a rule that merges changes (`learned`). A chain's
//! pending visit is held until its job runs, or until its job is dropped
//! unrun.
//!
//! As the crawl opens, memory reads the seeds, then the visits, the file
//! holds, within the budget: once it read them all, and until one leaves it, memory holds
//! every visit, so a miss reads nothing either. Each lookup that reads the
//! file because memory does not hold every visit counts in
//! `goodfetch.run_state.spilled_lookups`, and what memory holds in
//! `goodfetch.run_state.memory`. A program's links batch makes its
//! lookups of the visited set on a reader before its job (`lookups`), so
//! the writer runs no read for them.
//!
//! The Bounds' counts, the requests admitted against `crawl.max_requests`
//! and each path budget's, are held here too (#2169): read from the file
//! once, on the writer, by the first admission that writes, then counted
//! here as each admission writes its own to the file, so no later one
//! reads them. A staged admission, rolled back, counts beside them and
//! never in them.
//!
//! The Scope's seeds are held here as the visited identities are (#2169),
//! by the measure the Run's strategy compares: each seed a writer job
//! widens the scope with, and those the file holds, read as the crawl
//! opens, within the same budget, leaving memory by the same rule. A
//! link's scope check then reads the file only for a seed that left it,
//! and counts that lookup in `goodfetch.run_state.spilled_lookups` too.
//!
//! The learned rules are held here too (#2169), each as the file holds
//! it, read once by the first admission that writes and again, from the
//! lowest rule the writer changed, by the next one after a change; they
//! count in the budget and never leave memory (`rules`).
//!
//! The run-state writer tells these, as a [`WriteWatch`], as each job
//! begins and when one fails: its changes are then rolled back while its
//! batch goes on, so what it noted here is taken back too.
//!
//! Nothing here is held at `full`, `fast` or `periodic`, where each
//! attempt's writes are a batch of their own and a hop asks the writer.
//! The identities themselves, and the checks that read them, are
//! `identity`'s: this module only holds what they decided.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::sync::{Mutex, MutexGuard};

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::metrics::{Level, Metrics, Occurrences};
use goodfetch_engine::run_state::WriteWatch;
use goodfetch_protocol::ops::{RUN_STATE_MEMORY, RUN_STATE_SPILLED_LOOKUPS};
use rusqlite::Connection;

pub use self::budget::{BudgetGuard, BudgetHolder, SharedBudget};
pub(crate) use self::counts::Counts;
use self::counts::CountsBefore;
use self::entries::{Before, Entries, Id, JournalEntry, State, push_journal_entry};
pub(crate) use self::learned::{EVERY_LEARNED, LEARNED_WITHIN};
pub use self::lookups::Lookup;
use self::lookups::Lookups;
use self::marks::Marks;
pub(crate) use self::rules::{HeldRule, LearnedRules};

mod budget;
mod counts;
mod entries;
mod learned;
mod lookups;
mod marks;
mod rules;

/// The visits the run file does not hold yet, the ones it holds that
/// memory keeps within its budget, and how many commits the writer
/// acknowledged, which says which of them it holds by now.
pub struct UnwrittenVisits {
    committed: Arc<dyn Fn() -> u64 + Send + Sync>,
    held: Arc<Mutex<Held>>,
    budget: SharedBudget,
    /// Keeps the slow-path Frontier pruner registered on [`SharedBudget`] alive
    /// for the lifetime of this [`UnwrittenVisits`] without creating a strong
    /// reference cycle.
    _pruner: Arc<dyn Fn() + Send + Sync>,
    /// Each lookup that read the file because memory does not hold every
    /// visit (`goodfetch.run_state.spilled_lookups`).
    spilled_lookups: Occurrences,
    /// The Run's counted work, which counts each read an admission makes
    /// of the Frontier's state (`F3.state_reads`).
    work: CountedWork,
}

impl fmt::Debug for UnwrittenVisits {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UnwrittenVisits")
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct Held {
    /// Each identity visited, as the `visited` table keeps it, each
    /// learned identity with the rule that took its last parameter away,
    /// as the `learned_identities` table keeps it, and each seed's
    /// measure, as the `scope_seeds` table keeps it: those a writer job
    /// wrote in the order it did, the order they reach the file, and
    /// those the file holds in the order they reached it, the first to
    /// leave first.
    entries: Entries,
    /// The Bounds' counts, as the file holds them with the writes not
    /// committed yet, once an admission that writes read them.
    counts: Option<Counts>,
    /// The learned rules, once an admission that writes read them (boxed lazily
    /// because zero-budget crawls never load them, #3488).
    rules: Option<Box<LearnedRules>>,
    /// The lowest ID of a rule the writer changed since memory read them,
    /// or [`i64::MAX`]: told by the writer's connection as it changes one.
    #[expect(
        clippy::disallowed_types,
        reason = "rule-change watermark written from SQLite's synchronous update hook and read under Held's mutex, outside loom (ADR 0060)"
    )]
    rules_changed: Arc<std::sync::atomic::AtomicI64>,
    /// What the writer job running now changed here, to take back if its
    /// work fails.
    journal: Journal,
    /// The most bytes kept of what the file holds, less what the Run
    /// state's pending work items and scheduled revisits hold.
    budget: SharedBudget,
    /// RAII handle publishing Frontier's held bytes into `budget` and zeroing
    /// them on drop.
    resident: BudgetGuard,
    /// The budget room observed on the last [`Held::fit`] check, so shrinking
    /// re-runs when pending holds tighten room without thrashing mid-batch at
    /// zero budget (#3488).
    last_room: u64,
    /// The commits acknowledged as a seed last widened the scope.
    widened: Option<u64>,
    /// Whether memory holds every visit the file holds.
    every_visit: Whole,
    /// Whether memory holds every seed the file holds.
    every_seed: Whole,
    /// Whether memory holds every learned identity the file holds.
    every_learned: Whole,
    /// Whether memory read the learned identities the file holds.
    learned_read: bool,
    /// Whether the file holds a trap mark, as far as memory knows.
    marks: Marks,
    /// The visited identities links batches look up before their jobs.
    lookups: Lookups,
    /// The bytes held, as `goodfetch.run_state.memory` counts them.
    reported: Level,
}

/// Which of the run file's tables an identity, or a seed's measure, is
/// held for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Space {
    Visited,
    Learned,
    Seed,
}

/// Whether memory holds every entry of one table the file holds: it read
/// them all as the crawl opened, and none left it since.
#[derive(Clone, Copy, Debug, Default)]
struct Whole {
    read: bool,
    spilled: bool,
}

impl Whole {
    const fn holds(self) -> bool {
        self.read && !self.spilled
    }
}

/// What one writer job changed, each entry with where it was before the
/// job: absent when the job added it or held it as a chain's pending end;
/// and the Bounds' counts before its first count, when it counted.
#[derive(Debug, Default)]
struct Journal {
    /// The commits acknowledged as it noted its first change.
    tag: u64,
    changes: Vec<JournalEntry>,
    counts: CountsBefore,
    /// The lowest ID of the learned rules it read, which its failure has
    /// memory read again.
    rules_from: Option<i64>,
    /// Whether it read every learned identity, which its failure has
    /// memory read again.
    learned_read: bool,
}

/// What a failed writer job's journal gives back to undo.
struct Undone {
    rules_from: Option<i64>,
    learned_read: bool,
    counts: CountsBefore,
    changes: Vec<JournalEntry>,
}

impl Journal {
    /// Forgets what a job of an earlier batch noted, which ended, once a
    /// job notes a change under `tag`.
    fn under(&mut self, tag: u64) -> &mut Self {
        if self.tag != tag {
            self.clear();
            self.tag = tag;
            if self.changes.capacity() > 4 {
                self.changes = Vec::new();
            }
        }
        self
    }

    /// Notes an entry change under `tag`.
    fn record_change(&mut self, tag: u64, id: Id, before: Before) {
        push_journal_entry(&mut self.under(tag).changes, id, before);
    }

    /// Notes that every learned identity was read under `tag`.
    fn record_learned_read(&mut self, tag: u64) {
        self.under(tag).learned_read = true;
    }

    /// Notes the lowest learned rule ID read under `tag`.
    fn record_rules_from(&mut self, tag: u64, from: i64) {
        let journal = self.under(tag);
        journal.rules_from = Some(journal.rules_from.map_or(from, |earlier| earlier.min(from)));
    }

    /// Notes that counts were previously unread before loading under `tag`.
    fn record_counts_unread(&mut self, tag: u64) {
        let journal = self.under(tag);
        if matches!(journal.counts, CountsBefore::Unchanged) {
            journal.counts = CountsBefore::Unread;
        }
    }

    /// Snapshots `counts` before its first modification under `tag`.
    fn record_counts_before(&mut self, tag: u64, counts: &Counts) {
        let journal = self.under(tag);
        if matches!(journal.counts, CountsBefore::Unchanged) {
            journal.counts = CountsBefore::Held(counts.clone());
        }
    }

    /// Shrinks `entries`, updating any recorded journal IDs.
    fn shrink_entries(&mut self, entries: &mut Entries, force_compact: bool) {
        entries.shrink(&mut self.changes, force_compact);
    }

    /// Takes everything noted for the current job so [`Held::undo`] can roll
    /// it back.
    fn take_undo(&mut self) -> Undone {
        Undone {
            rules_from: self.rules_from.take(),
            learned_read: std::mem::take(&mut self.learned_read),
            counts: std::mem::take(&mut self.counts),
            changes: std::mem::take(&mut self.changes),
        }
    }

    /// Forgets what the job that ran before noted.
    fn clear(&mut self) {
        self.changes.clear();
        self.counts = CountsBefore::Unchanged;
        self.rules_from = None;
        self.learned_read = false;
    }
}

impl Held {
    /// Holds `identity` in `space`, with `rule` for a learned identity,
    /// as visited for `crawl_request`, in `state`.
    fn insert(
        &mut self,
        space: Space,
        identity: (&str, i64),
        crawl_request: &str,
        state: State,
    ) -> Id {
        if space == Space::Visited {
            self.lookups.visited(identity.0);
        }
        self.entries.insert(space, identity, crawl_request, state)
    }

    /// Notes that a writer job visited `identity` in `space` for
    /// `crawl_request` under `tag`, unless another request visited it
    /// first.
    fn write(
        &mut self,
        space: Space,
        (identity, rule): (&str, i64),
        crawl_request: &str,
        tag: u64,
    ) {
        self.journal.under(tag);
        let (id, before) = match self.entries.find(space, identity) {
            Some(id) if self.entries.visitor(id) != crawl_request => return,
            Some(id) => (id, self.entries.before(id)),
            None => (
                self.insert(space, (identity, rule), crawl_request, State::Unplaced),
                Before::Absent,
            ),
        };
        self.entries.push_written(id, tag);
        self.journal.record_change(tag, id, before);
    }

    /// Takes back what the writer job running now changed: its work
    /// failed, so the file holds none of it.
    fn undo(&mut self) {
        let undone = self.journal.take_undo();
        if let Some(from) = undone.rules_from {
            self.rules_changed.fetch_min(from, Ordering::SeqCst);
        }
        if undone.learned_read {
            self.learned_read = false;
            self.every_learned = Whole::default();
        }
        match undone.counts {
            CountsBefore::Unchanged => {}
            CountsBefore::Unread => self.counts = None,
            CountsBefore::Held(counts) => self.counts = Some(counts),
        }
        for entry in undone.changes.into_iter().rev() {
            match entry {
                // Added by the job, or a chain's end its job visited: the
                // file holds neither, and the chain's job is over.
                JournalEntry::AbsentRun { start, len } => {
                    for id in (start..start + len).rev() {
                        self.entries.remove(id);
                    }
                }
                JournalEntry::Placed { id, state, at } => {
                    self.entries.restore(id, Before::Placed(state, at));
                }
            }
        }
    }

    /// Moves each identity a writer job visited, and each seed it wrote,
    /// in a batch the file holds once `committed` commits are acknowledged
    /// out of what the file does not hold: each is kept while what is held
    /// is within the budget, the oldest leaving first.
    fn prune(&mut self, committed: u64) {
        let untracked_evicted = if self.budget.room() == 0 {
            let every_visit = &mut self.every_visit;
            let every_learned = &mut self.every_learned;
            let every_seed = &mut self.every_seed;
            self.entries.prune_evicting(committed, |space| match space {
                Space::Visited => every_visit.spilled = true,
                Space::Learned => every_learned.spilled = true,
                Space::Seed => every_seed.spilled = true,
            })
        } else {
            self.entries.prune(committed);
            false
        };
        self.fit_after(untracked_evicted);
    }

    /// Brings what is held within the budget: takes what the file holds
    /// out of memory, the oldest first, until it fits, or would fit were
    /// the containers to keep only the room they need, then gives back the
    /// room they keep past that when it alone keeps them past the budget.
    /// Room grows by doubling, so a table can outgrow the budget while its
    /// entries fit.
    fn fit(&mut self) {
        self.fit_after(false);
    }

    fn fit_after(&mut self, untracked_evicted: bool) {
        let room = self.budget.room();
        let room_dropped = room < self.last_room;
        self.last_room = room;
        if self.bytes() <= room {
            if untracked_evicted {
                self.journal.shrink_entries(&mut self.entries, true);
            }
            return;
        }
        let evicted = self.evict() || untracked_evicted;
        if (self.bytes() > room
            && (evicted || room_dropped || self.entries.has_free_slots() || !self.past(0)))
            || untracked_evicted
        {
            self.journal
                .shrink_entries(&mut self.entries, untracked_evicted);
        }
    }

    /// Takes what the file holds out of memory, the oldest first, until
    /// what is held would be within the budget in containers keeping only
    /// the room they need, or memory holds nothing the file holds.
    /// Answers whether any entry was evicted.
    fn evict(&mut self) -> bool {
        let mut evicted_any = false;
        while self
            .entries
            .texts()
            .saturating_add(self.kept())
            .saturating_add(self.entries.containers().min(self.entries.least(0)))
            > self.budget.room()
            && let Some(evicted) = self.entries.evict()
        {
            evicted_any = true;
            match evicted {
                Space::Visited => self.every_visit.spilled = true,
                Space::Learned => self.every_learned.spilled = true,
                Space::Seed => self.every_seed.spilled = true,
            }
        }
        evicted_any
    }

    /// The bytes held: the entries' texts, the containers' and the
    /// learned rules'.
    fn bytes(&self) -> u64 {
        self.entries
            .texts()
            .saturating_add(self.entries.containers())
            .saturating_add(self.kept())
    }

    /// The bytes the learned rules take, which never leave memory.
    fn kept(&self) -> u64 {
        self.rules.as_deref().map_or(0, LearnedRules::bytes)
    }

    /// Whether what is held, with containers keeping only the room they
    /// need and `queued` more entries in the resident queue, is past the
    /// budget.
    fn past(&self, queued: usize) -> bool {
        self.entries
            .texts()
            .saturating_add(self.kept())
            .saturating_add(self.entries.least(queued))
            > self.budget.room()
    }

    /// Reads the seeds `connection` holds, the file's, each as `seeds`
    /// reads its measure, then its visits, as the oldest memory keeps,
    /// until the next would take memory past the budget: the visits leave
    /// first, then the seeds, which every link's scope check asks. With no
    /// `seeds` to read, under `all`, memory holds every seed it needs.
    fn read(&mut self, connection: &Connection, seeds: Option<&str>) -> rusqlite::Result<()> {
        let (seeds, every_seed) = match seeds {
            Some(query) => self.read_space(connection, Space::Seed, query, 0)?,
            None => (Vec::new(), true),
        };
        let (visits, every_visit) =
            self.read_space(connection, Space::Visited, VISITS, seeds.len())?;
        // What the file held as the crawl opened reached it before any
        // batch memory noted: it leaves first, the visits before the
        // seeds.
        for read in [seeds, visits] {
            for id in read.into_iter().rev() {
                self.entries.push_resident_front(id);
            }
        }
        self.every_seed.read = every_seed;
        self.every_visit.read = every_visit;
        self.fit();
        Ok(())
    }

    /// Reads into `space` the rows `query` reads on `connection`, each a
    /// visited identity and its crawl request, or a seed's measure, until
    /// the next would take memory past the budget, `queued` read before
    /// it to be queued with them; answers those it read, and whether it
    /// read them all.
    fn read_space(
        &mut self,
        connection: &Connection,
        space: Space,
        query: &str,
        queued: usize,
    ) -> rusqlite::Result<(Vec<Id>, bool)> {
        let mut read = Vec::new();
        let mut statement = connection.prepare_cached(query)?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let identity = row.get_ref(0)?.as_str()?;
            let crawl_request = match space {
                Space::Visited => row.get_ref(1)?.as_str()?,
                Space::Learned | Space::Seed => "",
            };
            if let Some(id) = self.entries.find(space, identity) {
                // Held as a chain's pending end, which the file holds: it
                // stays once its job is dropped.
                if self.entries.state(id) == State::Pending {
                    self.entries.unplace(id);
                    read.push(id);
                }
                continue;
            }
            let id = self.insert(space, (identity, 0), crawl_request, State::Unplaced);
            if self.past(queued + read.len() + 1) {
                self.entries.remove(id);
                return Ok((read, false));
            }
            read.push(id);
        }
        Ok((read, true))
    }

    /// Publishes the held bytes into both [`SharedBudget`] and
    /// `goodfetch.run_state.memory`.
    fn report(&mut self) {
        let bytes = self.bytes();
        self.resident.set(bytes);
        self.reported
            .set(usize::try_from(bytes).unwrap_or(usize::MAX));
    }
}

/// The statement [`Held::read`] reads the file's visits with.
const VISITS: &str = "SELECT identity, crawl_request FROM visited";

/// The visits the run file does not hold yet, and those memory keeps,
/// locked for one duplicate check and the visit it decides.
pub(crate) struct Holding<'a> {
    held_owner: &'a Arc<Mutex<Held>>,
    held: MutexGuard<'a, Held>,
    spilled_lookups: &'a Occurrences,
    work: &'a CountedWork,
    committed: u64,
    /// Whether an admission holds it, whose reads of the file count in
    /// `F3.state_reads`; the crawl's opening's count in none.
    admitting: bool,
}

impl Drop for Holding<'_> {
    fn drop(&mut self) {
        self.held.report();
    }
}

impl Holding<'_> {
    /// Counts one read of the file for the Frontier's state an admission
    /// makes (`F3.state_reads`).
    pub(crate) fn reads_state(&self) {
        if self.admitting {
            self.work.count(Row::StateReads);
        }
    }

    /// Counts one lookup that fell through memory to the run file
    /// (`goodfetch.run_state.spilled_lookups`).
    pub(crate) fn spilled_lookup(&self) {
        self.spilled_lookups.add(1);
    }

    /// The crawl request `identity` was visited for: memory's answer when
    /// it keeps the visit, or holds every visit the file holds, or the
    /// answer a links batch's lookup read, while it stands ([`Lookup`]);
    /// otherwise `read`'s from the file, counted as a spilled lookup
    /// (`goodfetch.run_state.spilled_lookups`).
    ///
    /// # Errors
    ///
    /// When `read` fails.
    pub(crate) fn visitor_or(
        &self,
        identity: &str,
        read: impl FnOnce() -> rusqlite::Result<Option<String>>,
    ) -> rusqlite::Result<Option<String>> {
        let entries = &self.held.entries;
        if let Some(id) = entries.find(Space::Visited, identity) {
            return Ok(Some(String::from(entries.visitor(id))));
        }
        if self.held.every_visit.holds() {
            return Ok(None);
        }
        if let Some(answer) = self.held.lookups.answer(identity) {
            return Ok(answer.map(String::from));
        }
        self.spilled_lookup();
        self.reads_state();
        read()
    }

    /// Notes that a writer job visited `plain` and, when the learned
    /// rules changed it, `learned` with the rule that took its last
    /// parameter away, for `crawl_request` in the batch it runs in, which
    /// the file holds once one more commit is acknowledged.
    pub(crate) fn written(
        &mut self,
        plain: &str,
        learned: Option<(&str, i64)>,
        crawl_request: &str,
    ) {
        let tag = self.committed;
        self.held
            .write(Space::Visited, (plain, 0), crawl_request, tag);
        if let Some(learned) = learned {
            self.held.write(Space::Learned, learned, crawl_request, tag);
        }
    }

    /// Holds `plain` and, when the learned rules changed it, `learned`
    /// with its rule, as visited for `crawl_request` by a chain's end
    /// whose visit job is queued, until the [`Pending`] it answers is
    /// done or dropped.
    pub(crate) fn hold(
        &mut self,
        plain: &str,
        learned: Option<(&str, i64)>,
        crawl_request: &str,
    ) -> Pending {
        let mut inserted = Vec::new();
        let held = &mut *self.held;
        for (space, entry) in [
            (Space::Visited, Some((plain, 0))),
            (Space::Learned, learned),
        ] {
            if let Some((identity, rule)) = entry
                && held.entries.find(space, identity).is_none()
            {
                held.insert(space, (identity, rule), crawl_request, State::Pending);
                inserted.push((space, Box::from(identity)));
            }
        }
        Pending {
            held: Arc::clone(self.held_owner),
            inserted,
            done: false,
        }
    }

    /// Notes that a writer job widened the scope in the batch it runs in,
    /// and holds `seed`, the measure of the seed it widened it with, when
    /// the job writes it to the file.
    pub(crate) fn widened(&mut self, seed: Option<&str>) {
        self.held.widened = Some(self.committed);
        if let Some(seed) = seed {
            self.held.write(Space::Seed, (seed, 0), "", self.committed);
        }
    }

    /// Whether a seed of one of `measures` reaches a link: memory's
    /// answer when it holds one, or holds every seed the file holds;
    /// otherwise `read`'s from the file, counted as a spilled lookup
    /// (`goodfetch.run_state.spilled_lookups`).
    ///
    /// # Errors
    ///
    /// When `read` fails.
    pub(crate) fn seed_or<'m>(
        &self,
        measures: impl IntoIterator<Item = &'m str>,
        read: impl FnOnce() -> rusqlite::Result<bool>,
    ) -> rusqlite::Result<bool> {
        if measures
            .into_iter()
            .any(|measure| self.held.entries.find(Space::Seed, measure).is_some())
        {
            return Ok(true);
        }
        if self.held.every_seed.holds() {
            return Ok(false);
        }
        self.spilled_lookup();
        self.reads_state();
        read()
    }
}

/// A chain's end held as visited until its visit job runs, which marks it
/// done, or is dropped unrun, which takes what it added away.
pub(crate) struct Pending {
    held: Arc<Mutex<Held>>,
    /// What this chain's end added.
    inserted: Vec<(Space, Box<str>)>,
    done: bool,
}

impl Pending {
    /// Its visit job ran: what it held stays, as a writer job's visit.
    pub(crate) fn done(mut self) {
        self.done = true;
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.done || self.inserted.is_empty() {
            return;
        }
        let Some(mut held) = self.held.lock_on_drop() else {
            return;
        };
        for (space, identity) in self.inserted.drain(..) {
            if let Some(id) = held.entries.find(space, &identity)
                && held.entries.state(id) == State::Pending
            {
                held.entries.remove(id);
            }
        }
        held.report();
    }
}

impl UnwrittenVisits {
    /// None held yet, keeping of what the file holds at most `budget`'s
    /// bytes less what the pending work items hold, against a writer that
    /// has acknowledged `committed` commits as it is called, measured on
    /// `metrics`, with its in-memory hash tables keyed from `entropy`. Until
    /// it reads the file's seeds and visits ([`Self::read`]), a miss reads
    /// the file.
    pub(crate) fn owned(
        budget: SharedBudget,
        committed: impl Fn() -> u64 + Send + Sync + 'static,
        metrics: &Metrics,
        owner: goodfetch_engine::sync::StateOwner,
        entropy: Entropy,
    ) -> Self {
        let committed: Arc<dyn Fn() -> u64 + Send + Sync> = Arc::new(committed);
        let last_room = budget.room();
        let resident = budget.holder(BudgetHolder::FrontierVisits);
        let state = Held {
            entries: Entries::new(entropy),
            counts: None,
            rules: None,
            rules_changed: rules::unchanged(),
            journal: Journal::default(),
            budget: budget.clone(),
            resident,
            last_room,
            widened: None,
            every_visit: Whole::default(),
            every_seed: Whole::default(),
            every_learned: Whole::default(),
            learned_read: false,
            marks: Marks::default(),
            lookups: Lookups::default(),
            reported: metrics.level(&RUN_STATE_MEMORY),
        };
        let held = Arc::new(Mutex::owned(state, owner));
        let prune_held = Arc::downgrade(&held);
        let prune_committed = Arc::clone(&committed);
        let pruner: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(held_mutex) = prune_held.upgrade() {
                let acknowledged = prune_committed();
                let mut guard = held_mutex.lock();
                guard.prune(acknowledged);
                guard.report();
            }
        });
        budget.register_frontier_pruner(Arc::downgrade(&pruner));
        Self {
            committed,
            held,
            budget,
            _pruner: pruner,
            spilled_lookups: metrics.occurrences(&RUN_STATE_SPILLED_LOOKUPS),
            work: metrics.counted_work().clone(),
        }
    }

    /// Reads the seeds the file holds on `connection`, a reader's, each
    /// as `seeds` reads its measure, then its visits, as the crawl opens,
    /// within the budget: once memory read them all, and until one leaves
    /// it, a miss reads nothing. The file never takes a visit or a seed
    /// back, and each one written after these noted is held here until
    /// its batch commits, so none is missed.
    ///
    /// # Errors
    ///
    /// When the run file cannot be read.
    pub(crate) fn read(
        &self,
        connection: &Connection,
        seeds: Option<&str>,
    ) -> rusqlite::Result<()> {
        let mut holding = self.lock();
        holding.held.read(connection, seeds)?;
        let committed = holding.committed;
        holding.held.prune(committed);
        Ok(())
    }

    /// Counts one read of the file for the Frontier's state
    /// (`F3.state_reads`).
    fn reads_state(&self) {
        self.work.count(Row::StateReads);
    }

    /// The visits held, the ones the file holds by now forgotten or kept
    /// within the budget. Taken before a reader's first read, so its
    /// snapshot holds each one forgotten.
    pub(crate) fn lock(&self) -> Holding<'_> {
        let committed = (self.committed)();
        let mut held = self.held.lock();
        held.prune(committed);
        Holding {
            held_owner: &self.held,
            held,
            spilled_lookups: &self.spilled_lookups,
            work: &self.work,
            committed,
            admitting: true,
        }
    }

    /// The same, for the crawl's opening, which has memory read the
    /// Frontier's state on the writer: its reads are no admission's.
    pub(crate) fn opening(&self) -> Holding<'_> {
        let mut holding = self.lock();
        holding.admitting = false;
        holding
    }

    /// Removes forgotten identities from the in-memory visited and learned
    /// caches (`crawl.continuous.forget_after`, ADR 0139).
    pub fn forget(&self, identities: &[String]) {
        if identities.is_empty() {
            return;
        }
        let mut held = self.held.lock();
        for identity in identities {
            if let Some(id) = held.entries.find(Space::Visited, identity) {
                held.entries.remove(id);
            }
            if let Some(id) = held.entries.find(Space::Learned, identity) {
                held.entries.remove(id);
            }
        }
        held.report();
    }

    /// The bytes held, as of the commits acknowledged now.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.lock().held.bytes()
    }

    /// The memory budget these share with the Run state's pending work
    /// items and scheduled revisits.
    #[must_use]
    pub fn budget(&self) -> SharedBudget {
        self.budget.clone()
    }

    /// Evicts every entry the run file already holds (committed `Resident`
    /// entries), leaving uncommitted `Written` and `Pending` entries intact,
    /// and compacts containers (ADR 0142, #4780).
    pub fn evict_committed(&self) {
        let committed = (self.committed)();
        let mut guard = self.held.lock();
        let held = &mut *guard;
        held.prune(committed);
        let mut evicted_any = false;
        while let Some(space) = held.entries.evict() {
            evicted_any = true;
            match space {
                Space::Visited => held.every_visit.spilled = true,
                Space::Learned => held.every_learned.spilled = true,
                Space::Seed => held.every_seed.spilled = true,
            }
        }
        if evicted_any {
            held.journal.shrink_entries(&mut held.entries, true);
        }
        held.report();
    }

    /// Prunes entries from already-acknowledged batches and evicts committed
    /// entries down to the current memory budget room (ADR 0142).
    pub fn prune_to_budget(&self) {
        drop(self.lock());
    }

    /// The watch the run-state writer tells as each of its jobs begins
    /// and when one fails ([`WriteWatch`]).
    #[must_use]
    pub fn watch(&self) -> Arc<dyn WriteWatch> {
        Arc::new(Watch(Arc::clone(&self.held)))
    }

    /// Whether a seed widened the scope in a batch not committed before
    /// `committed` commits were acknowledged: a reader that began after
    /// them may not have seen it.
    #[must_use]
    pub fn widened_since(&self, committed: u64) -> bool {
        self.held
            .lock()
            .widened
            .is_some_and(|widened| widened >= committed)
    }

    /// Notes transferred scope-seed `measures` (from a Partition handoff or
    /// initial Partition seeding, ADR 0054) in memory (`Space::Seed` and
    /// `widened`) alongside the run file's `scope_seeds` table so batched
    /// [`crate::Scope::reached`] sees handed-off seeds immediately.
    pub fn note_transferred_seeds(&self, measures: &[String]) {
        if measures.is_empty() {
            return;
        }
        let mut holding = self.lock();
        let tag = holding.committed;
        holding.held.widened = Some(tag);
        for measure in measures {
            holding
                .held
                .write(Space::Seed, (measure.as_str(), 0), "", tag);
        }
        holding.held.report();
    }

    /// Notes transferred `identities` (from a Partition handoff or `runs adopt`,
    /// ADR 0054) in memory alongside the run file's `visited` table so in-memory
    /// duplicate checks never miss a handed-off seen fingerprint.
    pub fn note_transferred_visits(&self, identities: &[String]) {
        if identities.is_empty() {
            return;
        }
        let mut holding = self.lock();
        let tag = holding.committed;
        for identity in identities {
            holding
                .held
                .write(Space::Visited, (identity.as_str(), 0), "handoff", tag);
        }
        holding.held.report();
    }

    /// Evicts `identities` (pending visits removed when their domain was handed
    /// off to another Partition, ADR 0054) from memory so returning domains are
    /// not falsely deduplicated against deleted pending rows.
    pub fn forget_visited(&self, identities: &[String]) {
        if identities.is_empty() {
            return;
        }
        let mut holding = self.lock();
        for identity in identities {
            if let Some(id) = holding.held.entries.find(Space::Visited, identity.as_str()) {
                holding.held.entries.remove(id);
            }
        }
        holding.held.report();
    }
}

impl WriteWatch for UnwrittenVisits {
    fn began(&self) {
        Watch::began_on(&self.held);
    }

    fn failed(&self) {
        Watch::failed_on(&self.held);
    }
}

/// What the run-state writer tells of its jobs, shared with the visits
/// they note.
struct Watch(Arc<Mutex<Held>>);

impl fmt::Debug for Watch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Watch").finish_non_exhaustive()
    }
}

impl Watch {
    fn began_on(held: &Mutex<Held>) {
        let mut held = held.lock();
        held.journal.clear();
        held.entries.reuse();
        held.report();
    }

    fn failed_on(held: &Mutex<Held>) {
        let mut held = held.lock();
        held.undo();
        held.report();
    }
}

impl WriteWatch for Watch {
    fn began(&self) {
        Self::began_on(&self.0);
    }

    fn failed(&self) {
        Self::failed_on(&self.0);
    }
}

#[cfg(test)]
mod tests;
