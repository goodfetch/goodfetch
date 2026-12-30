//! The model-based test of the crawl's Run state (ADR 0142, seam 2 of spec
//! #2138; ADR 0060; TESTING.md, Model-based tests and crashes in one
//! process): a crawl's work items in a run file on real SQLite through the
//! crash VFS, given work, leased and ended through the Run state as the
//! generated steps say. Seeds are added to the running crawl and the
//! failures re-admitted over the loop's mailbox, as another task asks
//! them; an attempt enqueues pages, which wait for its commit; the loop
//! keys the seeds its start wrote, a few at a time, in a sealed batch,
//! claims the next work items, refuses one its site asked not to send,
//! and asks once idle whether the crawl drained, which closes its intake.
//! An attempt commits, fails, or panics inside the engine, as a bug would
//! (#2285): what it staged goes with it, and it ends as a failed attempt
//! does, tried again while `crawl.retry.max` leaves it a retry, then
//! `failed` with `engine_panicked`. The crawl may stop cleanly, crash or
//! lose power, and then resumes. It crashes at each of the file-backed
//! Run state's crash points (ADR 0142): between its writes, inside a write
//! not yet synced, which a power cut tears, and inside a clean stop, once
//! its last write, the release of its leases, was handed to the file.
//!
//! A reference model of the work items says what each step answers and
//! leaves. After every step the run file holds the model's work items,
//! each page once whatever gave it again (the exact duplicate check),
//! each counted once against `crawl.max_requests` and a path budget, and
//! the requests by state the Run state counted in memory are the run
//! file's and the model's. Each case draws its bound (#2169): both at as
//! many pages as a case may give, so a page counted twice would refuse the
//! last, or one of them at fewer, down to its start's seeds, so a seed, an
//! attempt's staged page and its commit, with other attempts' staged pages
//! in flight and across crashes and resumes, are refused once the count
//! reaches it, each with its reason. A clean stop leaves exactly the
//! model; after a process crash the resumed crawl goes on from every write, each attempt
//! in flight counted as `handler_lost`; after a power cut the file the
//! next process opens passes `PRAGMA integrity_check` (in `after_crash`)
//! and holds the model as one of its writes left it, from the last synced
//! one on, and the resumed crawl, given every page again, adds each page
//! it does not hold once. Each case runs at one of the five Durability
//! levels (`run_state.durability`, ADR 0142), which it draws, so the
//! attempts a resume counts as `handler_lost` are those the level's
//! committed state shows in flight (ADR 0093). At `full`, `fast` and
//! `periodic` each write is in the file as it is answered, so a process
//! crash counts every attempt in flight; only `full` syncs the writes that
//! need it, and a power cut at `fast` or `periodic`, which may take even
//! the start's write, is the engine's own model's (`run_state`'s). At
//! `batch` and `off`, with no threshold, a claim, a key, an attempt's
//! enqueue and its end ride the open batch, which a reader sees only once
//! a barrier, a seal or the writer's end writes it, and which a crash
//! takes whole, so only the claims a written batch holds count. At `off`
//! any crash leaves the run file's "unclean" mark, or a file a power cut
//! damaged: the file is discarded and the crawl starts again from its
//! start's seeds, in a new file, counting no attempt (ADR 0138); its clean
//! stop resumes as at `batch`. The loop's reads of the work items waiting
//! take them as the crawl knows them (ADR 0142's note of #2168): they
//! leave out those it leased or ended in a batch they do not see and add
//! those it made pending there, a retry or a page an attempt added. The
//! loop settles each attempt once, as delivery's settlement does; a later
//! end of an attempt that ended is a late answer, which settles nothing
//! (#2660). Each case also draws its memory budget, which the pending
//! work items share with the Frontier's visits (#2169): 0, where the
//! pending work items are never whole in memory, a small one they outgrow
//! and spill from, or the default. 16 cases in the Quick suite and 256 in
//! the Pre-merge suite (`proptest_config`).
#![expect(
    clippy::disallowed_methods,
    reason = "the model reads the test Clock and the seeded Entropy (ADR 0059); its SQL statements are its own, on no Shared path (ADR 0140)"
)]

use goodfetch_protocol::point_in_time;
use rstest::rstest;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime};

use goodfetch_counted_work::CountedWork;
use goodfetch_engine::admission::Keys;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::egress::Policy;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::mask::Masks;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::run_state::{Durability, RunStateOptions, RunStateTables, Syncing, run_row};
use goodfetch_engine::runs::lifecycle::{self, Next, RunEvent};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_fetch_tier::{HeldPlace, HopChecks};
use goodfetch_protocol::foxhound::crawl::{RequestSeed, Seed};
use goodfetch_protocol::foxhound::frontier::{
    CrawlRequestEnqueueLinksParams, CrawlRequestEnqueueParams, Enqueued, EnqueuedLink,
    EnqueuedLinks, HttpMethod, NotAddedReason,
};
use goodfetch_protocol::foxhound::outcomes::OutcomeKind;
use goodfetch_protocol::foxhound::session_pool::ServingSession;
use goodfetch_protocol::page::{Locator, PageId};
use goodfetch_protocol::run::durability::BatchThreshold;
use goodfetch_protocol::run::{Lifecycle, RunId};
use goodfetch_session_pool::{Effect, PoolKey, PoolSettings, SessionPool};
use goodfetch_test_support::{CrashKind, CrashVfs, TestEnv, after_crash};
use proptest::prelude::*;
use proptest::sample::Index;
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};
use rusqlite::{Connection, OptionalExtension as _};
use tokio::runtime::Runtime;

use crate::attempt_outcome::{Ended, Ending, Outcome};
use crate::intake::Intake;
use crate::invariants::{Invariants, fixture};
use crate::lease::{CommitError, Leases, WorkItemLease};
use crate::policy::CrawlPolicy;
use crate::run_state::admission::{Enqueue, Link, LinksBatch, LinksRequest};
use crate::run_state::asks::{Ask, Queued, Staged};
use crate::run_state::{
    Asked, Asking, AttemptSessions, Escalated, Message, PoolStatus, Question, RunState, StateError,
    Stored, Tally, Unkeyed, Within, mailbox,
};
use crate::staging::Staging;
use crate::tier_choice::TierChoices;
use crate::work_items::{self, Again, Changed, Failure, Leased, Unsuccessful};

/// How many pages a case's crawl may be given: few, so that most are
/// given more than once.
const PAGES: usize = 6;

/// The crawl's policy: a work item is tried again once.
const POLICY: CrawlPolicy = CrawlPolicy {
    handler_timeout: Duration::from_mins(1),
    retry_max: 1,
    retry_handler_failed: false,
    retry_engine_panicked: true,
    retry_rate_limit: false,
    handler_concurrency: 16,
};

/// How many unkeyed work items the loop keys in one sealed batch.
const KEYED_AT_ONCE: usize = 2;

/// The tables of a crawl's run file.
const TABLES: [RunStateTables; 14] = [
    work_items::TABLES,
    crate::labels::TABLES,
    crate::tier_choice::TABLES,
    goodfetch_dataset::TABLES,
    goodfetch_session_pool::TABLES,
    goodfetch_frontier::VISITED_TABLES,
    goodfetch_frontier::SCOPE_TABLES,
    goodfetch_frontier::BOUNDS_TABLES,
    goodfetch_frontier::RULES_TABLES,
    goodfetch_frontier::payload::TABLES,
    crate::invariants::fixture::PAGE_DECLARED,
    goodfetch_frontier::sitemap::TABLES,
    goodfetch_frontier::syndication::TABLES,
    goodfetch_frontier::trap_links::TABLES,
];

/// The domain key every page waits under.
const KEY: &str = "shop.test";

/// How long an attempt's lease lasts: the model's clock never moves.
const LEASE: Duration = Duration::from_secs(70);

/// The Error codes the model's work items fail with.
const HANDLER_FAILED: &str = "handler_failed";
const ENGINE_PANICKED: &str = "engine_panicked";
const HANDLER_LOST: &str = "handler_lost";
const SITE_REFUSED: &str = "robots_txt_disallowed";

/// How an attempt ends.
#[derive(Clone, Copy, Debug)]
enum How {
    /// It commits, with what it staged.
    Commit,
    /// Its handler fails with a failure of its own, which is not retried.
    Fail,
    /// It panics inside the engine.
    Panic,
}

#[derive(Clone, Debug)]
enum Transition {
    /// These pages are given as seeds to the running crawl.
    Seed(Vec<usize>),
    /// The loop keys the next unkeyed work items, in a sealed batch.
    Seal,
    /// The loop claims this many of the next pending work items.
    Lease(usize),
    /// An attempt enqueues this page.
    Enqueue(Index, usize),
    /// An attempt ends.
    End(Index, How),
    /// The failures are re-admitted.
    Readmit,
    /// The next pending work item's site asked not to send it: it fails
    /// with no attempt.
    Refuse,
    /// The idle loop asks whether the crawl drained.
    Drain,
    /// The crawl stops cleanly, its leases released, and resumes; or,
    /// with a crash, its process crashes or the power goes inside the
    /// stop, once its last write, the release, was handed to the file.
    Stop(Option<CrashKind>),
    /// The process crashes or the power goes, and the crawl resumes. A
    /// power cut ends the case with what the resumed crawl holds.
    Crash(CrashKind),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Pending,
    Leased,
    Succeeded,
    Failed(&'static str),
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Leased => "leased",
            Self::Succeeded => "succeeded",
            Self::Failed(_) => "failed",
        }
    }
}

/// One work item: its page, and its place among the work items, which is
/// the order the places were given in.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Item {
    page: usize,
    place: u64,
    status: Status,
    keyed: bool,
    attempts: u32,
    /// Its attempts as its latest admission found them.
    retried_from: u32,
    epoch: u64,
}

impl Item {
    fn added(page: usize, place: u64, keyed: bool) -> Self {
        Self {
            page,
            place,
            status: Status::Pending,
            keyed,
            attempts: 0,
            retried_from: 0,
            epoch: 0,
        }
    }

    /// Whether it has a retry left since its latest admission.
    fn may_retry(&self) -> bool {
        self.attempts - self.retried_from <= POLICY.retry_max
    }
}

/// One attempt: its work item's page, the pages it staged, each with the
/// place its enqueue reserved, and whether it ended.
#[derive(Clone, Debug)]
struct Attempt {
    page: usize,
    staged: Vec<(usize, u64)>,
    over: bool,
}

/// The case's bound, in pages: `crawl.max_requests`, and the path
/// budget of `/p/*`, which counts every page.
#[derive(Clone, Copy, Debug)]
struct Bound {
    max_requests: usize,
    path_budget: usize,
}

impl Bound {
    /// Both at as many pages as a case may give: only a page counted
    /// twice reaches it.
    const LOOSE: Self = Self {
        max_requests: PAGES,
        path_budget: PAGES,
    };

    /// Why a page the crawl does not hold is not added while `counted`
    /// requests count against the bound: `crawl.max_requests`, checked
    /// before the path budget.
    fn past(self, counted: usize) -> Option<NotAddedReason> {
        if counted >= self.max_requests {
            Some(NotAddedReason::MaxRequests)
        } else if counted >= self.path_budget {
            Some(NotAddedReason::PathBudget)
        } else {
            None
        }
    }
}

/// The Durability level a case runs at (`run_state.durability`, ADR
/// 0142): one of the five presets, `batch` and `off` with no threshold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Level {
    Full,
    Fast,
    Periodic,
    Batch,
    Off,
}

impl Level {
    const ALL: [Self; 5] = [
        Self::Full,
        Self::Fast,
        Self::Periodic,
        Self::Batch,
        Self::Off,
    ];

    /// Whether a claim, a key, an attempt's enqueue and its end ride the
    /// open batch: `batch` and `off`.
    fn batches(self) -> bool {
        matches!(self, Self::Batch | Self::Off)
    }

    /// Whether each write that needs a sync is synced as it is answered:
    /// `full` only. `fast` syncs none, and `periodic` one once its interval
    /// passed, which no case's lasts.
    fn syncs(self) -> bool {
        self == Self::Full
    }

    /// Whether a power cut may take even the start's write, so it is left
    /// to the engine's own model: `fast` and `periodic`.
    fn may_lose_its_start(self) -> bool {
        matches!(self, Self::Fast | Self::Periodic)
    }

    /// Whether any crash discards the run file: `off`.
    fn discards(self) -> bool {
        self == Self::Off
    }

    /// The Run state's level: the preset, `batch` and `off` with no
    /// threshold, so only a barrier, a seal or the writer's end writes the
    /// open batch.
    fn durability(self) -> Durability {
        let unbounded = |preset: Durability| Durability {
            pages: BatchThreshold::Never,
            interval: BatchThreshold::Never,
            bytes: BatchThreshold::Never,
            ..preset
        };
        match self {
            Self::Full => Durability::FULL,
            Self::Fast => Durability::FAST,
            Self::Periodic => Durability::periodic(Duration::from_hours(1)),
            Self::Batch => unbounded(Durability::BATCH),
            Self::Off => unbounded(Durability::OFF),
        }
    }
}

/// What a step answered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Answer {
    /// It asked nothing.
    #[default]
    Nothing,
    /// Why each page given was not added, `None` for one added; `None`
    /// once the crawl's intake closed, or the attempt that gave it ended.
    Admitted(Option<Vec<Option<NotAddedReason>>>),
    /// The pages keyed, in order.
    Keyed(Vec<usize>),
    /// The pages leased, in order.
    Leased(Vec<usize>),
    /// Whether the attempt's end ended its work item's lease.
    Ended(bool),
    /// How many failures were re-admitted; `None` once the intake closed.
    Readmitted(Option<u64>),
    /// Whether a work item was refused.
    Refused(bool),
    /// Whether the crawl's intake is closed; `None` while an attempt is in
    /// flight, when the loop does not ask.
    Drained(Option<bool>),
}

