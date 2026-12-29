//! Shared internal Delegation and in-memory Permit coordinator for shared
//! Politeness backing stores (ADRs 0129, 0140 and 0142).
//!
//! Both built-in shared Politeness adapters — the synchronous SQLite file
//! adapter (`delegation`) and the asynchronous Valkey/Redis store adapter
//! (`store_backend`) — serve keys used by one engine from memory under a
//! Delegation so single-engine Runs pay zero backing-store Permit
//! transactions (`E6.transactions = 0`), and promote in-flight Permits back
//! to shared coordination when another engine recalls a Delegation.
//!
//! This coordinator owns the five local-delegation state structures privately
//! (`memory::Store`, `MemoryTables`, active Delegations, recalled Permit
//! handles, and contested shared keys) and enforces step ordering for the
//! seven local-delegation flows (`take`, `taken_delegated`,
//! `take_asked_delegations`, `give_back`, `record_ending`, `stop_waiting`,
//! `change`) plus recall and idle-release transitions through exhaustive
//! `#[must_use]` decision values. It performs no I/O and holds no locks so
//! synchronous and asynchronous adapters drive their narrow backing-store
//! primitives around its transitions.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, SystemTime};

use goodfetch_counted_work::{CountedWork, Row};

use super::{
    DELEGATIONS_PER_TRANSACTION, Ending, Holder, KeyState, Permit, SharedRule, Take, Taken, Turn,
    memory,
};

/// A key's Delegation this engine holds, pairing coordinator-owned active
/// Runs and rule state with adapter-specific metadata `M`.
struct ActiveDelegation<M> {
    /// This engine's Runs that took a Permit under the Delegation and have
    /// not yet stopped.
    runs: Vec<Holder>,
    /// The rule whose state lives in `MemoryTables` while delegated.
    rule: SharedRule,
    /// Adapter-specific per-Delegation metadata (the SQLite row's named
    /// `Holder` for the file adapter; server-clock renewal timestamps for
    /// the store adapter).
    meta: M,
}

/// Outcome of routing one [`Take`] through the coordinator.
#[must_use]
pub(super) enum TakeDecision {
    /// Served directly from an active, live Delegation in memory.
    Delegated { taken: Taken, wake: Option<Turn> },
    /// Eligible for group-commit Delegation acquisition (key is uncontested,
    /// rule and holder delegate, and new Delegation requests are allowed).
    AskDelegation,
    /// Route directly to the backing store (or degraded fallback).
    BackingStore,
}

/// Deduplicated, chunked Delegation acquisition plan produced from a batch of
/// pending takes.
#[must_use]
pub(super) struct DelegationBatch {
    chunks: Vec<Vec<usize>>,
}

impl DelegationBatch {
    /// Groups of indices into the caller's pending-take slice, each bounded
    /// by [`DELEGATIONS_PER_TRANSACTION`] and ordered by first appearance.
    pub(super) fn chunks(&self) -> &[Vec<usize>] {
        &self.chunks
    }
}

/// Outcome of attempting to acquire one key's Delegation in a chunk.
#[must_use]
pub(super) enum KeyAcquisition<M> {
    /// Delegation was granted with adapter metadata `M`.
    Granted(M),
    /// Another engine is using the key; mark it contested in `shared`.
    Contested,
    /// Acquisition was skipped or failed transiently; leave `shared`
    /// unchanged so the caller falls back for this attempt.
    Skipped,
}

/// Outcome of executing one Delegation acquisition chunk against the backing
/// store.
#[must_use]
pub(super) enum ChunkAcquisition<M> {
    /// Acquisition finished with per-key outcomes for the chunk.
    Completed(Vec<(usize, KeyAcquisition<M>)>),
    /// Atomic acquisition failed; forget any partial `MemoryTables` entries
    /// loaded for `loaded` without marking keys contested.
    RolledBack { loaded: Vec<usize> },
}

/// Outcome of re-dispatching a queued take after its group's Delegations have
/// been attempted.
#[must_use]
pub(super) enum AskedTakeDispatch {
    /// Key now holds a live Delegation; served in memory.
    Delegated { taken: Taken, wake: Option<Turn> },
    /// Key is not live-delegated; adapter routes to its backing-store path.
    BackingStore,
}

