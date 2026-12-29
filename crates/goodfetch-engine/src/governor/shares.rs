//! Fair shares of the governor's targets (ADR 0040): each live Run joins
//! with its share, and takes admissions of each kind, given back when they
//! drop. Each kind is admitted on its own, up to its target. While other
//! Runs wait, capacity goes round-robin over the waiting Runs, never back
//! to the one that just gave it, so the first Run to grow never starves the
//! rest; within a Run, its gate in admission orders its domains (ADR 0004).
//! A Run holds at most its share of a kind's target, at least one.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use crate::sync::{AtomicBool, Mutex, MutexGuard, Ordering};

use goodfetch_protocol::governor::{GovernorLevel, PressureSource, WorkKind};
use tokio::sync::{Notify, watch};

use super::browsers::{Browsers, GovernedBrowser};
use super::ladder::Weight;

/// Every live Run's share of the governor's targets, and the browsers
/// their pools launched.
#[derive(Clone, Debug)]
pub(crate) struct Shares {
    state: Arc<Mutex<State>>,
    browsers: Browsers,
    /// The level of each sample, sent at every sample.
    level: Arc<watch::Sender<GovernorLevel>>,
    /// The level and pressure source of each sample, sent at every sample.
    pressure: Arc<watch::Sender<(GovernorLevel, Option<PressureSource>)>>,
}

#[derive(Debug)]
struct State {
    kinds: [Kind; 3],
    runs: BTreeMap<u64, Member>,
    next_run: u64,
}

/// One kind's admissions.
#[derive(Debug, Default)]
struct Kind {
    target: u32,
    /// Admissions held.
    in_use: u32,
    /// Admissions set aside for a waiting Run, which its next try takes.
    reserved: u32,
    /// The Runs that asked and were refused, by when they joined.
    waiting: BTreeSet<u64>,
    /// The Run last given an admission, after which the turn goes on.
    last: Option<u64>,
}

#[derive(Debug)]
struct Member {
    /// Its share, in percent of each kind's target.
    share: u64,
    in_use: [u32; 3],
    reserved: [u32; 3],
    /// How many of its `browser_page` admissions are held by Spare pages.
    spare_browser_pages: u32,
    /// How many `browser_page` places this Run owes for a lowered target.
    owed_for_target: u32,
    /// Waiting Runs this Run owes a `browser_page` place to, in turn order.
    owed_browser_pages: VecDeque<u64>,
    /// How many `browser_page` places this Run owed after the last
    /// recomputation, so `owed` wakes its holder only when that count rises.
    notified_owed: u32,
    /// Woken when an admission of each kind is set aside for it.
    turns: [Arc<Notify>; 3],
    /// Woken when what this Run owes rises.
    owed: Arc<Notify>,
    /// True while a critical filesystem defers stopping this Run because a
    /// person holds one of its pages in the Live view: the Run admits nothing
    /// new until space returns or it stops on release (ADR 0122).
    admissions_blocked: bool,
}

impl Member {
    /// The most of `kind` it may hold under `target`: its share, at least
    /// one.
    fn cap(&self, target: u32) -> u32 {
        let share = u64::from(target) * self.share.min(100) / 100;
        u32::try_from(share).unwrap_or(u32::MAX).max(1)
    }

    fn below_cap(&self, index: usize, target: u32) -> bool {
        !self.admissions_blocked && self.in_use[index] + self.reserved[index] < self.cap(target)
    }

    fn owed_browser_pages(&self) -> u32 {
        self.owed_for_target
            .saturating_add(u32::try_from(self.owed_browser_pages.len()).unwrap_or(u32::MAX))
    }
}

/// A Run's share: what its driver takes admissions through. Dropping it
/// gives back every admission set aside for it.
#[derive(Debug)]
pub struct RunShare {
    shares: Shares,
    run: u64,
}

/// One admission of a kind, given back when it drops.
#[derive(Debug)]
pub struct Permit {
    shares: Shares,
    run: u64,
    kind: WorkKind,
    /// Whether a Spare page holds this admission (only `BrowserPage`),
    /// changed only under `shares`'s state lock so it stays in step with
    /// `Member::spare_browser_pages`.
    spare: AtomicBool,
}

const BROWSER_PAGE: usize = 1;

fn index(kind: WorkKind) -> usize {
    match kind {
        WorkKind::Http => 0,
        WorkKind::BrowserPage => BROWSER_PAGE,
        WorkKind::ModelCall => 2,
    }
}

