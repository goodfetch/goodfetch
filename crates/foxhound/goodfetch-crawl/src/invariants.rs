//! A crawl's invariants (#1896): the Frontier's, its Scope, Bounds and
//! sitemap rules, with the Payload rules and which Labels keep a URL's
//! fragment, built once as the Run starts or resumes and handed to every
//! admission, a seed added to the running crawl, a handler's enqueue, a
//! links batch, a redirect hop and a sitemap's read, so none reads them
//! from the run file again.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::RunState;
use goodfetch_engine::settings::Resolved;
use goodfetch_frontier::payload::PayloadRules;
use goodfetch_frontier::{Bounds, Scope};
use goodfetch_protocol::foxhound::continuous::{
    CONTINUOUS_DEFAULT_MERGED_KEPT, CRAWL_CONTINUOUS, CRAWL_CONTINUOUS_FORGET_AFTER,
    CRAWL_CONTINUOUS_MERGED_KEPT,
};
use goodfetch_protocol::foxhound::crawl::LabelDeclaration;
use rusqlite::Connection;

use crate::labels::{Fragments, TrapLinksAvoidance};
use crate::partition::PartitionRouter;
use crate::sync::{AtomicBool, AtomicU64, Mutex, Ordering};

#[cfg(test)]
pub(crate) mod fixture;

/// Post-ack tally decrements produced when a drained domain's rows are deleted
/// from the source Partition's run file (#4475).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DrainedTallyDelta {
    /// Number of pending `work_items` rows deleted for the drained domain.
    pub(crate) deleted_pending: i64,
    /// Per-`(kind, name)` decrements applied to `request_counts`.
    pub(crate) outcome_decrements: Vec<(String, String, i64)>,
}

impl DrainedTallyDelta {
    pub(crate) fn is_empty(&self) -> bool {
        self.deleted_pending == 0 && self.outcome_decrements.is_empty()
    }
}

#[derive(Debug, Default)]
struct DrainingState {
    draining_out: BTreeSet<String>,
    held_incoming: BTreeSet<String>,
    pending_tally_deltas: Vec<DrainedTallyDelta>,
}

/// Shared live fence sets and lock-free counters between [`Invariants`]
/// (read-only observers) and [`ActorFences`] (single-owner delivery actor
/// mutator, #5204).
#[derive(Debug, Default)]
struct FenceStore {
    draining_out_count: AtomicU64,
    held_incoming_count: AtomicU64,
    tally_delta_count: AtomicU64,
    draining: Mutex<DrainingState>,
}

/// Exclusive fence-mutation capability owned by a crawl's delivery actor
/// (`RunState`, #5204). Non-`Clone` and claimable at most once per
/// [`Invariants`] instance so callers outside the delivery actor cannot split
/// `Invariants` fence state from SQLite and `Admission`.
#[derive(Debug)]
pub(crate) struct ActorFences {
    store: Arc<FenceStore>,
}

impl ActorFences {
    /// Marks `domains` as held incoming until activation or unfencing (#4502).
    pub(crate) fn mark_held_incoming(&self, domains: &[String]) {
        self.store.mark_held_incoming(domains);
    }

    /// Clears `domains` from the held-incoming fence once activated (#4502).
    pub(crate) fn clear_held_incoming(&self, domains: &[String]) {
        self.store.clear_held_incoming(domains);
    }

    /// Marks `domains` as draining out to another Partition while awaiting
    /// durable receiver acknowledgement (#4475).
    pub(crate) fn mark_draining_out(&self, domains: &[String]) {
        self.store.mark_draining_out(domains);
    }

    /// Clears `domains` from the draining-out fence without applying any tally
    /// deletion delta when a live handoff rolls back on a surviving source
    /// (#4475).
    pub(crate) fn clear_draining_out(&self, domains: &[String]) {
        self.store.clear_draining_out(domains);
    }

    /// Clears `domain_key` from the draining-out fence and queues `delta` for
    /// the delivery loop's in-memory tally once its source rows have been
    /// deleted post-ack (#4475).
    pub(crate) fn commit_draining_out(&self, domain_key: &str, delta: DrainedTallyDelta) {
        self.store.commit_draining_out(domain_key, delta);
    }