/// What the Run state must give: the work items, in the order of their
/// places, the attempts, in claim order, whether the intake is closed, and
/// what the last step answered.
#[derive(Clone, Debug)]
struct Model {
    items: Vec<Item>,
    next_place: u64,
    attempts: Vec<Attempt>,
    closed: bool,
    /// The Run's Lifecycle, changed only through `runs::lifecycle::apply`
    /// (ADR 0128).
    lifecycle: Lifecycle,
    /// The Run's Lifecycle as the last commit left it: what a reader sees.
    written_lifecycle: Lifecycle,
    answered: Answer,
    /// The Run's Lifecycle and work items after each write since the last one
    /// that was synced, that one's first: what a power cut may leave.
    unsynced: Vec<(Lifecycle, Vec<Item>)>,
    crashed: bool,
    level: Level,
    /// How many seeds the crawl's start gave, the first pages: what a
    /// crawl discarded at `off` starts again with.
    seeds: usize,
    /// The Run's memory budget (`run_state.memory.budget`).
    budget: u64,
    bound: Bound,
    /// The work items as the last commit left them: what a reader sees.
    written: Vec<Item>,
}

/// The work items as a crawl resumed after a crash finds them: each one
/// still leased, whose engine stopped without settling it, is tried again
/// while it has a retry left and fails with `handler_lost` otherwise.
fn recovered(mut items: Vec<Item>) -> Vec<Item> {
    for item in &mut items {
        if item.status == Status::Leased {
            item.status = if item.may_retry() {
                Status::Pending
            } else {
                Status::Failed(HANDLER_LOST)
            };
        }
    }
    items
}

/// The work items once the opening crawl keyed each of them.
fn keyed(mut items: Vec<Item>) -> Vec<Item> {
    for item in &mut items {
        item.keyed = true;
    }
    items
}

/// What the run file shows of each work item, in the order of their
/// places: its page, its status, whether it is keyed, its attempts and its
/// lease epoch.
type View = Vec<(usize, String, bool, u32, u64)>;

fn view_of(items: &[Item]) -> View {
    items
        .iter()
        .map(|item| {
            (
                item.page,
                item.status.as_str().to_owned(),
                item.keyed,
                item.attempts,
                item.epoch,
            )
        })
        .collect()
}

/// The requests by state: how many work items are left to deliver, and how
/// many requests ended `succeeded`, and `failed` under each Error code.
type Counts = (u64, u64, Vec<(String, u64)>);

fn counts_of(items: &[Item]) -> Counts {
    let count = |counted: &dyn Fn(&Item) -> bool| {
        u64::try_from(items.iter().filter(|item| counted(item)).count()).unwrap()
    };
    let mut failed = BTreeMap::<&str, u64>::new();
    for item in items {
        if let Status::Failed(code) = item.status {
            *failed.entry(code).or_default() += 1;
        }
    }
    (
        count(&|item| matches!(item.status, Status::Pending | Status::Leased)),
        count(&|item| item.status == Status::Succeeded),
        failed
            .into_iter()
            .map(|(code, count)| (code.to_owned(), count))
            .collect(),
    )
}

impl Model {
    fn holds(&self, page: usize) -> bool {
        self.items.iter().any(|item| item.page == page)
    }

    fn item(&mut self, page: usize) -> &mut Item {
        self.items
            .iter_mut()
            .find(|item| item.page == page)
            .expect("invariant: an attempt's work item is held")
    }

    /// Adds `page` at the next place, keyed as every admission of a
    /// running crawl keys what it adds, unless the crawl holds it or its
    /// work items reached the bound; answers why it was not added.
    fn add(&mut self, page: usize) -> Option<NotAddedReason> {
        if self.holds(page) {
            return Some(NotAddedReason::Duplicate);
        }
        if let Some(reason) = self.bound.past(self.items.len()) {
            return Some(reason);
        }
        self.items.push(Item::added(page, self.next_place, true));
        self.next_place += 1;
        None
    }

    /// Applies `event` to the Run's Lifecycle through the Run's transition
    /// table (ADR 0128), failing the test if the table refuses it.
    fn apply_lifecycle(&mut self, event: RunEvent) {
        self.lifecycle = step_lifecycle(self.lifecycle, event);
    }

    /// A write left the work items as they are now: `synced`, a write that
    /// needs a sync, it is the oldest a power cut may leave at `full`. At
    /// `full`, `fast` and `periodic` it commits as it is answered; at
    /// `batch` and `off` it rides the open batch, which a barrier
    /// ([`committed`](Self::committed)) commits.
    fn wrote(&mut self, synced: bool) {
        if self.level.batches() {
            return;
        }
        if synced && self.level.syncs() {
            self.unsynced.clear();
        }
        self.unsynced.push((self.lifecycle, self.items.clone()));
        self.written.clone_from(&self.items);
        self.written_lifecycle = self.lifecycle;
    }

    /// The process crashed: the OS wrote every commit it was given, so the
    /// work items as they are now are the oldest a power cut may leave.
    fn landed(&mut self) {
        self.unsynced = vec![(self.lifecycle, self.items.clone())];
        self.written.clone_from(&self.items);
        self.written_lifecycle = self.lifecycle;
    }

    /// At `batch` and `off`, a barrier commits the open batch with its own
    /// write, synced at `batch`: the file holds the work items as they are
    /// now.
    fn committed(&mut self) {
        if self.level.batches() {
            self.unsynced = vec![(self.lifecycle, self.items.clone())];
            self.written.clone_from(&self.items);
            self.written_lifecycle = self.lifecycle;
        }
    }

    /// The loop's read of the next `count` work items that are pending and
    /// keyed, by page, as the crawl knows them, whether or not a commit
    /// wrote their latest change (ADR 0142's note of #2168): a leased one
    /// does not take the place of one still pending (#2660).
    fn waiting(&self, count: usize) -> Vec<usize> {
        self.items
            .iter()
            .filter(|item| item.status == Status::Pending && item.keyed)
            .take(count)
            .map(|item| item.page)
            .collect()
    }

    /// Leases the work item of `page`.
    fn lease(&mut self, page: usize) {
        let item = self.item(page);
        item.status = Status::Leased;
        item.attempts += 1;
        item.epoch += 1;
    }

    fn seed(&mut self, pages: &[usize]) -> Answer {
        if self.closed {
            self.committed();
            return Answer::Admitted(None);
        }
        let refused: Vec<Option<NotAddedReason>> =
            pages.iter().map(|page| self.add(*page)).collect();
        self.wrote(refused.contains(&None));
        self.committed();
        Answer::Admitted(Some(refused))
    }

    /// Keys the next unkeyed work items, a sealed batch of them, in a
    /// write that needs no sync of its own, which the loop seals when it
    /// keyed any; answers their pages.
    fn seal(&mut self) -> Vec<usize> {
        let pages = self
            .items
            .iter_mut()
            .filter(|item| !item.keyed)
            .take(KEYED_AT_ONCE)
            .map(|item| {
                item.keyed = true;
                item.page
            })
            .collect::<Vec<usize>>();
        self.wrote(false);
        if !pages.is_empty() {
            self.committed();
        }
        pages
    }

    fn claim(&mut self, count: usize) -> Answer {
        let pages = self.waiting(count);
        for page in &pages {
            self.lease(*page);
            self.attempts.push(Attempt {
                page: *page,
                staged: Vec::new(),
                over: false,
            });
        }
        self.wrote(false);
        Answer::Leased(pages)
    }

    /// An attempt's enqueue, which rides its attempt's batch at `batch`:
    /// the bound counts the work items and the pages the attempt staged
    /// that no other admission added since, not other attempts' staged
    /// pages, which their commits count.
    fn enqueue(&mut self, index: usize, page: usize) -> Answer {
        let attempt = &self.attempts[index];
        if attempt.over {
            return Answer::Admitted(None);
        }
        if self.holds(page) || attempt.staged.iter().any(|(staged, _)| *staged == page) {
            return Answer::Admitted(Some(vec![Some(NotAddedReason::Duplicate)]));
        }
        let staged = attempt
            .staged
            .iter()
            .filter(|(staged, _)| !self.holds(*staged))
            .count();
        if let Some(reason) = self.bound.past(self.items.len() + staged) {
            return Answer::Admitted(Some(vec![Some(reason)]));
        }
        // Its place is reserved at once, in a write synced at `full`.
        self.attempts[index].staged.push((page, self.next_place));
        self.next_place += 1;
        self.wrote(true);
        Answer::Admitted(Some(vec![None]))
    }

    fn end(&mut self, index: usize, how: How) -> Answer {
        let attempt = self.attempts[index].clone();
        if attempt.over {
            return Answer::Ended(false);
        }
        self.attempts[index].over = true;
        match how {
            How::Commit => {
                self.item(attempt.page).status = Status::Succeeded;
                // A page another admission added meanwhile is not added
                // again, and the commit admits each page again, in order,
                // against the bound the other commits brought it nearer.
                for (page, place) in attempt.staged {
                    if !self.holds(page) && self.bound.past(self.items.len()).is_none() {
                        self.items.push(Item::added(page, place, true));
                    }
                }
                self.items.sort_by_key(|item| item.place);
            }
            How::Fail => self.item(attempt.page).status = Status::Failed(HANDLER_FAILED),
            How::Panic => {
                let item = self.item(attempt.page);
                item.status = if item.may_retry() {
                    Status::Pending
                } else {
                    Status::Failed(ENGINE_PANICKED)
                };
            }
        }
        self.wrote(true);
        Answer::Ended(true)
    }

    fn readmit(&mut self) -> Answer {
        if self.closed {
            self.committed();
            return Answer::Readmitted(None);
        }
        self.apply_lifecycle(RunEvent::RetryFailed);
        let mut readmitted = 0;
        for item in &mut self.items {
            if matches!(item.status, Status::Failed(_)) {
                item.status = Status::Pending;
                item.retried_from = item.attempts;
                readmitted += 1;
            }
        }
        self.wrote(readmitted > 0);
        self.committed();
        Answer::Readmitted(Some(readmitted))
    }

    fn refuse(&mut self) -> Answer {
        let refused = self.waiting(1);
        for page in &refused {
            self.lease(*page);
            self.item(*page).status = Status::Failed(SITE_REFUSED);
            self.wrote(true);
        }
        Answer::Refused(!refused.is_empty())
    }

    fn drain(&mut self) -> Answer {
        let any = |items: &[Item], status| items.iter().any(|item| item.status == status);
        if any(&self.items, Status::Leased) {
            return Answer::Drained(None);
        }
        self.closed = !any(&self.items, Status::Pending);
        if self.closed {
            self.apply_lifecycle(RunEvent::Finish);
        }
        self.wrote(false);
        Answer::Drained(Some(self.closed))
    }

    /// The crawl stops cleanly: its last write releases its leases, and
    /// the program's own stop counts no attempt.
    fn release(&mut self) {
        for item in &mut self.items {
            if item.status == Status::Leased {
                item.status = Status::Pending;
                item.attempts -= 1;
            }
        }
        self.apply_lifecycle(RunEvent::Pause);
        self.wrote(false);
        self.committed();
    }

    /// The crawl's process crashes: the OS still writes what it was given,
    /// every commit, and at `batch` the open batch is lost. The resumed
    /// crawl recovers its leases in a write of its own.
    fn crash(&mut self) {
        if self.level.batches() {
            self.items.clone_from(&self.written);
            self.lifecycle = self.written_lifecycle;
        } else {
            self.landed();
        }
        self.apply_lifecycle(RunEvent::EngineLost);
        self.items = recovered(std::mem::take(&mut self.items));
        self.resume();
    }

    /// The crawl crashes as `kind` says: at `off` its run file is
    /// discarded and it starts again from its start's seeds, counting no
    /// attempt; below it a process crash resumes it, and a power cut ends
    /// the case.
    fn crashes(&mut self, kind: CrashKind) {
        match kind {
            _ if self.level.discards() => {
                *self = Self::started(self.seeds, (self.level, self.budget), self.bound);
            }
            CrashKind::Process => self.crash(),
            CrashKind::PowerCut => self.crashed = true,
        }
    }

    /// The crawl resumes: nothing of its process is left but the work
    /// items, which it keys, a sealed batch at a time.
    fn resume(&mut self) {
        self.apply_lifecycle(RunEvent::Resume);
        self.attempts.clear();
        self.closed = self.lifecycle == Lifecycle::Finished;
        self.wrote(false);
        self.committed();
        while !self.seal().is_empty() {}
    }
}

impl Model {
    /// A crawl started with the seeds of the first `count` pages, at
    /// `level`, within `budget` bytes of memory, under `bound`.
    fn started(count: usize, (level, budget): (Level, u64), bound: Bound) -> Self {
        // The seeds the start wrote, which no gate had keyed.
        let items: Vec<Item> = (0..count)
            .map(|page| Item::added(page, u64::try_from(page).unwrap(), false))
            .collect();
        let lifecycle = step_lifecycle(Lifecycle::Running, RunEvent::Start);
        Self {
            unsynced: vec![(lifecycle, items.clone())],
            written: items.clone(),
            items,
            next_place: u64::try_from(count).unwrap(),
            attempts: Vec::new(),
            closed: false,
            lifecycle,
            written_lifecycle: lifecycle,
            answered: Answer::Nothing,
            crashed: false,
            level,
            seeds: count,
            budget,
            bound,
        }
    }
}