/// Whether a Run holding `holder_in_use` browser-page places may owe one to
/// a waiting Run holding `waiter_in_use` (ADR 0143).
fn may_owe(holder_in_use: u32, waiter_in_use: u32) -> bool {
    if waiter_in_use == 0 {
        holder_in_use >= 1
    } else {
        holder_in_use.saturating_sub(waiter_in_use) >= 2
    }
}

/// Orders Runs in turn starting at `after`, wrapping around to earlier IDs.
fn turn_key(run: u64, after: u64) -> (bool, u64) {
    (run < after, run)
}

impl Shares {
    /// Shares of `targets`, in [`WorkKind::ALL`]'s order, with no Run yet.
    pub(crate) fn new(targets: [u32; 3]) -> Self {
        let kinds = targets.map(|target| Kind {
            target,
            ..Kind::default()
        });
        Self {
            state: Arc::new(Mutex::new(State {
                kinds,
                runs: BTreeMap::new(),
                next_run: 0,
            })),
            browsers: Browsers::default(),
            level: Arc::new(watch::Sender::new(GovernorLevel::Normal)),
            pressure: Arc::new(watch::Sender::new((GovernorLevel::Normal, None))),
        }
    }

    /// As [`Self::new`], binding the governor's shares and browser table to
    /// `owner` (ADR 0148).
    pub(crate) fn owned(targets: [u32; 3], owner: crate::sync::StateOwner) -> Self {
        let kinds = targets.map(|target| Kind {
            target,
            ..Kind::default()
        });
        Self {
            state: Arc::new(Mutex::owned(
                State {
                    kinds,
                    runs: BTreeMap::new(),
                    next_run: 0,
                },
                owner.clone(),
            )),
            browsers: Browsers::owned(owner),
            level: Arc::new(watch::Sender::new(GovernorLevel::Normal)),
            pressure: Arc::new(watch::Sender::new((GovernorLevel::Normal, None))),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock()
    }

    /// A Run joins with `share`, in percent of each kind's target.
    pub(crate) fn join(&self, share: u64) -> RunShare {
        let mut state = self.state();
        let run = state.next_run;
        state.next_run += 1;
        state.runs.insert(
            run,
            Member {
                share,
                in_use: [0; 3],
                reserved: [0; 3],
                spare_browser_pages: 0,
                owed_for_target: 0,
                owed_browser_pages: VecDeque::new(),
                notified_owed: 0,
                turns: [(); 3].map(|()| Arc::new(Notify::new())),
                owed: Arc::new(Notify::new()),
                admissions_blocked: false,
            },
        );
        RunShare {
            shares: self.clone(),
            run,
        }
    }

    /// Sets each kind's target, and gives the room it made to the Runs
    /// that wait.
    pub(crate) fn set_targets(&self, targets: [u32; 3]) {
        let mut state = self.state();
        for (index, target) in targets.into_iter().enumerate() {
            state.kinds[index].target = target;
            state.distribute(index);
        }
        state.recompute_owed();
    }

    /// Each kind's admissions held now.
    pub(crate) fn in_use(&self) -> [u32; 3] {
        self.state().kinds.each_ref().map(|kind| kind.in_use)
    }

    /// Sheds browsers when memory pressure is critical, returning their PIDs.
    pub(crate) fn shed_browsers_at_critical(&self) -> Vec<u32> {
        self.browsers.shed_at_critical()
    }

    /// Begins a browser footprint sample, returning its sample number and the
    /// tracked browser `(id, pid)` pairs for the sampler's next footprint read.
    pub(crate) fn begin_browser_sample(&self) -> (u64, Vec<(u64, u32)>) {
        self.browsers.begin_sample()
    }

    /// Records the latest measured browser memory footprints for `sample`.
    pub(crate) fn measured_browsers(&self, sample: u64, footprints: &[(u64, u64)]) {
        self.browsers.measured(sample, footprints);
    }

    /// Registers a browser process for `run`.
    fn join_browser(&self, run: u64, process: u32) -> GovernedBrowser {
        self.browsers.join(run, process)
    }

    /// The last-resort weight of `run`'s browsers.
    fn browser_weight(&self, run: u64) -> Weight {
        self.browsers.weight(run)
    }

    /// Subscribes to the monotonic counter incremented whenever any browser
    /// leaves `PageHold::Person` (ADRs 0040, 0122).
    pub(crate) fn subscribe_person_holds(&self) -> watch::Receiver<u64> {
        self.browsers.subscribe_person_holds()
    }

    /// A sample found the governor at `level` from `source`.
    pub(crate) fn sampled(&self, level: GovernorLevel, source: Option<PressureSource>) {
        self.level.send_replace(level);
        self.pressure.send_replace((level, source));
    }
}

impl State {
    /// Sets room of kind `index` aside for the waiting Runs, in turn after
    /// the one last given an admission, waking each.
    fn distribute(&mut self, index: usize) {
        loop {
            let kind = &self.kinds[index];
            if kind.in_use + kind.reserved >= kind.target {
                return;
            }
            let eligible = |run: &u64| {
                self.runs
                    .get(run)
                    .is_some_and(|member| member.below_cap(index, kind.target))
            };
            let after = kind.last.map_or(0, |last| last + 1);
            let Some(next) = kind
                .waiting
                .range(after..)
                .find(|run| eligible(run))
                .or_else(|| kind.waiting.range(..after).find(|run| eligible(run)))
                .copied()
            else {
                return;
            };
            self.reserve(index, next);
        }
    }