/// Outcome of giving back a [`Permit`] through the coordinator.
#[must_use]
pub(super) enum GiveBackDecision<P> {
    /// Non-delegated Permit, or a delegated Permit whose Delegation was
    /// previously recalled/expired (carrying its promoted backing-store
    /// handle `P` when promoted).
    BackingStore { promoted: Option<P> },
    /// Live delegated Permit settled in memory.
    Delegated {
        ready_at: Option<SystemTime>,
        wake: Option<Turn>,
        /// True when `ending != Ending::Done` (a site ask that must be
        /// written back immediately on `E6.origin_transactions`).
        needs_write_back: bool,
        /// True only when no local waiter was woken, `runs` is empty, and
        /// `in_flight` reached zero.
        idle: bool,
    },
}

/// Outcome of recording an [`Ending`] without returning a Permit.
#[must_use]
pub(super) enum RecordEndingDecision {
    /// Applied in memory against a live Delegation without decrementing
    /// `in_flight`.
    Delegated {
        ready_at: Option<SystemTime>,
        /// True when `ending != Ending::Done` (must write back immediately
        /// on `E6.origin_transactions`).
        needs_write_back: bool,
    },
    /// Key has no live Delegation; adapter runs its backing-store path.
    BackingStore,
}

/// Delegations affected when a Run stops waiting.
#[must_use]
pub(super) struct StopWaitingPlan {
    /// Delegated keys with no remaining active Runs and zero in-flight
    /// Permits, ready to write back and release.
    pub(super) idle: Vec<String>,
    /// Still-active delegated keys whose adapter metadata requires updating
    /// onto the first remaining live Run `Holder` (used for SQLite `REHOLD`).
    pub(super) rehold: Vec<(String, Holder)>,
}

impl StopWaitingPlan {
    pub(super) fn is_empty(&self) -> bool {
        self.idle.is_empty() && self.rehold.is_empty()
    }
}

/// Outcome of routing a [`KeyState`] change through the coordinator.
#[must_use]
pub(super) enum ChangeDecision<S: KeyState, T, F> {
    /// Applied in memory under a live Delegation; carries `(state, writes)`
    /// when `S::asked(&writes)` requires immediate backing-store write-back.
    Delegated {
        answer: T,
        asked: Option<(S, S::Writes)>,
    },
    /// Key is not under a live Delegation; returns the untouched `change`
    /// closure for the adapter's backing-store path.
    BackingStore(F),
}

/// Read-only view of a live Delegation taken before backing-store persistence
/// on recall or release, so a failed transaction leaves the Delegation intact.
#[must_use]
pub(super) struct RecallSnapshot<'a, M> {
    pub(super) meta: &'a M,
    pub(super) rule: &'a SharedRule,
    pub(super) tables: &'a memory::MemoryTables,
    pub(super) permits: Vec<i64>,
    pub(super) waiting: Vec<String>,
}

/// Post-persistence commit transition for a released or recalled Delegation.
#[must_use]
pub(super) enum ReleaseCommit<P> {
    /// Idle release: removes Delegation, forgets `MemoryTables` and
    /// `memory::Store`, records any promoted handles, and does not mark
    /// `shared`.
    Idle { promoted: Vec<(i64, P)> },
    /// Remote recall: records promoted handles, removes Delegation, forgets
    /// `MemoryTables`, calls `memory::Store::recall`, and marks `key` in
    /// `shared`.
    Recalled { promoted: Vec<(i64, P)> },
    /// Local TTL expiry: records promoted handles, removes Delegation,
    /// calls `memory::Store::recall`, does not mark `shared`, and forgets
    /// `MemoryTables` unless `retain_tables` is true (ADR 0053 degraded
    /// outage preserves local backoff, `Retry-After`, and halving).
    ExpiredLocally {
        promoted: Vec<(i64, P)>,
        retain_tables: bool,
    },
}

/// Concrete internal coordinator owning local Delegation state and flows for
/// shared Politeness backing-store adapters.
pub(super) struct DelegationCoordinator<M, P> {
    store: memory::Store,
    tables: memory::MemoryTables,
    delegations: BTreeMap<String, ActiveDelegation<M>>,
    recalled: HashMap<i64, P>,
    shared: HashSet<String>,
    work: CountedWork,
}

impl<M, P> DelegationCoordinator<M, P> {
    /// Creates a coordinator with `wake_grace` for its in-memory Permit store
    /// and `work` for counting granted Delegations (`E6.delegations`).
    pub(super) fn new(wake_grace: Duration, work: CountedWork) -> Self {
        Self {
            store: memory::Store::with_wake_grace(wake_grace),
            tables: memory::MemoryTables::default(),
            delegations: BTreeMap::new(),
            recalled: HashMap::new(),
            shared: HashSet::new(),
            work,
        }
    }