/// Applies `event` to `state` through the Run's transition table (ADR 0128),
/// panicking if the table refuses it.
fn step_lifecycle(state: Lifecycle, event: RunEvent) -> Lifecycle {
    match lifecycle::apply(state, event) {
        Ok(Next::To(next)) => next,
        Ok(Next::Unchanged) => state,
        Err(refused) => panic!("the Run's table refused {refused}"),
    }
}

fn lifecycle_str(lifecycle: Lifecycle) -> &'static str {
    match lifecycle {
        Lifecycle::Running => "running",
        Lifecycle::Stopped => "stopped",
        Lifecycle::Finished => "finished",
        Lifecycle::Failed => "failed",
    }
}

/// Applies `event` to the `run` row's persisted Lifecycle through the Run's
/// transition table, writing any state change back to the run file.
fn write_lifecycle(connection: &Connection, event: RunEvent) -> rusqlite::Result<Lifecycle> {
    let current = run_row::lifecycle(connection)?;
    let next = match lifecycle::apply(current, event) {
        Ok(Next::To(next)) => {
            connection.execute("UPDATE run SET lifecycle = ?1", [lifecycle_str(next)])?;
            next
        }
        Ok(Next::Unchanged) => current,
        Err(refused) => panic!("the Run's table refused {refused}"),
    };
    Ok(next)
}

impl ReferenceStateMachine for Model {
    type State = Self;
    type Transition = Transition;

    fn init_state() -> BoxedStrategy<Self> {
        let budget = prop_oneof![
            Just(0),
            Just(SMALL_BUDGET),
            Just(RunStateOptions::default().memory_budget),
        ];
        (
            1_usize..4,
            proptest::sample::select(Level::ALL.as_slice()),
            budget,
        )
            .prop_flat_map(|(count, level, budget)| {
                // Loose, or one bound at fewer pages, down to the seeds.
                let bound = prop_oneof![
                    Just(Bound::LOOSE),
                    (count..=PAGES).prop_map(|max_requests| Bound {
                        max_requests,
                        path_budget: PAGES,
                    }),
                    (count..=PAGES).prop_map(|path_budget| Bound {
                        max_requests: PAGES,
                        path_budget,
                    }),
                ];
                (Just((count, level, budget)), bound)
            })
            .prop_map(|((count, level, budget), bound)| {
                Self::started(count, (level, budget), bound)
            })
            .boxed()
    }

    fn transitions(state: &Self) -> BoxedStrategy<Transition> {
        let crash = if state.level.may_lose_its_start() {
            Just(CrashKind::Process).boxed()
        } else {
            prop_oneof![Just(CrashKind::Process), Just(CrashKind::PowerCut)].boxed()
        };
        let how = prop_oneof![
            3 => Just(How::Commit),
            1 => Just(How::Fail),
            2 => Just(How::Panic),
        ];
        prop_oneof![
            3 => proptest::collection::vec(0..PAGES, 1..4).prop_map(Transition::Seed),
            2 => Just(Transition::Seal),
            4 => (1_usize..3).prop_map(Transition::Lease),
            3 => (any::<Index>(), 0..PAGES).prop_map(|(attempt, page)| Transition::Enqueue(attempt, page)),
            5 => (any::<Index>(), how).prop_map(|(attempt, how)| Transition::End(attempt, how)),
            1 => Just(Transition::Readmit),
            1 => Just(Transition::Refuse),
            1 => Just(Transition::Drain),
            1 => proptest::option::weighted(0.5, crash.clone()).prop_map(Transition::Stop),
            2 => crash.prop_map(Transition::Crash),
        ]
        .boxed()
    }

    fn apply(mut model: Self, transition: &Transition) -> Self {
        model.answered = Answer::Nothing;
        if model.crashed {
            return model;
        }
        let attempts = model.attempts.len();
        let chosen = |index: &Index| (attempts > 0).then(|| index.index(attempts));
        model.answered = match transition {
            Transition::Seed(pages) => model.seed(pages),
            Transition::Seal => Answer::Keyed(model.seal()),
            Transition::Lease(count) => model.claim(*count),
            Transition::Enqueue(index, page) => {
                chosen(index).map_or(Answer::Nothing, |index| model.enqueue(index, *page))
            }
            Transition::End(index, how) => {
                chosen(index).map_or(Answer::Nothing, |index| model.end(index, *how))
            }
            Transition::Readmit => model.readmit(),
            Transition::Refuse => model.refuse(),
            Transition::Drain => model.drain(),
            Transition::Stop(crash) => {
                model.release();
                match crash {
                    None => model.resume(),
                    Some(kind) => model.crashes(*kind),
                }
                Answer::Nothing
            }
            Transition::Crash(kind) => {
                model.crashes(*kind);
                Answer::Nothing
            }
        };
        model
    }
}

/// A crawl as one process holds it: its run file's writer, its Run state,
/// the mailbox other tasks ask it over, and its attempts, in claim order.
struct Crawl {
    owner: TaskOwner,
    writer: goodfetch_engine::run_state::RunState,
    stored: Stored,
    state: RunState,
    asking: Asking,
    asked: Asked,
    leases: Leases,
    attempts: Vec<Running>,
    /// How many attempts hold their lease.
    in_flight: usize,
    /// What its attempts' links batches are keyed under, as their pages'
    /// tasks key them.
    invariants: Invariants,
    egress: Arc<Policy>,
    /// Its counted work.
    work: CountedWork,
}

/// One attempt of the subject's crawl: its lease, and whether the loop
/// settled it, which its first end does, as the model's [`Attempt`] is
/// `over` once it ended.
#[derive(Clone)]
struct Running {
    leased: Leased,
    lease: WorkItemLease,
    settled: bool,
}

impl Crawl {
    /// What `call`, another task's, is answered once the loop, which this
    /// plays, took its ask from the mailbox and answered it.
    async fn asks<T>(&mut self, call: impl Future<Output = Result<T, StateError>>) -> T {
        let answer = async {
            let ask = self
                .asked
                .next()
                .await
                .expect("invariant: the mailbox is open");
            let Message::Question(question) = ask else {
                panic!("the model asks its Run state alone");
            };
            self.state.answer(question).await;
        };
        let (answered, ()) = tokio::join!(call, answer);
        answered.expect("the Run state answers")
    }
}

/// The Run state under test: a run file on the crash VFS, and the crawl
/// that runs on it until it stops or crashes.
struct Subject {
    runtime: Runtime,
    env: TestEnv,
    vfs: CrashVfs,
    path: PathBuf,
    level: Level,
    /// The Run's memory budget.
    budget: u64,
    /// The bound its start records.
    bound: Bound,
    /// The pages its start gave as seeds.
    seeds: Vec<usize>,
    /// How many run files a crash at `off` discarded.
    discarded: usize,
    crawl: Option<Crawl>,
    finished: bool,
    changed: bool,
    reader: RefCell<Option<Connection>>,
}

static EVERY_HOST: LazyLock<Arc<Policy>> =
    LazyLock::new(|| Arc::new(Policy::new(&["*"], &[] as &[&str]).unwrap()));

/// A memory budget that holds a few pending work items, which a case's
/// crawl outgrows as its pages add more: they spill from memory.
const SMALL_BUDGET: u64 = 2 << 10;

/// Bounds the crawl in the run file `connection` holds at as many
/// requests as `bound` says, its whole and under `/p/*` (#2169).
fn record(connection: &Connection, bound: Bound) -> rusqlite::Result<()> {
    let max = |pages: usize| i64::try_from(pages).unwrap();
    connection.execute(
        "INSERT INTO bounds (id, max_requests, learning) VALUES (1, ?1, ?2)",
        (
            max(bound.max_requests),
            goodfetch_frontier::Bounds::default().learning,
        ),
    )?;
    connection.execute(
        "INSERT INTO bounds_path_budgets (position, pattern, max_requests) VALUES (0, '/p/*', ?1)",
        [max(bound.path_budget)],
    )?;
    Ok(())
}

/// The requests the run file `connection` counted as admitted, its whole
/// and under `/p/*`.
fn admitted(connection: &Connection) -> (u64, u64) {
    let count = |sql: &str| {
        connection
            .prepare_cached(sql)
            .unwrap()
            .query_row([], |row| row.get::<_, i64>(0))
            .optional()
            .unwrap()
            .map_or(0, |count| u64::try_from(count).unwrap())
    };
    (
        count("SELECT count FROM bounds_admitted WHERE id = 1"),
        count("SELECT admitted FROM bounds_path_counts WHERE pattern = '/p/*'"),
    )
}

/// The seed of the page `page`.
fn seed(page: usize) -> Seed {
    Seed::Request(RequestSeed {
        url: url(page),
        label: "page".to_owned(),
        payload: None,
        priority: 0,
        forefront: false,
        method: HttpMethod::get(),
        body: None,
        headers: std::collections::BTreeMap::new(),
        secret_headers: std::collections::BTreeMap::new(),
        key: None,
    })
}

fn url(page: usize) -> String {
    format!("https://shop.test/p/{page}")
}

/// The page at `url`.
fn page(url: &str) -> usize {
    url.rsplit('/')
        .next()
        .and_then(|page| page.parse().ok())
        .unwrap_or_else(|| panic!("{url} is no page of the model"))
}

/// When the model's attempts end: their outcomes' times are not its
/// subject.
fn ended_at() -> SystemTime {
    point_in_time::from_rfc3339("2026-01-05T09:00:00Z").unwrap()
}

fn failure(code: &str) -> Failure {
    Failure::new(code, "the model's failure")
}

/// Why each of `answers` says its request was not added, `None` for one
/// added: a duplicate, or past the bound, the only refusals the model's
/// pages meet.
fn refused(answers: &[Enqueued]) -> Vec<Option<NotAddedReason>> {
    answers
        .iter()
        .map(|answer| match answer {
            Enqueued::Added { .. } => None,
            Enqueued::NotAdded {
                reason:
                    reason @ (NotAddedReason::Duplicate
                    | NotAddedReason::MaxRequests
                    | NotAddedReason::PathBudget),
                ..
            } => Some(reason.clone()),
            Enqueued::NotAdded { .. } => panic!("a page was refused: {answer:?}"),
        })
        .collect()
}