    /// Sets one admission of kind `index` aside for `run`, waking it.
    fn reserve(&mut self, index: usize, run: u64) {
        let Some(member) = self.runs.get_mut(&run) else {
            return;
        };
        let kind = &mut self.kinds[index];
        kind.waiting.remove(&run);
        kind.reserved += 1;
        kind.last = Some(run);
        member.reserved[index] += 1;
        member.turns[index].notify_one();
    }

    /// An admission of kind `index` for `run`, when its turn allows.
    fn admit(&mut self, run: u64, index: usize) -> bool {
        let Some(member) = self.runs.get_mut(&run) else {
            return false;
        };
        if member.admissions_blocked {
            let released = member.reserved[index];
            member.reserved[index] = 0;
            let kind = &mut self.kinds[index];
            kind.reserved -= released;
            kind.waiting.insert(run);
            if released > 0 {
                self.distribute(index);
            }
            return false;
        }
        let kind = &mut self.kinds[index];
        if member.reserved[index] > 0 {
            member.reserved[index] -= 1;
            member.in_use[index] += 1;
            kind.reserved -= 1;
            kind.in_use += 1;
            if index == BROWSER_PAGE {
                self.recompute_owed();
            }
            return true;
        }
        let room = kind.in_use + kind.reserved < kind.target;
        let below_cap = member.below_cap(index, kind.target);
        let others_wait = kind.waiting.iter().any(|waiting| {
            *waiting != run
                && self
                    .runs
                    .get(waiting)
                    .is_some_and(|other| other.below_cap(index, kind.target))
        });
        if room && below_cap && !others_wait {
            let member = self
                .runs
                .get_mut(&run)
                .expect("invariant: the Run was found above");
            member.in_use[index] += 1;
            kind.in_use += 1;
            kind.waiting.remove(&run);
            kind.last = Some(run);
            if index == BROWSER_PAGE {
                self.recompute_owed();
            }
            return true;
        }
        kind.waiting.insert(run);
        if index == BROWSER_PAGE {
            self.recompute_owed();
        }
        false
    }

    /// Records an accounting-only admission of kind `index` for `run` for an
    /// already-open resource (such as a browser popup target) without blocking
    /// on target or share limits. Always increments `in_use` so subsequent
    /// [`Self::admit`] calls observe governor pressure and dropping the permit
    /// decrements cleanly.
    fn admit_existing(&mut self, run: u64, index: usize) {
        self.kinds[index].in_use += 1;
        if let Some(member) = self.runs.get_mut(&run) {
            member.in_use[index] += 1;
        }
        if index == BROWSER_PAGE {
            self.recompute_owed();
        }
    }

    /// `run` gave an admission of kind `index` back.
    fn give_back(&mut self, run: u64, index: usize, spare: bool) {
        self.kinds[index].in_use -= 1;
        let owed_to = self.runs.get_mut(&run).and_then(|member| {
            member.in_use[index] -= 1;
            if index == BROWSER_PAGE {
                if spare {
                    member.spare_browser_pages = member.spare_browser_pages.saturating_sub(1);
                }
                member.owed_browser_pages.pop_front()
            } else {
                None
            }
        });
        if let Some(recipient) = owed_to {
            let kind = &self.kinds[BROWSER_PAGE];
            if kind.in_use + kind.reserved < kind.target
                && kind.waiting.contains(&recipient)
                && self
                    .runs
                    .get(&recipient)
                    .is_some_and(|member| member.below_cap(BROWSER_PAGE, kind.target))
            {
                self.reserve(BROWSER_PAGE, recipient);
            }
        }
        self.distribute(index);
        if index == BROWSER_PAGE {
            self.recompute_owed();
        }
    }