    /// Read-only access to the coordinator-owned contribution rule tables.
    pub(super) fn tables(&self) -> &memory::MemoryTables {
        &self.tables
    }

    /// Mutable access to the coordinator-owned contribution rule tables for
    /// backing-store state hydration.
    pub(super) fn tables_mut(&mut self) -> &mut memory::MemoryTables {
        &mut self.tables
    }

    /// Whether `key` is currently marked as contested across engines.
    pub(super) fn is_shared(&self, key: &str) -> bool {
        self.shared.contains(key)
    }

    /// Clears `key` from the contested set once the backing store reports
    /// this engine is alone on it.
    pub(super) fn mark_unshared(&mut self, key: &str) {
        self.shared.remove(key);
    }

    /// The rule of an active Delegation, when present.
    pub(super) fn delegation_rule(&self, key: &str) -> Option<&SharedRule> {
        self.delegations.get(key).map(|delegation| &delegation.rule)
    }

    /// Number of in-memory delegated Permits currently in flight under `key`.
    pub(super) fn in_flight(&self, key: &str) -> u64 {
        self.store.in_flight(key)
    }

    /// Whether `key` currently has an active Delegation entry (live or
    /// awaiting local expiry).
    pub(super) fn contains_delegation(&self, key: &str) -> bool {
        self.delegations.contains_key(key)
    }

    /// Keys of all active Delegations held by this coordinator.
    pub(super) fn delegated_keys(&self) -> Vec<String> {
        self.delegations.keys().cloned().collect()
    }

    /// Read-only view of each active Delegation's key and adapter metadata.
    pub(super) fn delegation_metas(&self) -> impl Iterator<Item = (&str, &M)> {
        self.delegations
            .iter()
            .map(|(key, delegation)| (key.as_str(), &delegation.meta))
    }

    /// Mutable access to an active Delegation's adapter metadata `M` (for
    /// example renewing server-clock expiry timestamps).
    pub(super) fn meta_mut(&mut self, key: &str) -> Option<&mut M> {
        self.delegations
            .get_mut(key)
            .map(|delegation| &mut delegation.meta)
    }

    /// Updates adapter metadata `M` for an active Delegation (for example
    /// after SQLite `REHOLD` commits).
    pub(super) fn update_meta(&mut self, key: &str, meta: M) {
        if let Some(delegation) = self.delegations.get_mut(key) {
            delegation.meta = meta;
        }
    }

    /// Whether `key` holds an active Delegation that satisfies `is_live`.
    pub(super) fn has_live_delegation(&self, key: &str, is_live: impl Fn(&M) -> bool) -> bool {
        self.delegations
            .get(key)
            .is_some_and(|delegation| is_live(&delegation.meta))
    }

    /// Routes a `take`: serves an already-live Engine Delegation in memory
    /// (even when the Run's own `politeness.delegation` is `false`), queues
    /// eligible uncontested keys when `allow_new_delegations` holds, or
    /// falls back to the backing store.
    pub(super) fn take(
        &mut self,
        take: &Take<'_>,
        is_live: impl Fn(&M) -> bool,
        allow_new_delegations: bool,
    ) -> TakeDecision {
        let delegates = take.rule.0.delegates();
        if delegates && self.has_live_delegation(&take.key, is_live) {
            let (taken, wake) = self.taken_delegated(take);
            TakeDecision::Delegated { taken, wake }
        } else if allow_new_delegations
            && delegates
            && take.holder.delegates
            && !self.shared.contains(&*take.key)
        {
            TakeDecision::AskDelegation
        } else {
            TakeDecision::BackingStore
        }
    }

    /// Serves `take` in memory under an active Delegation, registering the
    /// Run's `Holder` on the Delegation and marking granted Permits as
    /// delegated.
    fn taken_delegated(&mut self, take: &Take<'_>) -> (Taken, Option<Turn>) {
        let holder = &*take.holder;
        if let Some(delegation) = self.delegations.get_mut(&*take.key)
            && !delegation
                .runs
                .iter()
                .any(|run| run.run_id == holder.run_id)
        {
            delegation.runs.push(holder.clone());
        }
        let (mut taken, turn) = take.in_memory(&mut self.store, &mut self.tables);
        if let Taken::Granted(permit) = &mut taken {
            permit.delegated = true;
        }
        (taken, turn)
    }