/// What the run file `connection` reads shows of each work item.
fn view(connection: &Connection) -> View {
    connection
        .prepare_cached(
            "SELECT url, status, domain_key IS NOT NULL, attempts, lease_epoch FROM work_items
             ORDER BY position",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                page(&row.get::<_, String>(0)?),
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                u64::try_from(row.get::<_, i64>(4)?).unwrap(),
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// The requests by state `tally` counts.
fn counts(tally: &Tally) -> Counts {
    let ended = |kind| -> Vec<(String, u64)> {
        tally
            .ended(&kind)
            .map(|(name, count)| (name.to_owned(), count))
            .collect()
    };
    assert_eq!(
        (ended(OutcomeKind::Skipped), ended(OutcomeKind::Blocked)),
        (Vec::new(), Vec::new()),
        "the model skips and blocks no request"
    );
    let succeeded = ended(OutcomeKind::Succeeded)
        .into_iter()
        .map(|(_, count)| count)
        .sum();
    (tally.left(), succeeded, ended(OutcomeKind::Failed))
}

/// Starts a fresh run file with `seeds` and `bound`, or resumes an existing
/// one (recovering leases and moving the persisted `run` Lifecycle through the
/// Run's transition table).
fn open_run_file(
    connection: &Connection,
    bound: Bound,
    egress: &Policy,
    start: Option<Vec<Seed>>,
    crashed: bool,
    intake: &Intake,
) -> rusqlite::Result<Invariants> {
    if start.is_some() {
        connection.execute(
            "INSERT INTO run (run_id, kind, needs, caller, epoch, inputs, lifecycle, started_at)
             VALUES ('model', 'crawl', 'foxhound', 'os_user', 1, '{}', 'running', '2026-01-05T09:00:00Z')",
            [],
        )?;
        record(connection, bound)?;
    }
    let invariants = fixture::within(connection, goodfetch_frontier::Scope::default())?;
    if let Some(seeds) = start {
        work_items::admit_seeds(
            connection,
            &mut work_items::Positions::of(connection)?,
            &invariants,
            egress,
            &fixture::checked(&invariants, seeds),
        )?;
    } else {
        work_items::recover_leases(
            connection,
            &failure(HANDLER_LOST),
            POLICY.retry_max,
            ended_at(),
            &mut Changed::default(),
        )?;
        if crashed {
            write_lifecycle(connection, RunEvent::EngineLost)?;
        }
        let lifecycle = write_lifecycle(connection, RunEvent::Resume)?;
        if lifecycle == Lifecycle::Finished {
            assert!(
                intake.close_if_drained(connection)?,
                "a finished Run has no unsettled work items"
            );
        }
    }
    Ok(invariants)
}

impl Subject {
    /// A crawl started with the seeds of `pages` on a run file of its
    /// own, at `level`, within `budget` bytes of memory, under `bound`.
    fn new((level, budget): (Level, u64), bound: Bound, pages: &[usize]) -> Self {
        let env = TestEnv::in_memory();
        let folder = env
            .folder()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .replace(' ', "-");
        let vfs = CrashVfs::register(&format!("run-state-model-{folder}"), env.seed()).unwrap();
        let path = env.folder().join("run.sqlite");
        let mut subject = Self {
            runtime: goodfetch_test_support::runtime(),
            env,
            vfs,
            path,
            level,
            budget,
            bound,
            seeds: pages.to_vec(),
            discarded: 0,
            crawl: None,
            finished: false,
            changed: true,
            reader: RefCell::new(None),
        };
        subject.open(Some(pages.iter().copied().map(seed).collect()), false);
        subject
    }

    fn crawl(&mut self) -> &mut Crawl {
        self.crawl
            .as_mut()
            .expect("invariant: the crawl runs until the case ends")
    }

    /// A connection of its own on the run file, which reads what the
    /// writer committed.
    fn reader(&self) -> Connection {
        Connection::open_with_flags_and_vfs(
            &self.path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            self.vfs.name(),
        )
        .unwrap()
    }

    fn with_reader<T>(&self, read: impl FnOnce(&Connection) -> T) -> T {
        let mut reader = self.reader.borrow_mut();
        let connection = reader.get_or_insert_with(|| self.reader());
        read(connection)
    }

    fn close_reader(&self) {
        self.reader.borrow_mut().take();
    }

    /// The crawl's process ends: its writer stops and its tasks end.
    fn close(&mut self) {
        self.close_reader();
        if let Some(crawl) = self.crawl.take() {
            let Crawl {
                owner,
                writer,
                stored,
                state,
                attempts,
                ..
            } = crawl;
            // Every handle on the writer goes before its owner waits for it.
            drop((writer, stored, state, attempts));
            self.runtime.block_on(owner.wait());
        }
    }

    /// Opens the crawl on the run file: started with the seeds of `start`,
    /// which no gate keys, or resumed, as its driver resumes it, each
    /// attempt in flight counted as `handler_lost` and every work item
    /// keyed before its Run state opens.
    fn open(&mut self, start: Option<Vec<Seed>>, crashed: bool) {
        let (path, seed) = (self.path.clone(), self.env.seed());
        let options = RunStateOptions {
            vfs: Some(self.vfs.name().to_owned()),
            durability: self.level.durability(),
            memory_budget: self.budget,
            ..RunStateOptions::default()
        };
        let (start_time, bound) = (self.env.start_time(), self.bound);
        let crawl = self.runtime.block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            let writer = goodfetch_engine::run_state::RunState::open(
                path,
                &options,
                TABLES.to_vec(),
                1,
                &owner,
            )
            .await
            .unwrap();
            let egress = Arc::clone(&EVERY_HOST);
            let admitting = Arc::clone(&egress);
            let resumed = start.is_none();
            let intake = Intake::default();
            let intake_for_open = intake.clone();
            let invariants = writer
                .write(move |connection| {
                    open_run_file(
                        connection,
                        bound,
                        &admitting,
                        start,
                        crashed,
                        &intake_for_open,
                    )
                })
                .await
                .unwrap();
            let staging = Staging::default();
            let keys = Keys::new(|_| KEY.to_owned());
            let metrics = Metrics::none();
            let stored = Stored::new(
                writer.clone(),
                Within {
                    egress: Arc::clone(&egress),
                    invariants: invariants.clone(),
                    staging: staging.clone(),
                    intake,
                    recorder: None,
                },
                (
                    keys.clone(),
                    Clock::paused(start_time),
                    Entropy::seeded(seed),
                ),
                &metrics,
            );
            if resumed {
                loop {
                    let unkeyed = stored.unkeyed(KEYED_AT_ONCE).await.unwrap();
                    if unkeyed.is_empty() {
                        break;
                    }
                    let keys = unkeyed
                        .into_iter()
                        .map(|(_, waiting)| (waiting.id, KEY.to_owned()))
                        .collect();
                    stored.key(keys, Unkeyed::Opening).await.unwrap();
                    stored.seal().await.unwrap();
                }
            }
            let (pool, opening) = stored.open(Entropy::seeded(seed), false).await.unwrap();
            let (asking, asked) = mailbox(CountedWork::default());
            let state_owner = owner.state_owner();
            let admission = super::test_admission(&self.env, &writer, 64, false).await;
            Crawl {
                owner,
                writer,
                stored: stored.clone(),
                state: RunState::owned(
                    admission,
                    pool,
                    TierChoices::default(),
                    opening,
                    stored,
                    state_owner,
                ),
                asking,
                asked,
                leases: Leases::new(Clock::paused(start_time), "model", 1)
                    .staging_in(staging)
                    .keyed_by(keys),
                attempts: Vec::new(),
                in_flight: 0,
                invariants,
                egress,
                work: metrics.counted_work().clone(),
            }
        });
        self.crawl = Some(crawl);
    }

    /// Gives `pages` as seeds to the running crawl, as another task does;
    /// answers why each was not added, `None` once the intake closed.
    fn seeds(&mut self, pages: &[usize]) -> Option<Vec<Option<NotAddedReason>>> {
        let seeds = pages.iter().copied().map(seed).collect();
        let crawl = self
            .crawl
            .as_mut()
            .expect("invariant: the crawl runs until the case ends");
        let asking = crawl.asking.clone();
        self.runtime
            .block_on(crawl.asks(asking.seeds(seeds, None)))
            .map(|answers| {
                refused(
                    &answers
                        .expect("no attempt")
                        .expect("the model's seeds are valid"),
                )
            })
    }

    /// The attempt at `index` enqueues `page`.
    fn enqueue(&mut self, index: usize, page: usize) -> Option<Vec<Option<NotAddedReason>>> {
        let crawl = self
            .crawl
            .as_mut()
            .expect("invariant: the crawl runs until the case ends");
        let leased = &crawl.attempts[index].leased;
        let enqueue = Enqueue {
            request: CrawlRequestEnqueueParams {
                run_id: RunId::parse("model").unwrap(),
                crawl_request_id: leased.crawl_request.id.clone(),
                lease_epoch: leased.lease_epoch,
                url: url(page),
                label: "page".to_owned(),
                payload: None,
                priority: 0,
                forefront: false,
                method: HttpMethod::get(),
                body: None,
                headers: std::collections::BTreeMap::new(),
                secret_headers: std::collections::BTreeMap::new(),
                key: None,
                page_id: None,
            },
            payload: None,
            document: None,
            from: leased.url.clone(),
        };
        let asking = crawl.asking.clone();
        self.runtime
            .block_on(crawl.asks(asking.enqueue(enqueue)))
            .map(|answer| refused(&[answer.expect("the model's pages are valid")]))
    }

    /// The attempt at `index` asks the loop to stage the links to `pages`
    /// as a program's batch, as its page's task asks: the job the loop
    /// answers, which the task has not polled yet.
    fn links(&mut self, index: usize, pages: &[usize]) -> Queued<Staged<EnqueuedLinks>> {
        let crawl = self
            .crawl
            .as_mut()
            .expect("invariant: the crawl runs until the case ends");
        let leased = &crawl.attempts[index].leased;
        let params = CrawlRequestEnqueueLinksParams {
            run_id: RunId::parse("model").unwrap(),
            crawl_request_id: leased.crawl_request.id.clone(),
            lease_epoch: leased.lease_epoch,
            locator: Locator::new(PageId("model".to_owned()), "a"),
            label: "page".to_owned(),
            payload: None,
            payloads: None,
            include: Vec::new(),
            exclude: Vec::new(),
            limit: None,
            priority: 0,
        };
        let base = goodfetch_frontier::Url::parse(&leased.crawl_request.url).unwrap();
        let encoding = goodfetch_frontier::Encoding::for_label(b"utf-8").unwrap();
        let links = pages
            .iter()
            .map(|&page| {
                let href = url(page);
                let keyed = goodfetch_frontier::key_link(
                    crawl.invariants.frontier(),
                    &crawl.egress,
                    goodfetch_frontier::Link {
                        href: &href,
                        base: &base,
                        encoding,
                        keeps_fragment: false,
                        narrowing: goodfetch_frontier::Narrowing::none(),
                    },
                );
                Link::Keyed {
                    href,
                    keyed,
                    payload: None,
                    trap: None,
                }
            })
            .collect();
        let batch = LinksBatch {
            request: LinksRequest::of(&params),
            invariants: crawl.invariants.clone(),
            links,
            refused_payload: None,
            from: None,
            work: goodfetch_counted_work::CountedWork::default(),
        };
        let (answer, answered) = tokio::sync::oneshot::channel();
        let ask = Question::Stored(Box::new(Ask::Links {
            links: batch,
            answer,
        }));
        self.runtime
            .block_on(async {
                crawl.state.answer(ask).await;
                answered.await
            })
            .expect("the loop answers a links batch")
    }

    /// The page's task waits for `queued`, its links batch's job: why the
    /// crawl did not add each link, `None` for added.
    fn linked(&self, queued: Queued<Staged<EnqueuedLinks>>) -> Vec<Option<NotAddedReason>> {
        let answered = self.runtime.block_on(queued).unwrap();
        answered
            .expect("the attempt holds its lease")
            .expect("the batch is valid")
            .links
            .into_iter()
            .map(|link| match link {
                EnqueuedLink::Added { .. } => None,
                EnqueuedLink::NotAdded { reason, .. } => Some(reason),
                link => panic!("a link was not judged: {link:?}"),
            })
            .collect()
    }

    /// How many reads of the Frontier's state its admissions made from
    /// the run file (`F3.state_reads`).
    fn state_reads(&self) -> u64 {
        self.crawl
            .as_ref()
            .expect("invariant: the crawl runs until the case ends")
            .work
            .read(goodfetch_counted_work::Row::StateReads)
    }

    /// The loop claims the next `count` pending work items, in a write
    /// that needs no sync of its own, and grants each one's attempt its
    /// lease; answers their pages.
    fn lease(&mut self, count: usize) -> Vec<usize> {
        let crawl = self
            .crawl
            .as_mut()
            .expect("invariant: the crawl runs until the case ends");
        let asked: Vec<(String, String)> = self
            .runtime
            .block_on(crawl.state.waiting(None, count))
            .unwrap()
            .into_iter()
            .map(|waiting| (waiting.id, waiting.key))
            .collect();
        if asked.is_empty() {
            return Vec::new();
        }
        let leased = self.runtime.block_on(crawl.state.leasable(asked)).unwrap();
        let claim = crawl
            .writer
            .write_with(Syncing::Deferred { charged: 0 }, crawl.state.claim(&leased));
        // The loop does not wait for its claim; the model does, so that
        // every step's file is the one it checks, and the Run state hears
        // the answer at its next operation as the loop's does.
        let unclaimed = self.runtime.block_on(claim).unwrap();
        assert!(
            unclaimed.is_empty(),
            "a claim found its rows changed: {unclaimed:?}"
        );
        crawl
            .state
            .claiming(Box::pin(std::future::ready(Ok(unclaimed))), &leased);
        let _clock = self.runtime.enter();
        leased
            .into_iter()
            .map(|leased| {
                let lease = crawl.leases.grant(
                    crate::lease::request_ref(&leased.crawl_request),
                    leased.lease_epoch,
                    LEASE,
                );
                let page = page(&leased.crawl_request.url);
                crawl.attempts.push(Running {
                    leased,
                    lease,
                    settled: false,
                });
                crawl.in_flight += 1;
                page
            })
            .collect()
    }

    /// The attempt at `index` ends as `how` says, in its outcome's one
    /// job; answers whether that ended its work item's lease. The loop
    /// settles an attempt once, as delivery's settlement does: a later end
    /// of an attempt that ended is a late answer, which settles nothing,
    /// so a retry or a re-admission since stays pending (#2660).
    fn end(&mut self, index: usize, how: How) -> bool {
        let crawl = self
            .crawl
            .as_mut()
            .expect("invariant: the crawl runs until the case ends");
        let Running {
            leased,
            lease,
            settled,
        } = crawl.attempts[index].clone();
        crawl.attempts[index].settled = true;
        let attempt = (leased.crawl_request.id.clone(), leased.lease_epoch);
        let unsuccessful = |unsuccessful| Ending::End {
            work_item: attempt.0.clone(),
            lease_epoch: attempt.1,
            unsuccessful,
            ended_at: ended_at(),
        };
        let ending = {
            let _clock = self.runtime.enter();
            match how {
                How::Commit => {
                    match lease.committing(&crawl.writer, &Masks::new(), ended_at()) {
                        Ok(commit) => Ending::Commit(commit),
                        Err(CommitError::LeaseLost) => {
                            if !settled {
                                // No job ran: its work item stays leased.
                                let committed = crawl.state.commits();
                                crawl.state.settled(leased, Again::Not, committed);
                            }
                            return false;
                        }
                        Err(error) => panic!("the commit failed: {error:?}"),
                    }
                }
                How::Fail => {
                    lease.release();
                    unsuccessful(Unsuccessful::Failed(failure(HANDLER_FAILED)))
                }
                How::Panic => {
                    // The engine's panic ended the attempt, while it still
                    // ran: what it staged goes with its lease, and it ends
                    // as a failed attempt does (#2285).
                    lease.release();
                    let panicked = failure(ENGINE_PANICKED);
                    unsuccessful(
                        if POLICY.retry_engine_panicked && POLICY.may_retry(leased.tries) {
                            Unsuccessful::Retried(panicked)
                        } else {
                            Unsuccessful::Failed(panicked)
                        },
                    )
                }
            }
        };
        let outcome = Outcome {
            scored: goodfetch_session_pool::Changes::default(),
            chosen: None,
            revisit: None,
            touch_visited: false,
            claim_judgement: None,
            discovered_feeds: None,
            warc_files: Vec::new(),
            ending,
        };
        let outcomes = crawl.state.outcome_writer();
        let written = self
            .runtime
            .block_on(async { outcomes.end(outcome).await.await })
            .unwrap();
        crawl.state.changed(written.answer.changed);
        let (ended, again) = match written.answer.ended {
            Ended::Committed(committed) => {
                let _clock = self.runtime.enter();
                let committed = lease.committed(Ok(Some(committed))).unwrap();
                // The model reads every page it leases back from the file.
                crawl.state.added(committed.keyed, written.commits);
                (true, Again::Not)
            }
            Ended::LeaseLost => (false, Again::Not),
            Ended::Unsuccessful { ended, again, .. } => {
                (ended, if ended { again } else { Again::Not })
            }
            Ended::SourceRead { .. } => panic!("the model reads no sitemap or feed"),
        };
        if !settled {
            crawl.state.settled(leased, again, written.commits);
        }
        if ended {
            crawl.in_flight -= 1;
        }
        ended
    }

    /// The loop keys the next unkeyed work items, in a sealed batch that
    /// needs no sync of its own, and seals it when it keyed any, letting
    /// the whole index of pending work items go, as `key_new` does; answers
    /// their pages.
    fn seal(&mut self) -> Vec<usize> {
        let stored = self.crawl().stored.clone();
        let unkeyed = self
            .runtime
            .block_on(stored.unkeyed(KEYED_AT_ONCE))
            .unwrap();
        let pages = unkeyed.iter().map(|(url, _)| page(url)).collect();
        if !unkeyed.is_empty() {
            let keys = unkeyed
                .into_iter()
                .map(|(_, waiting)| (waiting.id, KEY.to_owned()))
                .collect();
            self.runtime
                .block_on(stored.key(keys, Unkeyed::Opening))
                .unwrap();
            let crawl = self
                .crawl
                .as_mut()
                .expect("invariant: the crawl runs until the case ends");
            self.runtime.block_on(crawl.state.spill().seal()).unwrap();
        }
        pages
    }

    /// Re-admits the failures, as another task asks it; answers how many,
    /// `None` once the intake closed. The crawl declares every Label its
    /// requests name, so none is refused.
    fn readmit(&mut self) -> Option<u64> {
        let crawl = self
            .crawl
            .as_mut()
            .expect("invariant: the crawl runs until the case ends");
        let asking = crawl.asking.clone();
        self.runtime
            .block_on(crawl.asks(asking.readmit(false)))
            .map(|readmitted| readmitted.expect("the crawl declares every Label"))
    }

    /// The next pending work item fails with no attempt: its site asked
    /// not to send it. Answers whether there was one.
    fn refuse(&mut self) -> bool {
        let crawl = self
            .crawl
            .as_mut()
            .expect("invariant: the crawl runs until the case ends");
        let Some(waiting) = self
            .runtime
            .block_on(crawl.state.waiting(None, 1))
            .unwrap()
            .pop()
        else {
            return false;
        };
        let unsent = [(waiting.id, failure(SITE_REFUSED), ended_at())];
        self.runtime
            .block_on(crawl.state.end_unsent(unsent, ended_at(), |_| None))
            .unwrap()
            == 1
    }

    /// The loop, once no attempt is in flight, asks whether the crawl
    /// drained; answers whether its intake closed, `None` when it did not
    /// ask.
    fn drain(&mut self) -> Option<bool> {
        if self.crawl().in_flight > 0 {
            return None;
        }
        let counted = self.crawl().state.counted();
        let unwritten = (failure("outcome_unwritten"), POLICY.retry_max);
        let crawl = self
            .crawl
            .as_mut()
            .expect("invariant: the crawl runs until the case ends");
        let (short, changed) = self
            .runtime
            .block_on(crawl.state.close_if_drained(counted, unwritten, ended_at()))
            .unwrap();
        let state = &mut self.crawl().state;
        state.changed(changed);
        if short.is_none() {
            state.spill();
        } else {
            let writer = self.crawl().writer.clone();
            self.runtime
                .block_on(writer.write_deferred(|connection| {
                    write_lifecycle(connection, RunEvent::Finish).map(drop)
                }))
                .unwrap();
        }
        Some(short.is_some())
    }

    /// The crawl stops cleanly: its last write releases its leases and moves
    /// the Run's Lifecycle through the Run's transition table.
    fn release(&mut self) {
        let writer = self.crawl().writer.clone();
        self.runtime
            .block_on(writer.write(|connection| {
                work_items::release_leases(connection)?;
                write_lifecycle(connection, RunEvent::Pause).map(drop)
            }))
            .unwrap();
    }

    /// The crawl's process ends as `crash` says, cleanly with none, and
    /// the next process resumes it; a power cut ends the case with what
    /// the resumed crawl holds. At `off`, any crash discards the run file,
    /// and the crawl starts again.
    fn ends(&mut self, crash: Option<CrashKind>, unsynced: &[(Lifecycle, Vec<Item>)]) {
        match crash {
            None => {
                self.close();
                self.open(None, false);
            }
            Some(kind) if self.level.discards() => self.discard(kind),
            Some(CrashKind::Process) => {
                self.crash(CrashKind::Process);
                self.open(None, true);
            }
            Some(CrashKind::PowerCut) => {
                self.power_cut(unsynced);
                self.close();
                self.finished = true;
            }
        }
    }

    /// The crawl's process crashes as `kind` says; answers the Run's Lifecycle
    /// and what the file the next process opens shows of each work item, once
    /// it passed `PRAGMA integrity_check`.
    fn crash(&mut self, kind: CrashKind) -> (Lifecycle, View) {
        self.close_reader();
        self.vfs.crash(kind);
        self.close();
        let connection = after_crash(&self.vfs, &self.path.to_string_lossy()).unwrap();
        (run_row::lifecycle(&connection).unwrap(), view(&connection))
    }

    /// The crawl's process crashes as `kind` says at `off`: the model
    /// checks that the file it leaves holds the "unclean" mark, or that a
    /// power cut damaged it, which is what makes the engine's next start
    /// discard it (ADR 0138), and then does as that start does itself: the
    /// crawl starts again from its start's seeds, in a new run file. The
    /// engine's discard is tested in `goodfetch-engine`'s
    /// `engine::tests::durability`.
    fn discard(&mut self, kind: CrashKind) {
        self.close_reader();
        self.vfs.crash(kind);
        self.close();
        let marks = Connection::open_with_flags_and_vfs(
            &self.path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
            self.vfs.name(),
        )
        .and_then(|connection| {
            connection.query_row("SELECT count(*) FROM unclean", [], |row| {
                row.get::<_, i64>(0)
            })
        });
        let damaged = |error: &rusqlite::Error| {
            matches!(
                error.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
            )
        };
        assert!(
            match &marks {
                Ok(marks) => *marks > 0,
                Err(error) => kind == CrashKind::PowerCut && damaged(error),
            },
            "the run file a {kind:?} at `off` left: {marks:?}"
        );
        self.discarded += 1;
        self.path = self
            .env
            .folder()
            .join(format!("run-{}.sqlite", self.discarded));
        let seeds = self.seeds.iter().copied().map(seed).collect();
        self.open(Some(seeds), false);
    }

    /// The power goes, and the crawl resumes: the file holds the Lifecycle and
    /// work items as one of `unsynced` has them, the model's after each write
    /// from the last synced one on, and the resumed crawl, given every
    /// page again, adds each one it does not hold, once, until its work
    /// items reach the bound (or accepts none when it already finished).
    fn power_cut(&mut self, unsynced: &[(Lifecycle, Vec<Item>)]) {
        let (landed_lifecycle, landed) = self.crash(CrashKind::PowerCut);
        let (survived_lifecycle, survived) = unsynced
            .iter()
            .find(|(lifecycle, items)| *lifecycle == landed_lifecycle && view_of(items) == landed)
            .unwrap_or_else(|| {
                panic!(
                    "the power cut left ({landed_lifecycle:?}, {landed:?}), which none of these writes left: {unsynced:?}"
                )
            });
        let expected_lifecycle = step_lifecycle(
            step_lifecycle(*survived_lifecycle, RunEvent::EngineLost),
            RunEvent::Resume,
        );
        self.open(None, true);
        let resumed = keyed(recovered(survived.clone()));
        self.holds(&resumed, &resumed, expected_lifecycle);
        let pages: Vec<usize> = (0..PAGES).collect();
        let mut held: Vec<usize> = resumed.iter().map(|item| item.page).collect();
        let expected_again = if expected_lifecycle == Lifecycle::Finished {
            None
        } else {
            let new = pages
                .iter()
                .map(|page| {
                    if held.contains(page) {
                        return Some(NotAddedReason::Duplicate);
                    }
                    let past = self.bound.past(held.len());
                    if past.is_none() {
                        held.push(*page);
                    }
                    past
                })
                .collect();
            Some(new)
        };
        held.sort_unstable();
        let again = self.seeds(&pages);
        let mut all: Vec<usize> = view(&self.reader())
            .into_iter()
            .map(|(page, ..)| page)
            .collect();
        all.sort_unstable();
        assert_eq!((again, all), (expected_again, held));
    }

    /// Checks that the run file holds the Lifecycle `written_lifecycle` and the
    /// work items `written`, the last commit's, each counted once as admitted,
    /// that the requests by state the Run state counts in memory are those of
    /// `items`, every write's, and the run file's those of `written`; with
    /// nothing left to commit, the two counts are one.
    fn holds(&self, items: &[Item], written: &[Item], written_lifecycle: Lifecycle) {
        let crawl = self
            .crawl
            .as_ref()
            .expect("invariant: the crawl runs until the case ends");
        let tally = crawl.state.tally();
        let (lifecycle, file_view, file_admitted, read) = self.with_reader(|connection| {
            (
                run_row::lifecycle(connection).unwrap(),
                view(connection),
                admitted(connection),
                Tally::read(connection).unwrap(),
            )
        });
        let items_written = u64::try_from(written.len()).unwrap();
        assert_eq!(lifecycle, written_lifecycle);
        assert_eq!(
            (file_view, file_admitted, counts(&tally), counts(&read)),
            (
                view_of(written),
                (items_written, items_written),
                counts_of(items),
                counts_of(written)
            )
        );
        if view_of(items) == view_of(written) {
            assert_eq!(*tally, read);
        }
    }
}