    /// `run` marked one of its `browser_page` admissions as held (or no longer
    /// held) by a Spare page.
    fn set_spare(&mut self, run: u64, spare: bool) {
        let Some(member) = self.runs.get_mut(&run) else {
            return;
        };
        if spare {
            member.spare_browser_pages += 1;
        } else {
            member.spare_browser_pages = member.spare_browser_pages.saturating_sub(1);
        }
        self.recompute_owed();
    }

    /// `run` has nothing of kind `index` to admit: it waits no more, and
    /// what was set aside for it goes to the Runs that wait.
    fn pass(&mut self, run: u64, index: usize) {
        let kind = &mut self.kinds[index];
        kind.waiting.remove(&run);
        if let Some(member) = self.runs.get_mut(&run) {
            kind.reserved -= member.reserved[index];
            member.reserved[index] = 0;
        }
        self.distribute(index);
        if index == BROWSER_PAGE {
            self.recompute_owed();
        }
    }

    /// Blocks or unblocks new admissions for `run` (ADR 0122: while a
    /// critical filesystem defers stopping a Run whose page a person holds in
    /// the Live view, the Run admits nothing new).
    fn set_admissions_blocked(&mut self, run: u64, blocked: bool) {
        let Some(member) = self.runs.get_mut(&run) else {
            return;
        };
        if member.admissions_blocked == blocked {
            return;
        }
        member.admissions_blocked = blocked;
        if blocked {
            let reserved = member.reserved;
            member.reserved = [0; 3];
            for (index, count) in reserved.into_iter().enumerate() {
                if count > 0 {
                    self.kinds[index].reserved -= count;
                    self.distribute(index);
                }
            }
        } else {
            for index in 0..self.kinds.len() {
                self.distribute(index);
            }
        }
        self.recompute_owed();
    }

    /// `run` left: what was set aside for it goes to the others; each
    /// admission it still holds is given back as it drops.
    fn leave(&mut self, run: u64) {
        let Some(member) = self.runs.remove(&run) else {
            return;
        };
        for index in 0..self.kinds.len() {
            let kind = &mut self.kinds[index];
            kind.reserved -= member.reserved[index];
            kind.waiting.remove(&run);
            self.distribute(index);
        }
        self.recompute_owed();
    }

    /// Picks the Run that owes the next `browser_page` place among those for
    /// which `eligible(run, remaining_in_use)` holds: a Run with a remaining
    /// Spare page first, then the one holding the most remaining places, with
    /// ties broken by turn starting at `after`.
    fn pick_debtor(&self, after: u64, eligible: impl Fn(u64, u32) -> bool) -> Option<u64> {
        self.runs
            .iter()
            .filter_map(|(&run, member)| {
                let owed = member.owed_browser_pages();
                let remaining_in_use = member.in_use[BROWSER_PAGE].saturating_sub(owed);
                if !eligible(run, remaining_in_use) {
                    return None;
                }
                let has_spare = member.spare_browser_pages.saturating_sub(owed) > 0;
                Some((
                    (has_spare, remaining_in_use, Reverse(turn_key(run, after))),
                    run,
                ))
            })
            .max_by_key(|&(rank, _)| rank)
            .map(|(_, run)| run)
    }