    /// Deduplicates pending keys that do not already hold a live Delegation
    /// in first-seen order and partitions them into chunks of at most
    /// [`DELEGATIONS_PER_TRANSACTION`].
    pub(super) fn plan_delegation_chunks<A>(
        &self,
        asked: &[A],
        take_of: impl Fn(&A) -> &Take<'_>,
        is_live: impl Fn(&M) -> bool,
    ) -> DelegationBatch {
        let mut seen = HashSet::new();
        let unique: Vec<usize> = asked
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| {
                let key = &*take_of(item).key;
                (!self.has_live_delegation(key, &is_live) && seen.insert(key)).then_some(idx)
            })
            .collect();
        let chunks = unique
            .chunks(DELEGATIONS_PER_TRANSACTION)
            .map(<[usize]>::to_vec)
            .collect();
        DelegationBatch { chunks }
    }

    /// Records the backing-store acquisition outcome for one chunk: inserts
    /// granted Delegations and counts `E6.delegations`, marks contested keys
    /// in `shared`, or forgets partially loaded table entries on rollback.
    pub(super) fn commit_delegation_chunk<A>(
        &mut self,
        asked: &[A],
        take_of: impl Fn(&A) -> &Take<'_>,
        outcome: ChunkAcquisition<M>,
    ) {
        match outcome {
            ChunkAcquisition::Completed(results) => {
                for (idx, key_outcome) in results {
                    let take = take_of(&asked[idx]);
                    match key_outcome {
                        KeyAcquisition::Granted(meta) => {
                            self.work.count(Row::PolitenessDelegations);
                            self.delegations.insert(
                                take.key.clone().into_owned(),
                                ActiveDelegation {
                                    runs: Vec::new(),
                                    rule: take.rule.clone().into_owned(),
                                    meta,
                                },
                            );
                        }
                        KeyAcquisition::Contested => {
                            self.shared.insert(take.key.clone().into_owned());
                        }
                        KeyAcquisition::Skipped => {}
                    }
                }
            }
            ChunkAcquisition::RolledBack { loaded } => {
                for idx in loaded {
                    let take = take_of(&asked[idx]);
                    take.rule.0.forget(&mut self.tables, &take.key);
                }
            }
        }
    }

    /// Re-dispatches one queued take in arrival order after its group's
    /// Delegations have been attempted.
    pub(super) fn dispatch_asked_take(
        &mut self,
        take: &Take<'_>,
        is_live: impl Fn(&M) -> bool,
    ) -> AskedTakeDispatch {
        if self.has_live_delegation(&take.key, is_live) {
            let (taken, wake) = self.taken_delegated(take);
            AskedTakeDispatch::Delegated { taken, wake }
        } else {
            AskedTakeDispatch::BackingStore
        }
    }

    /// Resolves recalled Permit handles and settles live delegated Permits
    /// in memory, reporting whether immediate backing-store write-back or
    /// idle Delegation release is required.
    pub(super) fn give_back(
        &mut self,
        permit: &Permit,
        rule: &SharedRule,
        ending: Ending,
        now: SystemTime,
    ) -> GiveBackDecision<P> {
        let promoted = if permit.delegated {
            self.recalled.remove(&permit.id)
        } else {
            None
        };
        if !permit.delegated || promoted.is_some() {
            return GiveBackDecision::BackingStore { promoted };
        }
        let (ready_at, wake) =
            rule.0
                .given_back_in_memory(&mut self.store, &mut self.tables, permit, ending, now);
        let needs_write_back = ending != Ending::Done;
        let idle = wake.is_none()
            && self.delegations.get(&permit.key).is_some_and(|delegation| {
                delegation.runs.is_empty() && self.store.in_flight(&permit.key) == 0
            });
        GiveBackDecision::Delegated {
            ready_at,
            wake,
            needs_write_back,
            idle,
        }
    }

    /// Applies `ending` to a live Delegation in memory without decrementing
    /// `in_flight`, reporting whether immediate write-back is required;
    /// otherwise routes to the backing store.
    pub(super) fn record_ending(
        &mut self,
        key: &str,
        rule: &SharedRule,
        ending: Ending,
        now: SystemTime,
        is_live: impl Fn(&M) -> bool,
    ) -> RecordEndingDecision {
        if !self.has_live_delegation(key, is_live) {
            return RecordEndingDecision::BackingStore;
        }
        let ready_at =
            rule.0
                .recorded_ending_in_memory(&self.store, &mut self.tables, key, ending, now);
        RecordEndingDecision::Delegated {
            ready_at,
            needs_write_back: ending != Ending::Done,
        }
    }

    /// Withdraws `run_id` from the in-memory waiter queue, prunes it from
    /// every active Delegation's Run list, and computes idle keys to release
    /// plus active keys whose adapter metadata must be updated.
    pub(super) fn stop_waiting(
        &mut self,
        run_id: &str,
        needs_meta_update: impl Fn(&M, &[Holder]) -> bool,
    ) -> StopWaitingPlan {
        self.store.stop_waiting(run_id);
        let mut idle = Vec::new();
        let mut rehold = Vec::new();
        for (key, delegation) in &mut self.delegations {
            delegation.runs.retain(|run| run.run_id != run_id);
            if delegation.runs.is_empty() {
                if self.store.in_flight(key) == 0 {
                    idle.push(key.clone());
                }
            } else if needs_meta_update(&delegation.meta, &delegation.runs)
                && let Some(first) = delegation.runs.first()
            {
                rehold.push((key.clone(), first.clone()));
            }
        }
        StopWaitingPlan { idle, rehold }
    }

    /// Routes a [`KeyState`] change through coordinator-owned `MemoryTables`
    /// when `S::delegated_under(key)` matches a live Delegation, invoking
    /// `load` so the file adapter may combine shared SQLite state with
    /// delegated memory (`KeyState::load_delegated`).
    pub(super) fn change<S, T, E, L, F>(
        &mut self,
        key: &S::Key,
        reads: S::Reads,
        is_live: impl Fn(&M) -> bool,
        load: L,
        change: F,
    ) -> Result<ChangeDecision<S, T, F>, E>
    where
        S: KeyState,
        L: FnOnce(&memory::MemoryTables, &S::Key, S::Reads) -> Result<S, E>,
        F: FnOnce(&mut S) -> (T, S::Writes),
    {
        let live =
            S::delegated_under(key).is_some_and(|under| self.has_live_delegation(under, &is_live));
        if !live {
            return Ok(ChangeDecision::BackingStore(change));
        }
        let mut state = load(&self.tables, key, reads)?;
        let (answer, writes) = change(&mut state);
        state.save_to(&mut self.tables, key, &writes);
        let asked = S::asked(&writes).then_some((state, writes));
        Ok(ChangeDecision::Delegated { answer, asked })
    }

    /// Returns a read-only snapshot of an active Delegation's metadata,
    /// rule, tables, in-flight Permit IDs, and local waiters before
    /// backing-store persistence, leaving the Delegation intact if persistence
    /// fails.
    pub(super) fn recall_snapshot(&self, key: &str) -> Option<RecallSnapshot<'_, M>> {
        let delegation = self.delegations.get(key)?;
        let (permits, waiting) = self.store.recall_view(key);
        Some(RecallSnapshot {
            meta: &delegation.meta,
            rule: &delegation.rule,
            tables: &self.tables,
            permits,
            waiting,
        })
    }

    /// Commits a Delegation release or recall after backing-store persistence
    /// has succeeded.
    pub(super) fn finish_delegation_release(&mut self, key: &str, commit: ReleaseCommit<P>) {
        match commit {
            ReleaseCommit::Idle { promoted } => {
                let had_promoted = !promoted.is_empty();
                self.recalled.extend(promoted);
                if let Some(delegation) = self.delegations.remove(key) {
                    delegation.rule.0.forget(&mut self.tables, key);
                    if had_promoted {
                        self.store.recall(key);
                    } else {
                        self.store.forget(key);
                    }
                }
            }
            ReleaseCommit::Recalled { promoted } => {
                self.recalled.extend(promoted);
                if let Some(delegation) = self.delegations.remove(key) {
                    delegation.rule.0.forget(&mut self.tables, key);
                }
                self.store.recall(key);
                self.shared.insert(key.to_owned());
            }
            ReleaseCommit::ExpiredLocally {
                promoted,
                retain_tables,
            } => {
                self.recalled.extend(promoted);
                if let Some(delegation) = self.delegations.remove(key)
                    && !retain_tables
                {
                    delegation.rule.0.forget(&mut self.tables, key);
                }
                self.store.recall(key);
            }
        }
    }
}