impl StateMachineTest for Subject {
    type SystemUnderTest = Self;
    type Reference = Model;

    fn init_test(model: &Model) -> Self {
        let pages: Vec<usize> = model.items.iter().map(|item| item.page).collect();
        Self::new((model.level, model.budget), model.bound, &pages)
    }

    fn apply(mut subject: Self, model: &Model, transition: Transition) -> Self {
        if subject.finished {
            subject.changed = false;
            return subject;
        }
        let attempts = subject.crawl().attempts.len();
        let chosen = |index: Index| (attempts > 0).then(|| index.index(attempts));
        let mut changed = true;
        let answered = match transition {
            Transition::Seed(pages) => Answer::Admitted(subject.seeds(&pages)),
            Transition::Seal => Answer::Keyed(subject.seal()),
            Transition::Lease(count) => Answer::Leased(subject.lease(count)),
            Transition::Enqueue(index, page) => chosen(index).map_or_else(
                || {
                    changed = false;
                    Answer::Nothing
                },
                |index| Answer::Admitted(subject.enqueue(index, page)),
            ),
            Transition::End(index, how) => chosen(index).map_or_else(
                || {
                    changed = false;
                    Answer::Nothing
                },
                |index| Answer::Ended(subject.end(index, how)),
            ),
            Transition::Readmit => Answer::Readmitted(subject.readmit()),
            Transition::Refuse => Answer::Refused(subject.refuse()),
            Transition::Drain => Answer::Drained(subject.drain()),
            Transition::Stop(crash) => {
                subject.release();
                subject.ends(crash, &model.unsynced);
                Answer::Nothing
            }
            Transition::Crash(kind) => {
                subject.ends(Some(kind), &model.unsynced);
                Answer::Nothing
            }
        };
        subject.changed = changed;
        assert_eq!(
            answered, model.answered,
            "the step answered otherwise than the model says: {model:?}"
        );
        subject
    }

    fn check_invariants(subject: &Self, model: &Model) {
        if !subject.finished && subject.changed {
            subject.holds(&model.items, &model.written, model.written_lifecycle);
        }
    }

    fn teardown(mut subject: Self, _: Model) {
        subject.close();
    }
}

prop_state_machine! {
    #![proptest_config(goodfetch_test_support::proptest_config())]

    /// Covers: `story:3-176`, `story:3-151`
    #[test]
    fn the_run_state_holds_its_models_work_items_and_counts_through_admissions_endings_panics_and_crashes(
        sequential 1..40 => Subject
    );
}