    /// Recomputes how many `browser_page` places each Run owes for a lowered
    /// target and to the Runs that wait (ADR 0143). Any excess above the
    /// target is owed first, then waiting Runs are served in turn order; in
    /// both, a Run with a remaining Spare page owes first, then the one
    /// holding the most remaining places, with ties broken by turn.
    fn recompute_owed(&mut self) {
        for member in self.runs.values_mut() {
            member.owed_for_target = 0;
            member.owed_browser_pages.clear();
        }
        let target = self.kinds[BROWSER_PAGE].target;
        let excess = self.kinds[BROWSER_PAGE].in_use.saturating_sub(target);
        let after = self.kinds[BROWSER_PAGE].last.map_or(0, |last| last + 1);
        for _ in 0..excess {
            let Some(debtor) = self.pick_debtor(after, |_, remaining_in_use| remaining_in_use > 0)
            else {
                break;
            };
            if let Some(member) = self.runs.get_mut(&debtor) {
                member.owed_for_target += 1;
            }
        }
        if !self.kinds[BROWSER_PAGE].waiting.is_empty() {
            for &waiter in self.kinds[BROWSER_PAGE]
                .waiting
                .range(after..)
                .chain(self.kinds[BROWSER_PAGE].waiting.range(..after))
            {
                let Some(waiter_in_use) = self.runs.get(&waiter).and_then(|member| {
                    let eligible = member.reserved[BROWSER_PAGE] == 0
                        && member.below_cap(BROWSER_PAGE, target)
                        && member.spare_browser_pages == 0;
                    eligible.then_some(member.in_use[BROWSER_PAGE])
                }) else {
                    continue;
                };
                let debtor = self.pick_debtor(after, |run, remaining_in_use| {
                    run != waiter && may_owe(remaining_in_use, waiter_in_use)
                });
                if let Some(debtor) = debtor
                    && let Some(member) = self.runs.get_mut(&debtor)
                {
                    member.owed_browser_pages.push_back(waiter);
                }
            }
        }
        for member in self.runs.values_mut() {
            let owed = member.owed_browser_pages();
            if owed > member.notified_owed {
                member.owed.notify_one();
            }
            member.notified_owed = owed;
        }
    }
}

/// How many `browser_page` places a Run owes, split by cause (ADR 0143).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OwedBrowserPages {
    /// Places owed because the governor lowered its `browser_page` target.
    pub for_lowered_target: u32,
    /// Places owed to other waiting Runs.
    pub to_waiting_runs: u32,
}

impl OwedBrowserPages {
    /// Total `browser_page` places owed across both causes.
    #[must_use]
    pub const fn total(self) -> u32 {
        self.for_lowered_target.saturating_add(self.to_waiting_runs)
    }
}

impl RunShare {
    /// An admission of `kind` now, when the Run's turn and share allow;
    /// otherwise none, and [`RunShare::turn`] answers once it may try
    /// again.
    pub fn try_admit(&self, kind: WorkKind) -> Option<Permit> {
        self.shares
            .state()
            .admit(self.run, index(kind))
            .then(|| Permit {
                shares: self.shares.clone(),
                run: self.run,
                kind,
                spare: AtomicBool::new(false),
            })
    }

    /// Non-blocking accounting-only admission of `kind` for an already-open
    /// target (such as a browser popup opened via `window.open()`): increments
    /// `in_use` so subsequent `try_admit`/`admit` calls obey governor pressure
    /// without deadlocking popup adoption when `target` is clamped to `1`.
    #[must_use]
    pub fn admit_existing(&self, kind: WorkKind) -> Permit {
        self.shares.state().admit_existing(self.run, index(kind));
        Permit {
            shares: self.shares.clone(),
            run: self.run,
            kind,
            spare: AtomicBool::new(false),
        }
    }

    /// Blocks or unblocks new admissions of every kind for this Run (ADR 0122).
    pub(crate) fn set_admissions_blocked(&self, blocked: bool) {
        self.shares
            .state()
            .set_admissions_blocked(self.run, blocked);
    }

    /// The Run has nothing of `kind` to admit now: it waits for no turn,
    /// and what was set aside for it goes to the Runs that wait, so an
    /// admission it would not use never holds them back. Its next try asks
    /// again.
    pub fn pass(&self, kind: WorkKind) {
        self.shares.state().pass(self.run, index(kind));
    }

    /// Current engine-wide `(in_use, target)` counts for `kind`.
    #[must_use]
    pub fn usage(&self, kind: WorkKind) -> (u32, u32) {
        let state = self.shares.state();
        let entry = &state.kinds[index(kind)];
        (entry.in_use, entry.target)
    }

    /// Whether the Run waits for its turn for `kind`: a try found none, and
    /// none was set aside for it since.
    pub fn waits(&self, kind: WorkKind) -> bool {
        let state = self.shares.state();
        let index = index(kind);
        state.kinds[index].waiting.contains(&self.run)
            && state
                .runs
                .get(&self.run)
                .is_some_and(|member| member.reserved[index] == 0)
    }

    /// How many `browser_page` places the Run owes now (ADR 0143).
    pub fn owes(&self) -> u32 {
        self.shares
            .state()
            .runs
            .get(&self.run)
            .map_or(0, Member::owed_browser_pages)
    }