    /// Drains any pending post-ack tally deltas (lock-free fast path when empty).
    pub(crate) fn take_drained_tally_deltas(&self) -> Vec<DrainedTallyDelta> {
        self.store.take_drained_tally_deltas()
    }
}

impl FenceStore {
    fn mark_held_incoming(&self, domains: &[String]) {
        if domains.is_empty() {
            return;
        }
        let mut state = self.draining.lock();
        for domain in domains {
            state.held_incoming.insert(domain.clone());
        }
        self.held_incoming_count.store(
            u64::try_from(state.held_incoming.len()).unwrap_or(u64::MAX),
            Ordering::Release,
        );
    }

    fn clear_held_incoming(&self, domains: &[String]) {
        if domains.is_empty() || self.held_incoming_count.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut state = self.draining.lock();
        for domain in domains {
            state.held_incoming.remove(domain);
        }
        self.held_incoming_count.store(
            u64::try_from(state.held_incoming.len()).unwrap_or(u64::MAX),
            Ordering::Release,
        );
    }

    fn mark_draining_out(&self, domains: &[String]) {
        if domains.is_empty() {
            return;
        }
        let mut state = self.draining.lock();
        for domain in domains {
            state.draining_out.insert(domain.clone());
        }
        self.draining_out_count.store(
            u64::try_from(state.draining_out.len()).unwrap_or(u64::MAX),
            Ordering::Release,
        );
    }

    fn clear_draining_out(&self, domains: &[String]) {
        if domains.is_empty() || self.draining_out_count.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut state = self.draining.lock();
        for domain in domains {
            state.draining_out.remove(domain);
        }
        self.draining_out_count.store(
            u64::try_from(state.draining_out.len()).unwrap_or(u64::MAX),
            Ordering::Release,
        );
    }

    fn commit_draining_out(&self, domain_key: &str, delta: DrainedTallyDelta) {
        let mut state = self.draining.lock();
        state.draining_out.remove(domain_key);
        if !delta.is_empty() {
            state.pending_tally_deltas.push(delta);
        }
        self.draining_out_count.store(
            u64::try_from(state.draining_out.len()).unwrap_or(u64::MAX),
            Ordering::Release,
        );
        self.tally_delta_count.store(
            u64::try_from(state.pending_tally_deltas.len()).unwrap_or(u64::MAX),
            Ordering::Release,
        );
    }

    fn take_drained_tally_deltas(&self) -> Vec<DrainedTallyDelta> {
        if self.tally_delta_count.load(Ordering::Acquire) == 0 {
            return Vec::new();
        }
        let mut state = self.draining.lock();
        let deltas = std::mem::take(&mut state.pending_tally_deltas);
        self.tally_delta_count.store(0, Ordering::Release);
        deltas
    }
}

/// What every admission of a crawl reads, built once.
#[derive(Clone, Debug)]
pub(crate) struct Invariants {
    frontier: Arc<goodfetch_frontier::Invariants>,
    payloads: Arc<PayloadRules>,
    fragments: Arc<Fragments>,
    partition_router: Option<Arc<dyn PartitionRouter>>,
    avoid_trap_links: Arc<TrapLinksAvoidance>,
    fences: Arc<FenceStore>,
    actor_fences_claimed: Arc<AtomicBool>,
}