/// A re-admission the loop answers before it settles an attempt that
/// failed for good, whose outcome was answered in the open batch, commits
/// that batch with the work item pending again: the settlement, which
/// comes after, leaves it pending to the loop's reads (#2679).
#[test]
fn a_work_item_readmitted_before_its_failed_attempt_settles_stays_pending() {
    let mut subject = Subject::new(
        (Level::Batch, RunStateOptions::default().memory_budget),
        Bound::LOOSE,
        &[0],
    );
    assert_eq!(subject.seal(), vec![0]);
    assert_eq!(subject.lease(1), vec![0]);
    let crawl = subject
        .crawl
        .as_mut()
        .expect("invariant: the crawl runs until the case ends");
    let Running { leased, lease, .. } = crawl.attempts[0].clone();
    lease.release();
    let outcome = Outcome {
        scored: goodfetch_session_pool::Changes::default(),
        chosen: None,
        revisit: None,
        touch_visited: false,
        claim_judgement: None,
        discovered_feeds: None,
        warc_files: Vec::new(),
        ending: Ending::End {
            work_item: leased.crawl_request.id.clone(),
            lease_epoch: leased.lease_epoch,
            unsuccessful: Unsuccessful::Failed(failure(HANDLER_FAILED)),
            ended_at: ended_at(),
        },
    };
    let outcomes = crawl.state.outcome_writer();
    let written = subject
        .runtime
        .block_on(async { outcomes.end(outcome).await.await })
        .unwrap();
    assert!(matches!(
        written.answer.ended,
        Ended::Unsuccessful {
            ended: true,
            again: Again::Not,
            ..
        }
    ));
    assert_eq!(subject.readmit(), Some(1));

    let crawl = subject
        .crawl
        .as_mut()
        .expect("invariant: the crawl runs until the case ends");
    crawl
        .state
        .settled(leased.clone(), Again::Not, written.commits);

    let waiting = subject
        .runtime
        .block_on(crawl.state.waiting(None, 1))
        .unwrap();
    assert_eq!(
        waiting
            .into_iter()
            .map(|waiting| waiting.id)
            .collect::<Vec<_>>(),
        vec![leased.crawl_request.id]
    );
    assert!(subject.runtime.block_on(crawl.state.any_pending()).unwrap());
    // The writer closes once nothing holds it.
    drop((outcomes, lease));
    subject.close();
}

/// The model and the subject, stepped together by hand: each step's
/// answer is the model's, which the test states, and leaves the run file
/// and the counts as the model's work items.
struct Lockstep {
    model: Model,
    subject: Subject,
}

impl Lockstep {
    /// A crawl started with the seeds of the first `count` pages under
    /// `bound`, at `level`, keyed and its work items all leased, an
    /// attempt each, in the order of their pages.
    fn leased(count: usize, level: (Level, u64), bound: Bound) -> Self {
        let mut model = Model::started(count, level, bound);
        let pages: Vec<usize> = (0..count).collect();
        let mut subject = Subject::new(level, bound, &pages);
        // The loop keys them a few at a time.
        for keyed in pages.chunks(KEYED_AT_ONCE) {
            assert_eq!(subject.seal(), keyed);
            assert_eq!(model.seal(), keyed);
        }
        assert_eq!(subject.lease(count), pages);
        assert_eq!(model.claim(count), Answer::Leased(pages));
        let lockstep = Self { model, subject };
        lockstep.holds();
        lockstep
    }

    fn holds(&self) {
        self.subject.holds(
            &self.model.items,
            &self.model.written,
            self.model.written_lifecycle,
        );
    }

    /// The attempt at `index` enqueues `page`, which `refused` says why
    /// the crawl did not add, `None` for added.
    fn enqueue(&mut self, index: usize, page: usize, refused: Option<NotAddedReason>) {
        let answer = Answer::Admitted(Some(vec![refused]));
        assert_eq!(self.model.enqueue(index, page), answer);
        assert_eq!(Answer::Admitted(self.subject.enqueue(index, page)), answer);
        self.holds();
    }

    /// The attempt at `index` commits, which adds the pages of `added`.
    fn commits(&mut self, index: usize, added: &[usize]) {
        let held: Vec<usize> = self.model.items.iter().map(|item| item.page).collect();
        assert_eq!(self.model.end(index, How::Commit), Answer::Ended(true));
        assert!(self.subject.end(index, How::Commit));
        let pages: Vec<usize> = self
            .model
            .items
            .iter()
            .map(|item| item.page)
            .filter(|page| !held.contains(page))
            .collect();
        assert_eq!(pages, added);
        self.holds();
    }

    fn close(mut self) {
        self.subject.close();
    }
}

/// While memory does not hold every visit, a program's links batch looks
/// its new URLs up in the run file on a reader before its job (G-11 Q6,
/// #2169): another batch that holds one of them, asked while that read is
/// pending, waits for its answer instead of reading it again, and the two
/// make one work item; a batch whose URLs memory holds is answered before
/// that read returns.
#[test]
fn a_batch_whose_urls_memory_holds_is_answered_while_another_batchs_lookup_is_pending() {
    let mut both = Lockstep::leased(4, (Level::Batch, 0), Bound::LOOSE);
    // Page 5, which the open batch holds, is in memory at a budget of 0.
    both.enqueue(3, 5, None);
    both.commits(3, &[5]);
    // The pages' tasks have not polled their jobs yet: page 4's lookup is
    // pending.
    let first = both.subject.links(0, &[4]);
    let second = both.subject.links(1, &[4]);
    let duplicate = Some(NotAddedReason::Duplicate);
    assert_eq!(
        both.model.enqueue(2, 5),
        Answer::Admitted(Some(vec![duplicate.clone()]))
    );
    let third = both.subject.links(2, &[5]);
    assert_eq!(both.subject.linked(third), vec![duplicate]);
    // The first batch reads page 4 from the file, the second its answer.
    let before = both.subject.state_reads();
    assert_eq!(both.subject.linked(first), vec![None]);
    let read = both.subject.state_reads() - before;
    assert_eq!(both.subject.linked(second), vec![None]);
    let reused = both.subject.state_reads() - before - read;
    // A lone batch that holds page 4 once both were written reads it as
    // the first did, and the second batch read one identity fewer.
    let fourth = both.subject.links(2, &[4]);
    let before = both.subject.state_reads();
    assert_eq!(both.subject.linked(fourth), vec![None]);
    let lone = both.subject.state_reads() - before;
    assert_eq!(
        (read, reused + 1),
        (lone, lone),
        "the second batch waits for the first's read of page 4"
    );
    for index in [0, 1, 2] {
        assert_eq!(
            both.model.enqueue(index, 4),
            Answer::Admitted(Some(vec![None]))
        );
    }
    both.holds();
    both.commits(0, &[4]);
    both.commits(1, &[]);
    both.close();
}

/// An attempt's staged pages count against `crawl.max_requests` with the
/// work items, less those another commit added since, which count once,
/// and another attempt's staged pages do not count (#2169).
#[rstest]
#[case::writing_each_attempt_with_no_memory((Level::Full, 0))]
#[case::writing_each_attempt_with_a_small_memory((Level::Full, SMALL_BUDGET))]
#[case::writing_each_attempt_with_the_default_memory((Level::Full, RunStateOptions::default().memory_budget))]
#[case::batching_with_no_memory((Level::Batch, 0))]
#[case::batching_with_a_small_memory((Level::Batch, SMALL_BUDGET))]
#[case::batching_with_the_default_memory((Level::Batch, RunStateOptions::default().memory_budget))]
fn an_attempts_staged_pages_count_against_the_bound_once(#[case] level: (Level, u64)) {
    let bound = Bound {
        max_requests: 5,
        path_budget: PAGES,
    };
    let mut both = Lockstep::leased(2, level, bound);
    both.enqueue(0, 2, None);
    both.enqueue(1, 2, None);
    both.enqueue(1, 3, None);
    both.commits(1, &[2, 3]);
    // 4 work items, and page 2, which the commit added, counts once.
    both.enqueue(0, 4, None);
    both.enqueue(0, 5, Some(NotAddedReason::MaxRequests));
    both.commits(0, &[4]);
    both.close();
}

/// A commit admits its attempt's staged pages again, each against the
/// path budget the other commits brought nearer, and adds none past it
/// (#2169).
#[rstest]
#[case::writing_each_attempt_with_no_memory((Level::Full, 0))]
#[case::writing_each_attempt_with_a_small_memory((Level::Full, SMALL_BUDGET))]
#[case::writing_each_attempt_with_the_default_memory((Level::Full, RunStateOptions::default().memory_budget))]
#[case::batching_with_no_memory((Level::Batch, 0))]
#[case::batching_with_a_small_memory((Level::Batch, SMALL_BUDGET))]
#[case::batching_with_the_default_memory((Level::Batch, RunStateOptions::default().memory_budget))]
fn a_commit_adds_no_staged_page_past_the_bound(#[case] level: (Level, u64)) {
    let bound = Bound {
        max_requests: PAGES,
        path_budget: 4,
    };
    let mut both = Lockstep::leased(2, level, bound);
    both.enqueue(0, 2, None);
    both.enqueue(0, 3, None);
    both.enqueue(1, 4, None);
    both.commits(1, &[4]);
    both.commits(0, &[2]);
    both.close();
}

/// Model-based safety and liveness proof for the Run state's analysis byte
/// budget (#3245 AC #2 and AC #5):
/// - **Safety:** under `waiting`, no Lease is issued past the budget unless
///   nothing is pending and nothing is in flight;
/// - **Liveness:** even when an attempt ends before its body guard drops (as
///   on a late handler answer), once the last guard drops and pending bytes
///   fall under the budget, the actor's `arm_wake` / `notified` wake never
///   stays parked forever and the next Lease is issued.
#[derive(Clone, Debug)]
enum BudgetStep {
    /// Attempt to lease up to `room` items.
    TryLease(usize),
    /// An in-flight attempt completes its fetch with `bytes`.
    FetchComplete(Index, u64),
    /// An in-flight attempt ends; if `late_drop` is true, its body guard
    /// remains alive until a later `DropLateGuard` step.
    EndAttempt(Index, bool),
    /// One late body guard drops after its attempt already ended.
    DropLateGuard(Index),
}