    /// How many `browser_page` places the Run owes, split by cause (ADR 0143).
    pub fn owes_detail(&self) -> OwedBrowserPages {
        self.shares
            .state()
            .runs
            .get(&self.run)
            .map_or_else(OwedBrowserPages::default, |member| OwedBrowserPages {
                for_lowered_target: member.owed_for_target,
                to_waiting_runs: u32::try_from(member.owed_browser_pages.len()).unwrap_or(u32::MAX),
            })
    }

    /// Answers once the number of `browser_page` places the Run owes rises,
    /// whether for a waiting Run or a lowered target (ADR 0143).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses nothing: a wake recorded meanwhile stays for
    /// the next call, and [`RunShare::owes`] still answers the current count.
    pub async fn owes_more(&self) {
        let notify = {
            let state = self.shares.state();
            match state.runs.get(&self.run) {
                Some(member) => Arc::clone(&member.owed),
                None => return,
            }
        };
        notify.notified().await;
    }

    /// Answers once an admission of `kind` was set aside for the Run, after
    /// a [`RunShare::try_admit`] that found none.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses nothing: the admission stays set aside for
    /// the Run's next try.
    pub async fn turn(&self, kind: WorkKind) {
        let notify = {
            let state = self.shares.state();
            match state.runs.get(&self.run) {
                Some(member) => Arc::clone(&member.turns[index(kind)]),
                None => return,
            }
        };
        notify.notified().await;
    }

    /// An admission of `kind`, once the Run's turn comes.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses nothing: an admission set aside meanwhile
    /// stays for the Run's next try.
    pub async fn admit(&self, kind: WorkKind) -> Permit {
        loop {
            if let Some(permit) = self.try_admit(kind) {
                return permit;
            }
            self.turn(kind).await;
        }
    }
}

impl RunShare {
    /// The browser running as `process`, which the Run's pool launched,
    /// joins the governor, which counts it in the Run's weight and sheds it
    /// at critical (ADR 0040).
    pub fn browser(&self, process: u32) -> GovernedBrowser {
        self.shares.join_browser(self.run, process)
    }

    /// How many browser footprint samples the governor has begun: a sample
    /// numbered up to it began reading process memory no later than work done
    /// after this answer; zero when the governor never samples.
    pub fn browser_samples_begun(&self) -> u64 {
        self.shares.browsers.samples_begun()
    }

    /// The level the governor found at each sample, which changes at every
    /// sample, even to the same level: at critical the Run's pages past
    /// their cap end (ADR 0040).
    pub fn samples(&self) -> watch::Receiver<GovernorLevel> {
        self.shares.level.subscribe()
    }

    /// The level and pressure source the governor found at each sample,
    /// changing at every sample: distinguishes memory pressure from busy
    /// CPU or Tokio workers (ADR 0143).
    pub fn sample_pressure(&self) -> watch::Receiver<(GovernorLevel, Option<PressureSource>)> {
        self.shares.pressure.subscribe()
    }

    /// What the last resort weighs of the Run: its browsers' memory at the
    /// governor's last sample, and whether a person holds one of its pages.
    pub fn weight(&self) -> Weight {
        self.shares.browser_weight(self.run)
    }

    /// Subscribes to changes in whether any governed browser holds a
    /// `PageHold::Person` page, so safe-point stops can wait for handback
    /// without polling (ADRs 0040 and 0122).
    pub fn person_hold_changes(&self) -> watch::Receiver<u64> {
        self.shares.browsers.subscribe_person_holds()
    }
}

impl Drop for RunShare {
    fn drop(&mut self) {
        if let Some(mut state) = self.shares.state.lock_on_drop() {
            state.leave(self.run);
        }
    }
}

impl Permit {
    /// Its kind.
    pub fn kind(&self) -> WorkKind {
        self.kind
    }

    /// Tells the governor when a Spare page starts or stops holding this
    /// `browser_page` admission (ADR 0143). Other kinds hold nothing idle,
    /// so this is a no-op for them.
    pub fn set_spare(&self, spare: bool) {
        if self.kind != WorkKind::BrowserPage {
            return;
        }
        let mut state = self.shares.state();
        if self.spare.swap(spare, Ordering::Relaxed) == spare {
            return;
        }
        state.set_spare(self.run, spare);
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(mut state) = self.shares.state.lock_on_drop() {
            let spare = self.spare.load(Ordering::Relaxed);
            state.give_back(self.run, index(self.kind), spare);
        }
    }
}

#[cfg(test)]
mod tests;