impl Invariants {
    /// The invariants of the Frontier's `frontier`, the Payload rules
    /// `payloads` and the Labels' `fragments`, with trap-link avoidance on.
    pub(crate) fn new(
        frontier: goodfetch_frontier::Invariants,
        payloads: PayloadRules,
        fragments: Fragments,
    ) -> Self {
        Self {
            frontier: Arc::new(frontier),
            payloads: Arc::new(payloads),
            fragments: Arc::new(fragments),
            partition_router: None,
            avoid_trap_links: Arc::new(TrapLinksAvoidance::default()),
            fences: Arc::new(FenceStore::default()),
            actor_fences_claimed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Claims the single-owner [`ActorFences`] mutator for this crawl's
    /// delivery actor (`RunState`, #5204). Returns `None` if already claimed.
    pub(crate) fn claim_actor_fences(&self) -> Option<ActorFences> {
        self.actor_fences_claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| ActorFences {
                store: Arc::clone(&self.fences),
            })
    }

    /// Lock-free fast-path check for whether any incoming handed-off domain is
    /// currently held fenced awaiting activation (zero lock cost on B1 crawls).
    pub(crate) fn has_held_incoming(&self) -> bool {
        self.fences.held_incoming_count.load(Ordering::Acquire) > 0
    }

    /// Whether `domain_key` is currently held incoming awaiting activation.
    pub(crate) fn is_held_incoming(&self, domain_key: &str) -> bool {
        if !self.has_held_incoming() {
            return false;
        }
        self.fences
            .draining
            .lock()
            .held_incoming
            .contains(domain_key)
    }

    /// Snapshot of all currently held-incoming domains (lock-free fast path
    /// when empty).
    pub(crate) fn held_incoming_domains(&self) -> Vec<String> {
        if !self.has_held_incoming() {
            return Vec::new();
        }
        self.fences
            .draining
            .lock()
            .held_incoming
            .iter()
            .cloned()
            .collect()
    }

    /// Lock-free fast-path check for whether any domain is currently draining
    /// out of this Partition (zero lock cost on B1 single-node crawls).
    pub(crate) fn has_draining_out(&self) -> bool {
        self.fences.draining_out_count.load(Ordering::Acquire) > 0
    }

    /// Whether `domain_key` is currently draining out and awaiting receiver ack.
    pub(crate) fn is_draining_out(&self, domain_key: &str) -> bool {
        if !self.has_draining_out() {
            return false;
        }
        self.fences
            .draining
            .lock()
            .draining_out
            .contains(domain_key)
    }

    /// Snapshot of all currently draining-out domains (lock-free fast path
    /// when empty).
    pub(crate) fn draining_out_domains(&self) -> Vec<String> {
        if !self.has_draining_out() {
            return Vec::new();
        }
        self.fences
            .draining
            .lock()
            .draining_out
            .iter()
            .cloned()
            .collect()
    }

    /// Attaches a Partition router built once per `partition_map_epoch`
    /// (ADRs 0054 and 0140).
    #[must_use]
    pub(crate) fn with_partition_router(
        mut self,
        router: Option<Arc<dyn PartitionRouter>>,
    ) -> Self {
        self.partition_router = router;
        self
    }

    /// The Partition router for this Partitioned crawl, if any.
    pub(crate) fn partition_router(&self) -> Option<&Arc<dyn PartitionRouter>> {
        self.partition_router.as_ref()
    }

    /// Replaces the crawl's trap-link avoidance settings.
    pub(crate) fn with_avoid_trap_links(mut self, avoid: TrapLinksAvoidance) -> Self {
        self.avoid_trap_links = Arc::new(avoid);
        self
    }
    /// The invariants of a crawl started under `settings` with its
    /// declared `labels`, their `fragments` and `avoid_trap_links`.
    ///
    /// # Errors
    ///
    /// `pattern_unsupported` for a Scope's or a path budget's pattern the
    /// matcher cannot read, and the Payload rules' errors for a Label's
    /// schema.
    pub(crate) fn of_settings(
        settings: &Resolved,
        labels: &BTreeMap<String, LabelDeclaration>,
        fragments: Fragments,
        avoid_trap_links: TrapLinksAvoidance,
    ) -> Result<Self, CallError> {
        let frontier = goodfetch_frontier::Invariants::new(
            Scope::of_settings(settings)?,
            Bounds::of_settings(settings),
        )?;
        let invariants = Self::new(frontier, PayloadRules::of(settings, labels)?, fragments)
            .with_avoid_trap_links(avoid_trap_links);
        invariants.configure_continuous(settings);
        Ok(invariants)
    }

    /// Applies Continuous-crawl growth settings (`crawl.continuous.merged_kept`
    /// and `crawl.continuous.forget_after`, ADR 0139) to the Frontier's
    /// invariants when `crawl.continuous.enabled` is on.
    pub(crate) fn configure_continuous(&self, settings: &Resolved) {
        if !settings.get::<bool>(&CRAWL_CONTINUOUS) {
            return;
        }
        let merged_kept = settings
            .value(&CRAWL_CONTINUOUS_MERGED_KEPT)
            .as_u64()
            .unwrap_or(CONTINUOUS_DEFAULT_MERGED_KEPT);
        self.frontier
            .cap_merged(usize::try_from(merged_kept).unwrap_or(usize::MAX));
        if let Some(forget_after) = settings.get::<Option<Duration>>(&CRAWL_CONTINUOUS_FORGET_AFTER)
        {
            let ms = u64::try_from(forget_after.as_millis()).unwrap_or(u64::MAX);
            self.frontier.set_forget_after_ms(ms);
        }
    }

    /// The invariants the run file `connection` holds, as the Run resumes
    /// with its `fragments` read.
    ///
    /// # Errors
    ///
    /// When the run file cannot be read.
    pub(crate) fn read(connection: &Connection, fragments: Fragments) -> rusqlite::Result<Self> {
        let invariants = Self::new(
            goodfetch_frontier::Invariants::read(connection)?,
            PayloadRules::read(connection)?,
            fragments,
        );
        let (held, draining) = crate::partition::read_fenced_domains(connection)?;
        invariants.fences.mark_held_incoming(&held);
        invariants.fences.mark_draining_out(&draining);
        Ok(invariants)
    }

    /// Prepares the statements an admission runs on each connection of
    /// `run`'s run-state writer and of its readers, once, as its crawl
    /// starts or resumes, so that no page's admission, redirect hop (which
    /// a reader judges at `batch`) or sitemap read prepares one
    /// (ADR 0140, `F3.prepares`), with `beside`, the work items' own
    /// statements a sitemap read shares with a page's end. One that is not
    /// prepared here is at its first use.
    pub(crate) async fn prepare(
        &self,
        (run, state): (&RunIdentity, &RunState),
        beside: &[&'static str],
    ) {
        self.frontier.bind_owner(run.owner().state_owner());
        let mut statements = goodfetch_frontier::admission_statements(&self.frontier);
        statements.extend_from_slice(beside);
        if let Err(error) = state.prepare(statements).await {
            tracing::warn!(%error, run_id = %run.id(), "the crawl's admission statements were not prepared as it started");
        }
    }

    /// The Frontier's invariants.
    pub(crate) fn frontier(&self) -> &goodfetch_frontier::Invariants {
        &self.frontier
    }

    /// The Frontier's invariants, shared.
    pub(crate) fn shared_frontier(&self) -> Arc<goodfetch_frontier::Invariants> {
        Arc::clone(&self.frontier)
    }

    /// The Payload rules.
    pub(crate) fn payloads(&self) -> &PayloadRules {
        &self.payloads
    }

    /// Which Labels keep a URL's fragment.
    pub(crate) fn fragments(&self) -> &Fragments {
        &self.fragments
    }

    /// Records, in the new Run's run file `connection`, its Scope, Bounds,
    /// Payload rules and which Labels keep a URL's fragment, which a resume
    /// reads them from.
    ///
    /// # Errors
    ///
    /// When the run file cannot be written.
    pub(crate) fn record(&self, connection: &Connection) -> rusqlite::Result<()> {
        self.frontier.record(connection)?;
        self.payloads.record(connection)?;
        self.fragments.record(connection)
    }

    /// Whether a request of `label` keeps its URL's fragment.
    pub(crate) fn keeps_fragment(&self, label: &str) -> bool {
        self.fragments.keeps(label)
    }

    /// Whether links enqueued to `label` avoid trap links
    /// (`crawl.trap_links.avoid`).
    pub(crate) fn avoids_trap_links(&self, label: &str) -> bool {
        self.avoid_trap_links.avoids(label)
    }
}