proptest! {
    #![proptest_config(goodfetch_test_support::proptest_config())]

    /// Covers: `setting:crawl.analysis.max_pending_bytes`
    #[test]
    fn analysis_budget_gate_safety_and_liveness(
        budget in prop_oneof![Just(None), Just(Some(0_u64)), Just(Some(512_u64)), Just(Some(1_024_u64))],
        steps in prop::collection::vec(
            prop_oneof![
                3 => (1_usize..=4).prop_map(BudgetStep::TryLease),
                2 => (any::<Index>(), 1_u64..=1_536).prop_map(|(i, b)| BudgetStep::FetchComplete(i, b)),
                2 => (any::<Index>(), any::<bool>()).prop_map(|(i, late)| BudgetStep::EndAttempt(i, late)),
                2 => any::<Index>().prop_map(BudgetStep::DropLateGuard),
            ],
            1..40,
        ),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        rt.block_on(async {
            type HeldWake = (
                std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
                bool,
            );
            let pending = goodfetch_fetch_tier::PendingBytes::untracked();
            let gate = crate::run_state::AnalysisBudget::of(
                goodfetch_fetch_tier::BudgetScope::Waiting,
                budget,
                0,
                pending.clone(),
            );
            let mut in_flight: Vec<(goodfetch_fetch_tier::AttemptBytes, Vec<goodfetch_fetch_tier::PendingBytesGuard>)> = Vec::new();
            let mut late_guards: Vec<goodfetch_fetch_tier::PendingBytesGuard> = Vec::new();
            let mut held_wake: Option<HeldWake> = None;

            for step in steps {
                match step {
                    BudgetStep::TryLease(room) => {
                        let before_pending = pending.read();
                        let before_in_flight = in_flight.len();
                        let allowed = gate.max_leases(before_in_flight, room, 1);
                        if let Some(limit) = budget {
                            if before_pending >= limit {
                                if before_pending == 0 && before_in_flight == 0 {
                                    prop_assert!(allowed <= 1);
                                } else {
                                    prop_assert_eq!(
                                        allowed,
                                        0,
                                        "leased past budget {} at pending={}, in_flight={}",
                                        limit,
                                        before_pending,
                                        before_in_flight
                                    );
                                }
                            } else {
                                prop_assert_eq!(allowed, room);
                            }
                        } else {
                            prop_assert_eq!(allowed, room);
                        }
                        if allowed == 0 {
                            gate.arm_wake();
                            if !gate.allows_plan(in_flight.len(), 1) {
                                let armed_with_bytes = pending.read() > 0;
                                let wake = gate.wake();
                                held_wake = Some((
                                    Box::pin(async move { wake.notified().await; }),
                                    armed_with_bytes,
                                ));
                            }
                        } else {
                            gate.disarm_wake();
                            held_wake = None;
                            for _ in 0..allowed {
                                in_flight.push((pending.attempt(), Vec::new()));
                            }
                        }
                    }
                    BudgetStep::FetchComplete(idx, bytes) => {
                        if !in_flight.is_empty() {
                            let i = idx.index(in_flight.len());
                            let guard = in_flight[i].0.hold(bytes);
                            in_flight[i].1.push(guard);
                        }
                    }
                    BudgetStep::EndAttempt(idx, late_drop) => {
                        if !in_flight.is_empty() {
                            let i = idx.index(in_flight.len());
                            let (attempt_bytes, guards) = in_flight.remove(i);
                            if late_drop {
                                // Keep the body guards alive past the attempt's end
                                // message (simulating a late guard drop).
                                late_guards.extend(guards);
                            } else {
                                drop(guards);
                                attempt_bytes.release_all();
                            }
                        }
                    }
                    BudgetStep::DropLateGuard(idx) => {
                        if !late_guards.is_empty() {
                            let i = idx.index(late_guards.len());
                            drop(late_guards.remove(i));
                        }
                    }
                }
            }

            // Liveness: once all in-flight attempts and late guards drop, pending
            // bytes reach 0, any wake armed while bytes were pending resolves
            // immediately without hanging (no fallback escape hatch), and the
            // Run state issues its next Lease.
            in_flight.clear();
            late_guards.clear();
            prop_assert_eq!(pending.read(), 0);
            if let Some((wake, armed_with_bytes)) = held_wake
                && armed_with_bytes
            {
                prop_assert!(
                    futures_util::FutureExt::now_or_never(wake).is_some(),
                    "liveness violation: actor remained parked after pending bytes returned to 0"
                );
            }
            prop_assert!(gate.allows_plan(0, 1), "next Lease must be issued once pending bytes == 0");
            Ok(())
        })?;
    }

    /// Model test for #3247 / #3248 / #3249: under `all_bodies`, no Lease is
    /// issued unless `pending + bodies * max_body_size <= budget`, hedges share
    /// the exact same atomic counter, pending bytes never exceed `budget` at
    /// any step, armed wakes always fire when bytes return to 0, and once room
    /// for a body exists, the next Lease is issued.
    /// Covers: `setting:crawl.analysis.budget_scope`, `setting:crawl.analysis.max_pending_bytes`
    #[test]
    fn analysis_budget_all_bodies_gate_safety_and_liveness(
        max_body in 256_u64..=1_024,
        budget_slots in 1_u64..=5,
        steps in prop::collection::vec(
            prop_oneof![
                3 => (0_u64..=2, any::<bool>()).prop_map(|(bodies, keep)| AllBodiesStep::TryLease { bodies, keep }),
                2 => (any::<Index>(), 0_u64..=1_024).prop_map(|(i, raw)| AllBodiesStep::DownloadComplete(i, raw)),
                2 => any::<Index>().prop_map(AllBodiesStep::EndAttempt),
                2 => Just(AllBodiesStep::TryHedge),
                2 => any::<Index>().prop_map(AllBodiesStep::DropHedge),
            ],
            1..50,
        ),
    ) {
        let budget = max_body * budget_slots;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        rt.block_on(async {
            let pending = goodfetch_fetch_tier::PendingBytes::untracked_with(
                goodfetch_fetch_tier::BudgetScope::AllBodies,
                Some(budget),
                max_body,
            );
            let gate = crate::run_state::AnalysisBudget::of(
                goodfetch_fetch_tier::BudgetScope::AllBodies,
                Some(budget),
                max_body,
                pending.clone(),
            );
            prop_assert_eq!(gate.fits_when_empty(2), budget_slots >= 2);
            let mut in_flight: Vec<(
                goodfetch_fetch_tier::AttemptBytes,
                u64,
                Vec<goodfetch_fetch_tier::PendingBytesGuard>,
            )> = Vec::new();
            let mut hedges: Vec<goodfetch_fetch_tier::HedgeBytesGuard> = Vec::new();
            let mut held_wake: Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>> = None;

            for step in steps {
                match step {
                    AllBodiesStep::TryLease { bodies, keep } => {
                        // Mirror RunState::plan: never plan 2 bodies when budget < 2 * max_body.
                        let effective_bodies = if bodies == 2 && !gate.fits_when_empty(2) {
                            1
                        } else {
                            bodies
                        };
                        let before = pending.read();
                        let fits = before + effective_bodies * max_body <= budget;
                        prop_assert_eq!(
                            gate.allows_plan(in_flight.len(), effective_bodies),
                            fits,
                            "allows_plan mismatch at pending={}, bodies={}, max_body={}, budget={}",
                            before,
                            effective_bodies,
                            max_body,
                            budget
                        );
                        let reserved = gate.try_reserve(effective_bodies, keep);
                        prop_assert_eq!(reserved.is_some(), fits);
                        if let Some(attempt_bytes) = reserved {
                            gate.disarm_wake();
                            held_wake = None;
                            in_flight.push((attempt_bytes, effective_bodies, Vec::new()));
                        } else {
                            gate.arm_wake();
                            if !gate.allows_plan(in_flight.len(), effective_bodies) {
                                let wake = gate.wake();
                                held_wake = Some(Box::pin(async move { wake.notified().await; }));
                            }
                        }
                    }
                    AllBodiesStep::DownloadComplete(idx, raw) => {
                        if !in_flight.is_empty() {
                            let i = idx.index(in_flight.len());
                            if in_flight[i].1 > 0 {
                                in_flight[i].1 -= 1;
                                // Accepted bodies never exceed `network.max_body_size`.
                                let actual = raw % (max_body + 1);
                                let guard = in_flight[i].0.body_fetched(actual);
                                in_flight[i].2.push(guard);
                            }
                        }
                    }
                    AllBodiesStep::EndAttempt(idx) => {
                        if !in_flight.is_empty() {
                            let i = idx.index(in_flight.len());
                            let (attempt_bytes, _, guards) = in_flight.remove(i);
                            drop(guards);
                            attempt_bytes.release_all();
                        }
                    }
                    AllBodiesStep::TryHedge => {
                        let before = pending.read();
                        let fits = before + max_body <= budget;
                        let guard = pending.try_reserve_hedge();
                        prop_assert_eq!(guard.is_some(), fits);
                        if let Some(guard) = guard {
                            hedges.push(guard);
                        }
                    }
                    AllBodiesStep::DropHedge(idx) => {
                        if !hedges.is_empty() {
                            let i = idx.index(hedges.len());
                            drop(hedges.remove(i));
                        }
                    }
                }
                let now = pending.read();
                prop_assert!(
                    now <= budget,
                    "all_bodies safety violation: pending={} > budget={}",
                    now,
                    budget
                );
            }

            // Liveness: dropping all attempts and hedges returns pending to 0,
            // resolves any armed wake immediately, and allows the next Lease.
            in_flight.clear();
            hedges.clear();
            prop_assert_eq!(pending.read(), 0);
            prop_assert!(pending.peak() <= budget);
            if let Some(wake) = held_wake {
                prop_assert!(
                    futures_util::FutureExt::now_or_never(wake).is_some(),
                    "all_bodies liveness violation: armed wake did not fire when bytes returned to 0"
                );
            }
            prop_assert!(gate.allows_plan(0, 1));
            Ok(())
        })?;
    }
}

/// Regression proof for F1(a) and F1(c) against the real [`RunState`] actor:
/// - F1(a): under `all_bodies` with `max_body <= budget < 2 * max_body` and
///   `races = true`, `RunState::plan` downgrades `Chosen::Racing` to a
///   1-body `Chosen::Planned` plan instead of deadlocking in `undrawn`.
/// - F1(c): when a concurrent hedge claims the last `all_bodies` slot before
///   leasing, pre-reservation fails before `RunState::lease`, keeping
///   `undrawn() == 0`.
#[test]
fn run_state_all_bodies_tier_race_downgrade_and_hedge_pre_reserve() {
    use goodfetch_engine::governor::Governor;
    use goodfetch_fetch_tier::{BudgetScope, HttpFrom, PendingBytes, RunTier};
    use goodfetch_session_pool::PoolSettings;

    use crate::hooks::Hooks;
    use crate::labels::Declared;
    use crate::run_state::{AnalysisAdmission, Chosen, Drawing};
    use crate::tier_choice::ForcedWallTest;

    let mut subject = Subject::new((Level::Batch, 64 * 1024), Bound::LOOSE, &[0, 1]);
    let sealed = subject.seal();
    assert_eq!(sealed.len(), 2);

    let pending = PendingBytes::untracked_with(BudgetScope::AllBodies, Some(1_536), 1_024);
    subject
        .crawl()
        .state
        .configure_analysis_budget(pending.clone());

    let governor = Governor::unsampled();
    let share = governor.join(1);
    let resolved = goodfetch_engine::settings::resolve(
        &goodfetch_engine::settings::Layers::default(),
        goodfetch_protocol::catalog::Product::Foxhound,
        goodfetch_protocol::catalog::Product::Foxhound,
    )
    .unwrap();
    let labels = Declared::none(&resolved);
    let hooks = Hooks::of(
        Vec::new(),
        &resolved,
        labels.hook_timeouts(),
        &goodfetch_counted_work::CountedWork::default(),
    );
    let drawing = Drawing {
        labels: &labels,
        settings: PoolSettings::of(&resolved),
        run_tier: RunTier::Auto,
        http_from: HttpFrom::Transport,
        wall_test: ForcedWallTest::Off,
        races: true,
        hooks: &hooks,
        reads_site_files: false,
        wall: (subject.env.start_time(), 0),
        places: &share,
    };

    // Concurrent hedge consumes the only 1024 B slot: pre-reservation fails
    // before claiming/drawing, keeping undrawn == 0 (F1c).
    let hedge = pending.try_reserve_hedge().expect("hedge takes sole slot");
    assert_eq!(
        subject.crawl().state.check_analysis_admission(0, 1, true),
        AnalysisAdmission::Held
    );
    assert!(
        subject
            .crawl()
            .state
            .reserve_analysis_leases(1, 1)
            .is_empty()
    );
    assert_eq!(subject.crawl().state.undrawn(), 0);
    drop(hedge);
    assert_eq!(
        subject.crawl().state.check_analysis_admission(0, 1, true),
        AnalysisAdmission::Allowed
    );

    // Now reserve 1 body (since 2 * max_body > budget downgrades racing) and plan+draw item 0.
    let needed = subject.crawl().state.needed_analysis_bodies(true);
    assert_eq!(needed, 1);
    let id0 = {
        let conn = subject.reader();
        conn.query_row("SELECT id FROM work_items ORDER BY id LIMIT 1", [], |row| {
            row.get::<_, String>(0)
        })
        .unwrap()
    };
    let reserved = subject
        .crawl()
        .state
        .reserve_analysis_leases(1, needed)
        .pop()
        .expect("1 body fits");
    let leased0 = {
        let crawl = subject.crawl.as_mut().unwrap();
        subject
            .runtime
            .block_on(crawl.state.leasable(vec![(id0, KEY.to_owned())]))
            .unwrap()
            .pop()
            .unwrap()
    };
    let planned0 = subject.crawl().state.plan(&drawing, leased0);
    let Ok(drawn0) = subject.crawl().state.draw(&drawing, planned0, reserved) else {
        panic!("downgraded 1-body plan must draw immediately");
    };
    assert!(
        matches!(drawn0.chosen, Chosen::Planned(_)),
        "must downgrade Racing to Planned when 2 * max_body > budget"
    );
    assert_eq!(subject.crawl().state.undrawn(), 0);
    drop(drawn0);
    assert_eq!(pending.read(), 0);
}

/// A real Run writer, live leases and one shared browser Session.
/// Settle the Session separately from the work item's eventual outcome.
fn loan_subject() -> Subject {
    let mut subject = Subject::new((Level::Batch, 64 * 1024), Bound::LOOSE, &[0, 1, 2]);
    assert_eq!(subject.seal().len(), 2);
    assert_eq!(subject.seal().len(), 1);
    assert_eq!(subject.lease(3).len(), 3);
    let pool = SessionPool::open(&subject.reader(), Entropy::seeded(subject.env.seed())).unwrap();
    subject.crawl().state.pool = pool.with_exempt_pools([PoolKey::Run].into());
    subject
}

fn browser_draw(leased: &Leased) -> Escalated {
    let resolved = goodfetch_engine::settings::resolve(
        &goodfetch_engine::settings::Layers::default(),
        goodfetch_protocol::catalog::Product::Foxhound,
        goodfetch_protocol::catalog::Product::Foxhound,
    )
    .unwrap();
    Escalated {
        attempt: leased.attempt_key().owned(),
        labels: Arc::new(crate::labels::Declared::none(&resolved)),
        pool: PoolKey::Run,
        domain_key: KEY.to_owned(),
        host: "shop.test".to_owned(),
        settings: PoolSettings::of(&resolved),
        now: ended_at(),
        place: HeldPlace::default(),
    }
}

impl Crawl {
    async fn draw_browser(&mut self, index: usize) -> ServingSession {
        let asking = self.asking.clone();
        let drawn = self
            .asks(asking.escalated(browser_draw(&self.attempts[index].leased)))
            .await;
        assert!(drawn.status == PoolStatus::Exempt);
        drawn.session
    }

    fn settle_browser(&mut self, index: usize, session: &ServingSession) {
        self.state.settle_sessions(
            AttemptSessions {
                session,
                escalated: None,
                transport: None,
                site_files: None,
                transport_answered: false,
            },
            &self.attempts[index].leased,
            Effect::Neutral,
            &browser_draw(&self.attempts[index].leased).settings,
            ended_at(),
        );
    }

    async fn reserve_browser(
        &mut self,
        session: &ServingSession,
    ) -> goodfetch_fetch_tier::Gating<'static, Result<(), goodfetch_engine::run_state::RunStateError>>
    {
        let asking = self.asking.clone();
        let lend =
            asking.reserve_for_lend(session.id.clone(), Arc::new(self.attempts[0].lease.clone()));
        let (reserved, ()) = tokio::join!(lend, self.answer_next());
        reserved.expect("an exclusive holder can bind")
    }

    async fn answer_next(&mut self) {
        let Some(Message::Question(question)) = self.asked.next().await else {
            panic!("expected a Session loan question");
        };
        self.state.answer(question).await;
    }
}

#[rstest]
#[case::requester_settles_first(0, false)]
#[case::peer_settles_first(1, true)]
fn lending_requires_the_requester_to_keep_its_hold(#[case] settled: usize, #[case] granted: bool) {
    use futures_util::FutureExt as _;
    let mut subject = loan_subject();
    let crawl = subject.crawl.as_mut().unwrap();
    subject.runtime.block_on(async {
        let session = crawl.draw_browser(0).await;
        let peer = crawl.draw_browser(1).await;
        assert_eq!(session.id, peer.id);
        let asking = crawl.asking.clone();
        let mut lend = asking.reserve_for_lend(
            session.id.clone(),
            Arc::new(crawl.attempts[0].lease.clone()),
        );
        assert!((&mut lend).now_or_never().is_none());
        crawl.answer_next().await;
        assert!((&mut lend).now_or_never().is_none());
        crawl.settle_browser(settled, &session);
        assert_eq!(
            lend.now_or_never().map(|reserved| reserved.is_some()),
            Some(granted)
        );
    });
    subject.close();
}

#[test]
fn lending_an_earlier_attempt_cannot_use_the_hold_of_its_retry() {
    let mut subject = loan_subject();
    let crawl = subject.crawl.as_mut().unwrap();
    subject.runtime.block_on(async {
        let session = crawl.draw_browser(0).await;
        let asking = crawl.asking.clone();
        let late = asking.reserve_for_lend(
            session.id.clone(),
            Arc::new(crawl.attempts[0].lease.clone()),
        );
        crawl.settle_browser(0, &session);
        let retry = crawl.attempts[0]
            .leased
            .clone()
            .after(Again::Retried)
            .unwrap();
        let drawn = crawl.asks(asking.escalated(browser_draw(&retry))).await;
        assert_eq!(drawn.session.id, session.id);
        let (reserved, ()) = tokio::join!(late, crawl.answer_next());
        assert!(reserved.is_none());
    });
    subject.close();
}

#[test]
fn lending_cancelled_after_binding_discards_the_queued_grant() {
    use futures_util::FutureExt as _;
    let mut subject = loan_subject();
    let crawl = subject.crawl.as_mut().unwrap();
    subject.runtime.block_on(async {
        let session = crawl.draw_browser(0).await;
        let mut commit = crawl.reserve_browser(&session).await;
        assert!((&mut commit).now_or_never().is_none());
        drop(commit);
        crawl.answer_next().await;
        assert_eq!(crawl.draw_browser(1).await.id, session.id);
    });
    subject.close();
}

#[test]
fn lending_cancelled_while_waiting_does_not_refuse_the_next_draw() {
    use futures_util::FutureExt as _;
    let mut subject = loan_subject();
    let crawl = subject.crawl.as_mut().unwrap();
    subject.runtime.block_on(async {
        let session = crawl.draw_browser(0).await;
        let peer = crawl.draw_browser(1).await;
        let asking = crawl.asking.clone();
        let mut lend = asking.reserve_for_lend(
            session.id.clone(),
            Arc::new(crawl.attempts[0].lease.clone()),
        );
        assert!((&mut lend).now_or_never().is_none());
        crawl.answer_next().await;
        drop(lend);
        assert_eq!(crawl.draw_browser(2).await.id, peer.id);
    });
    subject.close();
}

#[test]
fn lending_cancelled_before_binding_releases_the_pinned_session() {
    let mut subject = loan_subject();
    let crawl = subject.crawl.as_mut().unwrap();
    subject.runtime.block_on(async {
        let session = crawl.draw_browser(0).await;
        drop(crawl.reserve_browser(&session).await);
        assert_eq!(crawl.draw_browser(1).await.id, session.id);
    });
    subject.close();
}

#[test]
fn lending_requires_the_writer_to_commit_the_first_pinned_draw() {
    let mut subject = loan_subject();
    let crawl = subject.crawl.as_mut().unwrap();
    let session = subject.runtime.block_on(async {
        let session = crawl.draw_browser(0).await;
        let commit = crawl.reserve_browser(&session).await;
        let (granted, ()) = tokio::join!(commit, crawl.answer_next());
        granted.unwrap();
        session
    });
    let reopened = SessionPool::open(&subject.reader(), Entropy::seeded(subject.env.seed()))
        .unwrap()
        .with_exempt_pools([PoolKey::Run].into());
    assert_eq!(
        reopened.reserved_session(&PoolKey::Run).unwrap().id,
        session.id
    );
    subject.close();
}

#[test]
fn lending_never_grants_a_session_when_its_write_is_refused() {
    let mut subject = loan_subject();
    let crawl = subject.crawl.as_mut().unwrap();
    subject.runtime.block_on(async {
        let session = crawl.draw_browser(0).await;
        crawl
            .writer
            .write(|file| {
                file.execute_batch(
                    "CREATE TEMP TRIGGER refuse_loan BEFORE INSERT ON pool_sessions
             WHEN NEW.was_lent BEGIN SELECT RAISE(ABORT, 'loan rejected'); END;",
                )
            })
            .await
            .unwrap();
        let commit = crawl.reserve_browser(&session).await;
        let (granted, ()) = tokio::join!(commit, crawl.answer_next());
        assert!(matches!(
            granted,
            Err(goodfetch_engine::run_state::RunStateError::Sqlite { .. })
        ));
        assert_eq!(crawl.draw_browser(1).await.id, session.id);
    });
    subject.close();
}

/// Regression proof for F1(b) against the real [`RunState`] actor:
/// under `waiting` with `max_pending_bytes == 0`, when browser-Session draw
/// fails (`undrawn() == 1`), `allows_plan(active_in_flight = 0, _)` still
/// allows redraw once a browser-page place frees up.
#[test]
fn run_state_waiting_zero_budget_allows_undrawn_redraw() {
    use goodfetch_engine::governor::Governor;
    use goodfetch_fetch_tier::{BudgetScope, HttpFrom, PendingBytes, RunTier};
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::governor::WorkKind;
    use goodfetch_session_pool::PoolSettings;

    use crate::hooks::Hooks;
    use crate::labels::Declared;
    use crate::run_state::{AnalysisAdmission, Drawing};
    use crate::tier_choice::ForcedWallTest;

    let mut subject = Subject::new((Level::Batch, 64 * 1024), Bound::LOOSE, &[0]);
    let sealed = subject.seal();
    assert_eq!(sealed.len(), 1);

    let pending_zero = PendingBytes::untracked_with(BudgetScope::Waiting, Some(0), 0);
    subject
        .crawl()
        .state
        .configure_analysis_budget(pending_zero);

    let governor = Governor::unsampled();
    let share = governor.join(1);
    let held_places: Vec<_> =
        std::iter::from_fn(|| share.try_admit(WorkKind::BrowserPage)).collect();
    assert!(!held_places.is_empty());

    let resolved = goodfetch_engine::settings::resolve(
        &goodfetch_engine::settings::Layers::default(),
        goodfetch_protocol::catalog::Product::Foxhound,
        goodfetch_protocol::catalog::Product::Foxhound,
    )
    .unwrap();
    let labels = Declared::none(&resolved);
    let hooks = Hooks::of(
        Vec::new(),
        &resolved,
        labels.hook_timeouts(),
        &goodfetch_counted_work::CountedWork::default(),
    );
    let browser_drawing = Drawing {
        labels: &labels,
        settings: PoolSettings::of(&resolved),
        run_tier: RunTier::Forced(FetchTier::Browser),
        http_from: HttpFrom::Transport,
        wall_test: ForcedWallTest::Off,
        races: false,
        hooks: &hooks,
        reads_site_files: false,
        wall: (subject.env.start_time(), 0),
        places: &share,
    };
    let id1 = {
        let conn = subject.reader();
        conn.query_row("SELECT id FROM work_items ORDER BY id LIMIT 1", [], |row| {
            row.get::<_, String>(0)
        })
        .unwrap()
    };
    let reserved = subject
        .crawl()
        .state
        .reserve_analysis_leases(1, 1)
        .pop()
        .unwrap();
    let leased1 = {
        let crawl = subject.crawl.as_mut().unwrap();
        subject
            .runtime
            .block_on(crawl.state.leasable(vec![(id1, KEY.to_owned())]))
            .unwrap()
            .pop()
            .unwrap()
    };
    let planned1 = subject.crawl().state.plan(&browser_drawing, leased1);
    match subject
        .crawl()
        .state
        .draw(&browser_drawing, planned1, reserved)
    {
        Ok(_) => panic!("browser page places are full -> draw must return Err(undrawn)"),
        Err(waits) => subject.crawl().state.undrawn.push_back(*waits),
    }
    assert_eq!(subject.crawl().state.undrawn(), 1);
    // With 0 active server attempts (undrawn excluded!), budget == 0 still allows redraw.
    let needed = subject.crawl().state.needed_analysis_bodies(false);
    assert_eq!(
        subject
            .crawl()
            .state
            .check_analysis_admission(0, needed, true),
        AnalysisAdmission::Allowed
    );
    drop(held_places);
    let redraw_reserved = subject.crawl().state.reserve_analysis_leases(1, needed);
    assert_eq!(redraw_reserved.len(), 1);
    let redrawn = subject
        .crawl()
        .state
        .redraw(&browser_drawing, redraw_reserved);
    assert_eq!(redrawn.len(), 1);
    assert_eq!(subject.crawl().state.undrawn(), 0);
}

/// Regression proof for B5: a Run-level Saved-identity crawl with
/// `session.pool.max_size: 1`, `max_uses: 2`, and `reads_site_files: true`
/// never lets the `site_files` transport draw evict the active browser Session
/// (`session-1`) with `pool_full`; `session-1` is reused for 2 requests and
/// rotates cleanly to `session-2` on request 3 (`max_uses`).
///
/// Covers: `story:8-236`, `setting:session.source`, `setting:session.pool.max_size`
#[test]
fn run_saved_identity_max_size_one_with_site_files_reuses_session_without_pool_full_eviction() {
    use goodfetch_engine::governor::Governor;
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_fetch_tier::{HttpFrom, RunTier};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::settings::SettingsLayer;
    use goodfetch_session_pool::{Effect, PoolSettings};
    use serde_json::json;

    use crate::hooks::Hooks;
    use crate::labels::Declared;
    use crate::run_state::{AttemptSessions, Drawing};
    use crate::tier_choice::ForcedWallTest;

    let mut subject = Subject::new((Level::Batch, 64 * 1024), Bound::LOOSE, &[0, 1, 2]);
    let mut sealed_count = 0;
    loop {
        let batch = subject.seal();
        if batch.is_empty() {
            break;
        }
        sealed_count += batch.len();
    }
    assert_eq!(sealed_count, 3);

    let resolved = resolve(
        &Layers {
            run: Values::read(
                SettingsLayer::Run,
                json!({
                    "session": {
                        "source": { "kind": "saved_identity", "name": "alice" },
                        "pool": { "max_size": 1, "max_uses": 2 }
                    }
                })
                .as_object()
                .unwrap(),
                Product::Foxhound,
            )
            .unwrap(),
            ..Layers::default()
        },
        Product::Foxhound,
        Product::Foxhound,
    )
    .unwrap();
    let labels = Declared::none(&resolved);
    let hooks = Hooks::of(
        Vec::new(),
        &resolved,
        labels.hook_timeouts(),
        &goodfetch_counted_work::CountedWork::default(),
    );
    let governor = Governor::unsampled();
    let share = governor.join(1);
    let pool_settings = PoolSettings::of(&resolved);
    let drawing = Drawing {
        labels: &labels,
        settings: pool_settings,
        run_tier: RunTier::Forced(FetchTier::Browser),
        http_from: HttpFrom::Browser,
        wall_test: ForcedWallTest::Off,
        races: false,
        hooks: &hooks,
        reads_site_files: true,
        wall: (subject.env.start_time(), 0),
        places: &share,
    };

    let ids: Vec<String> = {
        let conn = subject.reader();
        let mut stmt = conn
            .prepare("SELECT id FROM work_items ORDER BY id")
            .unwrap();
        stmt.query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let mut drawn_ids = Vec::new();
    for id in ids {
        let reserved = subject
            .crawl()
            .state
            .reserve_analysis_leases(1, 1)
            .pop()
            .unwrap();
        let leased = {
            let crawl = subject.crawl.as_mut().unwrap();
            subject
                .runtime
                .block_on(crawl.state.leasable(vec![(id, KEY.to_owned())]))
                .unwrap()
                .pop()
                .unwrap()
        };
        let planned = subject.crawl().state.plan(&drawing, leased);
        let Ok(drawn) = subject.crawl().state.draw(&drawing, planned, reserved) else {
            panic!("draw succeeds");
        };
        assert!(
            drawn.site_files.is_none(),
            "site_files must not open a competing transport Session when PoolKey::Run max_size == 1"
        );
        drawn_ids.push(drawn.session.session.id.0.clone());
        let wall = subject.env.start_time();
        let (changes, _) = subject.crawl().state.settle_sessions(
            AttemptSessions {
                session: &drawn.session.session,
                escalated: None,
                transport: None,
                site_files: None,
                transport_answered: false,
            },
            &drawn.leased,
            Effect::Success,
            &pool_settings,
            wall,
        );
        subject
            .runtime
            .block_on(
                subject
                    .crawl
                    .as_ref()
                    .unwrap()
                    .writer
                    .write(move |conn| changes.write(conn)),
            )
            .unwrap();
    }

    assert_eq!(drawn_ids, vec!["session-1", "session-1", "session-2"]);
    let rows: Vec<(i64, Option<String>)> = {
        let conn = subject.reader();
        let mut stmt = conn
            .prepare("SELECT position, retired_because FROM pool_sessions WHERE pool = '' ORDER BY position")
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        rows,
        vec![(1, Some("max_uses".to_owned())), (2, None)],
        "expected session-1 retired only by max_uses (never pool_full): {rows:?}"
    );
    subject.close();
}

#[derive(Clone, Debug)]
enum AllBodiesStep {
    TryLease { bodies: u64, keep: bool },
    DownloadComplete(proptest::sample::Index, u64),
    EndAttempt(proptest::sample::Index),
    TryHedge,
    DropHedge(proptest::sample::Index),
}
