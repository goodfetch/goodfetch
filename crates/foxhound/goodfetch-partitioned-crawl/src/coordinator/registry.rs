//! Partitioned crawl registry for one Daemon.
//!
//! Size: the cached assignment, reverse indexes, preparations and handoff
//! fences form one snapshot. Store callbacks update it before the live map
//! advances, and eviction must release every index for the same crawl.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use goodfetch_crawl::partition::PartitionRouter;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::tasks::TaskStarter;
use goodfetch_engine::{CallError, GroupPeer, ResumePurpose};
use goodfetch_frontier::DomainKeys;
use goodfetch_protocol::foxhound::crawl::CrawlStartParams;
use goodfetch_protocol::home::{RUN_FILE, RUNS};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::{RUN_BUSY, RUN_NOT_FOUND, RunDetails, RunId};
use serde_json::{Map, Value};

use super::balance::{self, ForwardingUpdate, report_domain_bytes_for_record};
use super::forwarder::{
    DEFAULT_FORWARD_DELIVERY_DEADLINE, ForwardDurabilityPolicy, ForwarderHandle, ForwarderTarget,
    ForwardingSources, prepare_forwarder,
};
use super::handoff_table::{DomainHandoffTable, OutboundHandoffKey, OutboundHandoffPhase};
use super::start_gate::{
    AdmittedOutcome, AttachOutcome, DropOpeningOutcome, PartitionStartGate, UnprepareOutcome,
};
use super::{
    ForwarderFor, Incoming, MAX_KNOWN_CRAWLS, MAX_KNOWN_DOMAINS_PER_CRAWL,
    MAX_PARTITION_RUN_ENTRIES, MAX_PREPARED_ENTRIES, PENDING_PARTITION_START_TTL, PREPARED_TTL,
    PendingPartitionStart, PreparedPartition, StartTicket, State, epoch_millis, start_conflict,
};
use crate::handoff::{
    FencedDomainMove, ForwardStatusResponse, lookup_run_folder_in_index,
    try_distinct_domains_in_run_file,
};
use crate::rendezvous::{PartitionMap, PartitionSlot};
use crate::store::{
    self, ActivatedHandoffKey, FailedStartGuard, ForwardingIncompleteRecord, ForwardingSettlement,
    MAX_START_ATTEMPTS, PartitionedCrawlRecord, PendingRebalance, RegistrationAttempts,
    SUPERSEDED_START_TOKEN, StartAttempt,
};
use crate::sync::RwLock;

/// One slot owns the Run from preparation through the Engine's open via a
/// single [`PartitionStartGate`]. A confirmed release keeps only a short-lived
/// receipt for a lost reply.
pub(super) struct MemberStart {
    pub(super) gate: Arc<PartitionStartGate>,
    pub(super) attached: Option<Arc<ForwarderHandle>>,
}

pub(super) struct OpeningPartition {
    registry: Arc<RwLock<CrawlRegistry>>,
    gate: Arc<PartitionStartGate>,
    attached: Option<Arc<ForwarderHandle>>,
    settled: bool,
}

impl OpeningPartition {
    pub(super) fn record_attached(&mut self, handle: &Arc<ForwarderHandle>) {
        self.attached = Some(Arc::clone(handle));
    }

    pub(super) fn record_inserted_held_domains(&mut self, inserted: Vec<(String, u64)>) {
        self.gate.record_held_domains(inserted);
    }

    pub(super) fn take_inserted_held_domains(&mut self) -> Vec<(String, u64)> {
        self.gate.take_held_domains()
    }

    pub(super) fn finish_ended(mut self) {
        self.settled = true;
        self.gate.finish_ended();
        let mut registry = self.registry.write();
        if registry
            .prepared
            .get(self.gate.run_id())
            .is_some_and(|entry| Arc::ptr_eq(&entry.gate, &self.gate))
        {
            registry.prepared.remove(self.gate.run_id());
        }
    }

    pub(super) fn admitted(mut self, now: tokio::time::Instant) -> bool {
        self.settled = true;
        let run_id = self.gate.run_id();
        let mut registry = self.registry.write();
        let matches_open = registry
            .prepared
            .get(run_id)
            .is_some_and(|entry| Arc::ptr_eq(&entry.gate, &self.gate));
        if !matches_open {
            let held_domains = self.gate.take_held_domains();
            if !held_domains.is_empty() {
                registry
                    .handoffs
                    .remove_unmodified_incoming_holds(run_id, &held_domains);
            }
            return false;
        }
        match self.gate.admitted(now) {
            AdmittedOutcome::KeepWaiting => true,
            AdmittedOutcome::RemoveUnheld => {
                registry.prepared.remove(run_id);
                true
            }
            AdmittedOutcome::Cancelled { held_domains } => {
                registry.prepared.remove(run_id);
                if !held_domains.is_empty() {
                    registry
                        .handoffs
                        .remove_unmodified_incoming_holds(run_id, &held_domains);
                }
                false
            }
        }
    }
}

impl Drop for OpeningPartition {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let outcome = self.gate.drop_opening_on_drop();
        let run_id = self.gate.run_id();
        let detached = {
            let Some(mut registry) = self.registry.write_if_live() else {
                return;
            };
            let removed_entry = if registry
                .prepared
                .get(run_id)
                .is_some_and(|entry| Arc::ptr_eq(&entry.gate, &self.gate))
            {
                registry.prepared.remove(run_id)
            } else {
                None
            };
            match outcome {
                DropOpeningOutcome::Rollback { held_domains } => {
                    let owned_attached = removed_entry
                        .and_then(|entry| entry.attached)
                        .or_else(|| self.attached.take());
                    let owns_current = registry.active_forwarder(run_id).is_some_and(|current| {
                        owned_attached
                            .as_ref()
                            .is_some_and(|attached| Arc::ptr_eq(current, attached))
                            || self
                                .attached
                                .as_ref()
                                .is_some_and(|attached| Arc::ptr_eq(current, attached))
                    });
                    let detached = if owns_current {
                        registry.remove_forwarder(run_id)
                    } else {
                        owned_attached.or_else(|| self.attached.take())
                    };
                    if !held_domains.is_empty() {
                        registry
                            .handoffs
                            .remove_unmodified_incoming_holds(run_id, &held_domains);
                    }
                    detached
                }
                DropOpeningOutcome::RemoveUnheld | DropOpeningOutcome::Noop => None,
            }
        };
        if let Some(handle) = detached {
            handle.stop_forwarding();
        }
    }
}

/// RAII fence held on the `UserStore` writer across SQLite `DELETE` + `COMMIT`
/// until the post-commit callback clears in-memory state, blocking concurrent
/// `insert_prepared`, `take_prepared`, and `run.resume` for `crawl_id`.
struct UnregisterLease {
    registry: Arc<RwLock<CrawlRegistry>>,
    crawl_id: RunId,
    armed: bool,
}

impl UnregisterLease {
    fn clear_locked(&mut self, registry: &mut CrawlRegistry) {
        if self.armed && registry.unregistering.as_ref() == Some(&self.crawl_id) {
            registry.unregistering = None;
        }
        self.armed = false;
    }
}

impl Drop for UnregisterLease {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(mut registry) = self.registry.write_if_live()
            && registry.unregistering.as_ref() == Some(&self.crawl_id)
        {
            registry.unregistering = None;
        }
        self.armed = false;
    }
}

/// While a Lead fans out a resume it may also resume its own Partition.
/// Keep the stricter limit through both commits and any partial failure.
struct ReportLimit {
    bytes: u64,
    pending: usize,
    failed: bool,
}

struct ActiveForwarder {
    handle: Arc<ForwarderHandle>,
    // The start can still own this worker after its waiter has been cleared.
    gate: Option<Arc<PartitionStartGate>>,
    seq: u64,
}

/// Logically coupled in-memory Partitioned crawl and local Partition metadata,
/// kept under one `RwLock` so `cache_record`, reverse lookups, forwarder
/// lifecycle, and epoch-fenced handoff queries observe a single consistent
/// snapshot without nested locks.
#[derive(Default)]
pub(super) struct CrawlRegistry {
    /// Known Partitioned crawls keyed by Partitioned crawl ID.
    pub(super) known: BTreeMap<RunId, PartitionedCrawlRecord>,
    /// Ephemeral restrictions on known crawls, separate from committed settings.
    report_limits: BTreeMap<RunId, ReportLimit>,
    /// Reverse lookup from a Partition's Run ID to `(crawl_id, partition_index)`.
    by_partition_run: BTreeMap<RunId, (RunId, u32)>,
    /// Old routers can still refuse links and a replacement can inherit
    /// a worker failure the local writer could not commit.
    pub(super) forwarding_sources: ForwardingSources,
    /// Pending Partition start preparations keyed by Partition Run ID, bounded
    /// by [`PREPARED_TTL`] and [`MAX_PREPARED_ENTRIES`] (#4426).
    pub(super) prepared: BTreeMap<RunId, MemberStart>,
    active_forwarders: BTreeMap<RunId, ActiveForwarder>,
    /// Short-lived fail-closed markers for freshly registered Partition Run
    /// IDs awaiting Phase 2 `crawl.start`, bounded by
    /// [`PENDING_PARTITION_START_TTL`] and [`MAX_PARTITION_RUN_ENTRIES`]
    /// (#4426).
    pub(super) pending_partition_starts: BTreeMap<RunId, PendingPartitionStart>,
    /// Local Partition run folders keyed by Partition Run ID (for read-only
    /// Dataset reads after a Partition finishes).
    pub(super) run_folders: BTreeMap<RunId, PathBuf>,
    /// Domain-key settings cached per Partition Run ID so resume preserves them.
    pub(super) domain_keys: BTreeMap<RunId, Arc<DomainKeys>>,
    /// Shared live `PartitionMap` handles per Partitioned crawl ID so
    /// membership changes atomically update every live router and forwarder,
    /// bounded by [`MAX_KNOWN_CRAWLS`] and unreferenced-handle pruning (#4426).
    pub(super) live_maps: BTreeMap<RunId, Arc<RwLock<Arc<PartitionMap>>>>,
    /// Known domain keys seen/seeded for each Partitioned crawl (used when a
    /// Group member joins to hold incoming moving domains on the new Partition),
    /// bounded by [`MAX_KNOWN_CRAWLS`] x [`MAX_KNOWN_DOMAINS_PER_CRAWL`] (#4426).
    pub(super) known_domains: BTreeMap<RunId, BTreeSet<String>>,
    /// Unified bounded, epoch-fenced domain-handoff state (incoming holds,
    /// draining-out epochs, receiver ack/offline-install/activation receipts,
    /// outbound handoff phases, and crawl-scoped rebalance/removal queues)
    /// (#5142).
    pub(super) handoffs: DomainHandoffTable,
    /// Effective forwarding durability policy cached per Partition Run ID so
    /// `run.resume` and auto-resume preserve the Run's durability/spill policy
    /// (#4478), bounded by [`MAX_PARTITION_RUN_ENTRIES`] (#4426).
    pub(super) durability_policies: BTreeMap<RunId, ForwardDurabilityPolicy>,
    /// Crawl currently executing SQLite `DELETE` + `COMMIT` on the single
    /// `UserStore` writer (`UnregisterLease`), blocking concurrent prepares and
    /// resumes until memory is reconciled.
    pub(super) unregistering: Option<RunId>,
    /// A delayed start must not displace a resume that attached after the
    /// start checked whether the Run was live.
    forwarder_seq: u64,
}

impl CrawlRegistry {
    pub(super) fn active_forwarder(&self, run_id: &RunId) -> Option<&Arc<ForwarderHandle>> {
        self.active_forwarders
            .get(run_id)
            .map(|entry| &entry.handle)
    }

    pub(super) fn insert_forwarder(
        &mut self,
        run_id: RunId,
        handle: Arc<ForwarderHandle>,
        gate: Option<Arc<PartitionStartGate>>,
    ) -> Option<Arc<ForwarderHandle>> {
        self.forwarder_seq = self.forwarder_seq.wrapping_add(1);
        let entry = ActiveForwarder {
            handle,
            gate,
            seq: self.forwarder_seq,
        };
        self.active_forwarders
            .insert(run_id, entry)
            .map(|previous| previous.handle)
    }

    fn remove_forwarder(&mut self, run_id: &RunId) -> Option<Arc<ForwarderHandle>> {
        self.active_forwarders
            .remove(run_id)
            .map(|entry| entry.handle)
    }

    fn evict_forwarders_if_full(&mut self, run_id: &RunId) -> Vec<Arc<ForwarderHandle>> {
        let active = &mut self.active_forwarders;
        if active.contains_key(run_id) || active.len() < MAX_PARTITION_RUN_ENTRIES {
            return Vec::new();
        }

        let mut evicted: Vec<_> = active
            .extract_if(.., |_, entry| {
                entry.handle.is_finished() && entry.handle.status().incomplete.is_none()
            })
            .map(|(_, entry)| entry.handle)
            .collect();
        while active.len() >= MAX_PARTITION_RUN_ENTRIES {
            let victim = active
                .iter()
                .find(|(_, entry)| entry.handle.is_finished())
                .or_else(|| active.first_key_value())
                .map(|(key, _)| key.clone());
            let Some(entry) = victim.and_then(|key| active.remove(&key)) else {
                break;
            };
            evicted.push(entry.handle);
        }
        evicted
    }

    fn report_limit(&self, id: &RunId) -> Option<u64> {
        let stored = self
            .known
            .get(id)
            .and_then(|record| record.report_domain_bytes);
        stored
            .into_iter()
            .chain(self.report_limits.get(id).map(|limit| limit.bytes))
            .min()
    }

    pub(super) fn allows_live_failed_start_removal(
        &self,
        crawl_id: &RunId,
        failed_token: Option<&str>,
        now: tokio::time::Instant,
    ) -> bool {
        if self
            .known
            .get(crawl_id)
            .is_some_and(|record| record.map.map_epoch != 1)
        {
            return false;
        }
        for entry in self.prepared.values() {
            if entry.gate.crawl_id() != crawl_id {
                continue;
            }
            if entry
                .gate
                .blocks_failed_start_in_prepared(failed_token, now)
            {
                return false;
            }
        }
        self.active_forwarders.values().all(|entry| {
            entry.handle.crawl_id() != crawl_id
                || !entry.handle.is_running()
                || entry
                    .gate
                    .as_ref()
                    .is_some_and(|gate| !gate.blocks_failed_start_as_forwarder(failed_token, now))
        })
    }

    /// Removes all in-memory state associated with `crawl_id`. When `guard` is
    /// `Some`, refuses to remove any record failing
    /// [`PartitionedCrawlRecord::matches_failed_start`] so failed-start cleanup
    /// never touches a pre-existing, same-millisecond racing, or rebalanced
    /// crawl (#4426).
    fn remove_crawl(
        &mut self,
        crawl_id: &RunId,
        guard: Option<&FailedStartGuard>,
    ) -> Option<Vec<RunId>> {
        if let Some(failed_guard) = guard {
            let record = self.known.get(crawl_id)?;
            if !record.matches_failed_start(failed_guard) {
                return None;
            }
        }
        let removed_record = self.known.remove(crawl_id);
        self.report_limits.remove(crawl_id);
        let mut part_ids = BTreeSet::new();
        if let Some(ref record) = removed_record {
            for slot in &record.map.slots {
                part_ids.insert(slot.run_id.clone());
            }
            for archived in &record.departed {
                part_ids.insert(archived.run_id.clone());
            }
        }
        self.by_partition_run.retain(|part_id, (cid, _)| {
            if cid == crawl_id {
                part_ids.insert(part_id.clone());
                false
            } else {
                true
            }
        });
        self.prepared
            .retain(|_, entry| entry.gate.crawl_id() != crawl_id || entry.gate.is_opening());
        self.pending_partition_starts
            .retain(|_, entry| entry.crawl_id != *crawl_id);
        for part_id in &part_ids {
            self.run_folders.remove(part_id);
            self.domain_keys.remove(part_id);
            self.durability_policies.remove(part_id);
        }
        self.live_maps.remove(crawl_id);
        self.known_domains.remove(crawl_id);
        self.handoffs.remove_crawl(crawl_id, &part_ids);
        if removed_record.is_some() || !part_ids.is_empty() {
            Some(part_ids.into_iter().collect())
        } else {
            None
        }
    }

    pub(super) fn detach_forwarders(&mut self, part_ids: &[RunId]) -> Vec<Arc<ForwarderHandle>> {
        part_ids
            .iter()
            .filter_map(|id| self.remove_forwarder(id))
            .collect()
    }

    fn prune_finished_forwarders(&mut self, part_ids: &[RunId]) -> Vec<Arc<ForwarderHandle>> {
        let mut removed = Vec::new();
        for part_id in part_ids {
            if self
                .active_forwarder(part_id)
                .is_some_and(|handle| handle.is_finished())
                && let Some(handle) = self.remove_forwarder(part_id)
            {
                removed.push(handle);
            }
        }
        removed
    }

    fn collect_active_crawls(&self, protected: &mut BTreeSet<RunId>) {
        for entry in self.active_forwarders.values() {
            if !entry.handle.is_finished() {
                protected.insert(entry.handle.crawl_id().clone());
            }
        }
    }

    fn evict_oldest_known_if_full(
        &mut self,
        incoming_crawl_id: &RunId,
        protected_crawls: &BTreeSet<RunId>,
        now: tokio::time::Instant,
    ) -> Vec<Arc<ForwarderHandle>> {
        if self.known.contains_key(incoming_crawl_id) || self.known.len() < MAX_KNOWN_CRAWLS {
            return Vec::new();
        }
        State::sweep_expired_prepared(&mut self.prepared, now);
        State::sweep_expired_pending_partition_starts(&mut self.pending_partition_starts, now);

        let mut registry_protected: BTreeSet<RunId> = BTreeSet::new();
        for entry in self.prepared.values() {
            registry_protected.insert(entry.gate.crawl_id().clone());
        }
        for entry in self.pending_partition_starts.values() {
            registry_protected.insert(entry.crawl_id.clone());
        }
        self.collect_active_crawls(&mut registry_protected);
        self.handoffs
            .collect_protected_crawls(&self.by_partition_run, &mut registry_protected);
        for (cid, handle) in &self.live_maps {
            if Arc::strong_count(handle) > 1 {
                registry_protected.insert(cid.clone());
            }
        }

        let mut evicted_parts = Vec::new();
        while self.known.len() >= MAX_KNOWN_CRAWLS {
            let candidate = self
                .known
                .iter()
                .filter(|(cid, _)| {
                    *cid != incoming_crawl_id
                        && !protected_crawls.contains(*cid)
                        && !registry_protected.contains(*cid)
                })
                .min_by_key(|(cid, rec)| (rec.created_at, (*cid).clone()))
                .map(|(cid, _)| cid.clone());
            let Some(victim) = candidate else {
                break;
            };
            if let Some(parts) = self.remove_crawl(&victim, None) {
                evicted_parts.extend(parts);
            }
        }
        self.prune_finished_forwarders(&evicted_parts)
    }

    fn bound_crawl_map<V>(
        map: &mut BTreeMap<RunId, V>,
        known: &BTreeMap<RunId, PartitionedCrawlRecord>,
        incoming: &RunId,
    ) {
        if map.contains_key(incoming) || map.len() < MAX_KNOWN_CRAWLS {
            return;
        }
        map.retain(|cid, _| known.contains_key(cid));
        while map.len() >= MAX_KNOWN_CRAWLS {
            let Some(oldest) = map.keys().next().cloned() else {
                break;
            };
            map.remove(&oldest);
        }
    }

    fn bound_partition_run_map<V>(
        map: &mut BTreeMap<RunId, V>,
        by_partition_run: &BTreeMap<RunId, (RunId, u32)>,
        incoming: &RunId,
    ) {
        if map.contains_key(incoming) || map.len() < MAX_PARTITION_RUN_ENTRIES {
            return;
        }
        map.retain(|run_id, _| by_partition_run.contains_key(run_id));
        while map.len() >= MAX_PARTITION_RUN_ENTRIES {
            let Some(oldest) = map.keys().next().cloned() else {
                break;
            };
            map.remove(&oldest);
        }
    }
}

enum RecordChange {
    /// Only a published row owns this metadata. A stale reporter cannot
    /// recreate a deleted crawl or overwrite another writer's fields.
    Metadata,
    /// The map may be known locally before the first registration or
    /// a newer publication reaches the store.
    Assignment,
}

/// Outcome of a local failed-start unregister check against SQLite and the
/// in-memory registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UnregisterOutcome {
    /// The crawl was deleted locally (SQLite row and/or in-memory metadata).
    Deleted,
    /// Only this attempt was retired from `RegistrationAttempts::Multiple`
    /// while other attempts remain; remote peers may still hold this attempt
    /// and must be notified.
    RetiredAttempt,
    /// Neither SQLite nor the in-memory registry held this crawl locally (for
    /// example, a non-Lead local commit failure after Lead accepted); remote
    /// peers may still hold this attempt and must be notified.
    Missing,
    /// The crawl exists locally and is protected from failed-start removal
    /// (`map_epoch > 1`, `Committed`, active/prepared Partition, or attempt
    /// mismatch); skip redundant self-Lead unregister when this member is Lead,
    /// while still fanning out guarded `partition.unregister` to remote peers.
    Protected,
}

impl UnregisterOutcome {
    pub(super) fn deleted(self) -> bool {
        matches!(self, Self::Deleted)
    }
}

impl State {
    pub(super) fn attach_forwarder_with_handles(
        self: &Arc<Self>,
        target: ForwarderTarget,
        peer: Arc<dyn GroupPeer>,
        clock: Clock,
        starter: TaskStarter,
        purpose: &ForwarderFor,
    ) -> Option<(Arc<dyn PartitionRouter>, Arc<ForwarderHandle>)> {
        let run_id = target.local_run_id.clone();
        let prepared = prepare_forwarder(target, Arc::clone(self), peer, starter, clock);
        let router: Arc<dyn PartitionRouter> = Arc::clone(prepared.router()) as _;
        let handle = Arc::clone(prepared.handle());
        // Retire handles outside the registry lock, including on a refused start.
        let _evicted;
        let previous = {
            let now = clock.now();
            let mut registry = self.registry.write();
            _evicted = registry.evict_forwarders_if_full(&run_id);
            let CrawlRegistry {
                prepared: starts,
                active_forwarders,
                ..
            } = &mut *registry;
            let owner = match purpose {
                ForwarderFor::Start {
                    ticket,
                    max_replaceable_seq,
                } => {
                    let ticket = ticket.as_ref();
                    let entry = starts.get_mut(&run_id)?;
                    if !entry.gate.matches_ticket(ticket)
                        || active_forwarders.get(&run_id).is_some_and(|active| {
                            active.seq > *max_replaceable_seq
                                || active
                                    .gate
                                    .as_ref()
                                    .is_some_and(|gate| gate.blocks_start(ticket, now))
                        })
                    {
                        return None;
                    }
                    if let AttachOutcome::Hold(waiter) = entry.gate.attach_forwarder(now)? {
                        handle.set_start_waiter(waiter);
                    }
                    Some(entry)
                }
                ForwarderFor::StartResume(_) | ForwarderFor::StandaloneResume => {
                    if let Some(previous) = active_forwarders.get(&run_id) {
                        previous.handle.clear_start_waiter();
                    }
                    if let ForwarderFor::StartResume(Some(ticket)) = purpose
                        && let Some(entry) = starts.get_mut(&run_id)
                        && let Some(waiter) = entry.gate.waiter_for_start_resume(ticket, now)
                    {
                        handle.set_start_waiter(waiter);
                        Some(entry)
                    } else {
                        None
                    }
                }
            };
            let gate = owner.map(|entry| {
                entry.attached = Some(Arc::clone(&handle));
                Arc::clone(&entry.gate)
            });
            registry.insert_forwarder(run_id.clone(), Arc::clone(&handle), gate)
        };
        let previous_exit = previous.map(|prev| prev.cancel_for_replacement());
        prepared.spawn(previous_exit);
        if !matches!(purpose, ForwarderFor::Start { .. }) {
            self.runtime.register_router(run_id, Arc::clone(&router));
        }
        Some((router, handle))
    }

    pub(super) fn forwarder_seq(&self) -> u64 {
        self.registry.read().forwarder_seq
    }

    pub(super) fn pending_ended_owner_handoff(
        &self,
        crawl_id: &RunId,
        domain_key: &str,
    ) -> Option<(PartitionSlot, PartitionSlot, u64)> {
        self.registry
            .read()
            .handoffs
            .pending_ended_owner(crawl_id, domain_key)
    }

    pub(super) fn set_pending_ended_owner_handoff(
        &self,
        crawl_id: RunId,
        domain_key: String,
        ended: PartitionSlot,
        target: PartitionSlot,
        map_epoch: u64,
    ) {
        let mut registry = self.registry.write();
        let CrawlRegistry {
            known, handoffs, ..
        } = &mut *registry;
        handoffs.set_pending_ended_owner(crawl_id, domain_key, ended, target, map_epoch, known);
    }

    pub(super) fn clear_pending_ended_owner_handoff(&self, crawl_id: &RunId, domain_key: &str) {
        self.registry
            .write()
            .handoffs
            .clear_pending_ended_owner(crawl_id, domain_key);
    }

    pub(super) fn set_durability_policy(&self, run_id: RunId, policy: ForwardDurabilityPolicy) {
        let mut registry = self.registry.write();
        let CrawlRegistry {
            durability_policies,
            by_partition_run,
            ..
        } = &mut *registry;
        CrawlRegistry::bound_partition_run_map(durability_policies, by_partition_run, &run_id);
        durability_policies.insert(run_id, policy);
    }

    pub(super) fn report_limit(&self, id: &RunId) -> Option<u64> {
        self.registry.read().report_limit(id)
    }

    pub(super) fn forwarder_status(&self, run_id: &RunId) -> Option<ForwardStatusResponse> {
        let registry = self.registry.read();
        let mut status = Self::sample_forwarder(&registry, run_id)?;
        let limit = registry
            .by_partition_run
            .get(run_id)
            .and_then(|(id, _)| registry.report_limit(id));
        if let Some(bytes) = limit {
            balance::trim_forward_status(&mut status, bytes);
        }
        Some(status)
    }

    fn sample_forwarder(registry: &CrawlRegistry, run_id: &RunId) -> Option<ForwardStatusResponse> {
        // The unified registry read lock prevents a replacement from retiring
        // this handle between lookup and sampling.
        let live = registry
            .active_forwarder(run_id)
            .map(|handle| handle.status());
        if live.as_ref().is_some_and(|s| s.pending > 0) {
            return live;
        }
        let Some((crawl, partition)) = registry
            .by_partition_run
            .get(run_id)
            .and_then(|(id, partition)| registry.known.get(id).map(|record| (record, *partition)))
        else {
            return live;
        };
        balance::project_forwarder_status(live, crawl, run_id, partition)
    }

    pub(super) async fn restrict_reports<R>(
        &self,
        id: &RunId,
        bytes: u64,
        change: impl Future<Output = Result<R, CallError>>,
    ) -> Result<R, CallError> {
        {
            let mut registry = self.registry.write();
            if registry.known.contains_key(id) {
                let limit = registry
                    .report_limits
                    .entry(id.clone())
                    .or_insert(ReportLimit {
                        bytes,
                        pending: 0,
                        failed: false,
                    });
                if limit.pending == 0 {
                    limit.failed = false;
                }
                limit.bytes = limit.bytes.min(bytes);
                limit.pending += 1;
            }
        }
        let result = change.await;
        let mut registry = self.registry.write();
        if let Some(limit) = registry.report_limits.get_mut(id) {
            limit.failed |= result.is_err();
            limit.pending -= 1;
            if !limit.failed && limit.pending == 0 {
                registry.report_limits.remove(id);
            }
        }
        result
    }

    pub(super) async fn commit_report_budget(
        self: &Arc<Self>,
        crawl_id: &RunId,
        bytes: u64,
        source: Option<PartitionSlot>,
    ) -> Result<(), CallError> {
        self.restrict_reports(crawl_id, bytes, async {
            let (current, _) = self
                .commit_known_record(crawl_id, move |record, _| {
                    if let Some(slot) = source
                        && record.map.slot(slot.partition).is_none_or(|current| {
                            current.run_id != slot.run_id || current.member != slot.member
                        })
                    {
                        return false;
                    }
                    if record.report_domain_bytes != Some(bytes) {
                        record.report_domain_bytes = Some(bytes);
                        record.report_budget_revision =
                            record.report_budget_revision.saturating_add(1);
                        balance::trim_forwarding(record, bytes);
                    }
                    true
                })
                .await?;
            if !current {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    "the resumed Partition changed owners",
                ));
            }
            Ok(())
        })
        .await
    }

    /// Returns true only if this write advanced the source settlement.
    pub(super) async fn record_forwarding(
        self: &Arc<Self>,
        crawl_id: &RunId,
        entry: Option<ForwardingIncompleteRecord>,
        settlement: Option<ForwardingSettlement>,
    ) -> Result<bool, CallError> {
        balance::validate_confirmed_settlement(entry.as_ref(), settlement.as_ref())?;
        let error_code = entry.as_ref().map(|e| e.code.clone());
        // A report may outlive registration. Only the writer can tell whether
        // the crawl still exists when the report reaches its turn.
        let (advanced, _) = self
            .commit_known_record(crawl_id, move |record, _| {
                balance::merge_confirmed_forwarding(record, entry, settlement)
            })
            .await?;
        let advanced = advanced?;
        let Some(error_code) = error_code else {
            return Ok(advanced);
        };
        tracing::trace!(
            target: goodfetch_engine::runs::outcome::OUTCOME_TARGET,
            run_id = %crawl_id,
            error_code = error_code.as_str(),
            "the run recorded an error code"
        );
        Ok(advanced)
    }

    pub(super) fn outbound_handoff_phase(
        &self,
        key: &OutboundHandoffKey,
    ) -> Option<OutboundHandoffPhase> {
        self.registry.read().handoffs.outbound_phase(key)
    }

    pub(super) fn set_outbound_handoff_phase(
        &self,
        key: OutboundHandoffKey,
        phase: OutboundHandoffPhase,
    ) {
        let mut registry = self.registry.write();
        let CrawlRegistry {
            by_partition_run,
            handoffs,
            ..
        } = &mut *registry;
        handoffs.set_outbound_phase(key, phase, by_partition_run);
    }

    pub(super) fn pending_publication(
        &self,
        crawl_id: &RunId,
    ) -> Option<store::PendingPublication> {
        self.registry.read().handoffs.pending_publication(crawl_id)
    }

    pub(super) fn cache_rebalance(&self, crawl_id: &RunId, pending: PendingRebalance) {
        let mut registry = self.registry.write();
        let CrawlRegistry {
            known, handoffs, ..
        } = &mut *registry;
        handoffs.cache_rebalance(crawl_id, pending, known);
    }

    pub(super) fn pending_added_handoffs(&self, crawl_id: &RunId) -> PendingRebalance {
        self.registry
            .read()
            .handoffs
            .pending_added_handoffs(crawl_id)
    }

    pub(super) fn clear_pending_added_handoffs(&self, crawl_id: &RunId) {
        self.registry
            .write()
            .handoffs
            .clear_pending_added_handoffs(crawl_id);
    }

    pub(super) fn has_pending_added_handoffs(&self, crawl_id: &RunId) -> bool {
        self.registry
            .read()
            .handoffs
            .has_pending_added_handoffs(crawl_id)
    }

    pub(super) fn crawls_with_pending_rebalance(&self) -> Vec<RunId> {
        self.registry
            .read()
            .handoffs
            .crawls_with_pending_rebalance()
    }

    pub(super) fn is_acked(&self, key: &ActivatedHandoffKey) -> bool {
        self.registry.read().handoffs.is_acked(key)
    }

    pub(super) fn record_acked(&self, key: ActivatedHandoffKey) -> bool {
        let mut registry = self.registry.write();
        let CrawlRegistry {
            by_partition_run,
            handoffs,
            ..
        } = &mut *registry;
        handoffs.record_acked(key, by_partition_run)
    }

    pub(super) fn record_install(&self, key: &ActivatedHandoffKey, offline: bool) {
        let mut registry = self.registry.write();
        let CrawlRegistry {
            by_partition_run,
            handoffs,
            ..
        } = &mut *registry;
        handoffs.record_install(key, offline, by_partition_run);
    }

    // Only a withdrawn-source probe may accept a later adoption from
    // the same Partition. Ordinary retries require the exact epoch.
    pub(super) async fn activation_epoch(
        &self,
        crawl_id: &RunId,
        key: &ActivatedHandoffKey,
    ) -> Result<Option<u64>, CallError> {
        if let Some(epoch) = self.registry.read().handoffs.local_activation_epoch(key) {
            return Ok(Some(epoch));
        }
        let store = self.bound_store()?;
        key.clone()
            .confirmed_epoch(&store, crawl_id.clone())
            .await
            .map_err(|error| store_error(&error))
    }

    pub(super) async fn confirm_activation(
        self: &Arc<Self>,
        crawl_id: RunId,
        key: ActivatedHandoffKey,
    ) -> Result<bool, CallError> {
        let store = self.bound_store()?;
        let state = Arc::clone(self);
        key.save(&store, crawl_id, move |key| state.record_activated(key))
            .await
            .map_err(|error| store_error(&error))
    }

    // A publish request identifies the source member but has no Partition
    // index. Keep the full key on the handoff and activation paths (#4505).
    pub(super) fn activated_from(
        &self,
        run_id: &RunId,
        domain: &str,
        from: &str,
        epoch: u64,
    ) -> bool {
        self.registry
            .read()
            .handoffs
            .activated_from(run_id, domain, from, epoch)
    }

    pub(super) fn record_held_incoming_fences(
        &self,
        run_id: &RunId,
        map_epoch: u64,
        domains: impl IntoIterator<Item = (String, Option<String>)>,
        snapshot_installed: bool,
    ) -> Vec<(String, u64)> {
        let mut registry = self.registry.write();
        let CrawlRegistry {
            by_partition_run,
            handoffs,
            ..
        } = &mut *registry;
        handoffs.record_incoming_hold(
            run_id,
            map_epoch,
            domains,
            snapshot_installed,
            by_partition_run,
        )
    }

    pub(super) fn has_newer_held_incoming(
        &self,
        run_id: &RunId,
        domain_key: &str,
        map_epoch: u64,
    ) -> bool {
        self.registry
            .read()
            .handoffs
            .has_newer_held_incoming(run_id, domain_key, map_epoch)
    }

    pub(super) fn can_lift_withdrawn_target_hold(
        &self,
        crawl_id: &RunId,
        source_run_id: &RunId,
        domain_key: &str,
        withdrawn_member: &str,
        map_epoch: u64,
    ) -> Option<u64> {
        let registry = self.registry.read();
        let current_map = registry.known.get(crawl_id).map(|record| &record.map);
        registry.handoffs.can_lift_withdrawn_target_hold(
            current_map,
            source_run_id,
            domain_key,
            withdrawn_member,
            map_epoch,
        )
    }

    pub(super) fn clear_held_incoming_epoch(
        &self,
        run_id: &RunId,
        domain_key: &str,
        max_epoch: Option<u64>,
    ) {
        self.registry
            .write()
            .handoffs
            .clear_held_incoming(run_id, domain_key, max_epoch);
    }

    pub(super) fn record_draining_out_epochs(
        &self,
        run_id: &RunId,
        map_epoch: u64,
        domains: impl IntoIterator<Item = String>,
    ) {
        let mut registry = self.registry.write();
        let CrawlRegistry {
            by_partition_run,
            handoffs,
            ..
        } = &mut *registry;
        handoffs.record_draining_out(run_id, map_epoch, domains, by_partition_run);
    }

    pub(super) fn has_newer_draining_out(
        &self,
        run_id: &RunId,
        domain_key: &str,
        map_epoch: u64,
    ) -> bool {
        self.registry
            .read()
            .handoffs
            .has_newer_draining_out(run_id, domain_key, map_epoch)
    }

    pub(super) fn clear_draining_out_epoch(
        &self,
        run_id: &RunId,
        domain_key: &str,
        max_epoch: Option<u64>,
    ) {
        self.registry
            .write()
            .handoffs
            .clear_draining_out(run_id, domain_key, max_epoch);
    }

    pub(super) fn domain_reassigned_to_source_since(
        &self,
        source_run_id: &RunId,
        domain_key: &str,
        map_epoch: u64,
    ) -> bool {
        self.registry
            .read()
            .handoffs
            .domain_reassigned_to_source_since(source_run_id, domain_key, map_epoch)
    }

    /// Returns `Some(current_epoch)` when `crawl_id`'s current map advanced
    /// past `map_epoch` and assigns `domain_key` back to `source_run_id`, so
    /// delayed epoch-`map_epoch` cleanup knows it must ensure a `held_incoming`
    /// fence before committing the stale drain even if the removal `PublishMap`
    /// hold was dropped (#4512).
    pub(super) fn domain_reassigned_to_source_in_map(
        &self,
        crawl_id: &RunId,
        source_run_id: &RunId,
        domain_key: &str,
        map_epoch: u64,
    ) -> Option<u64> {
        let registry = self.registry.read();
        let record = registry.known.get(crawl_id)?;
        (record.map.map_epoch > map_epoch
            && record.map.owner_of(domain_key).run_id == *source_run_id)
            .then_some(record.map.map_epoch)
    }

    /// Returns `true` when `crawl_id`'s current map advanced past `map_epoch`
    /// and assigned `domain_key` to a Partition other than `run_id`, so a
    /// delayed `ActivateDomain` for `map_epoch` must not unfence `domain_key`
    /// or clear a newer outbound drain on `run_id` (#4512).
    pub(super) fn domain_moved_away_at_newer_epoch(
        &self,
        crawl_id: &RunId,
        run_id: &RunId,
        domain_key: &str,
        map_epoch: u64,
    ) -> bool {
        self.registry
            .read()
            .known
            .get(crawl_id)
            .is_some_and(|record| {
                record.map.map_epoch > map_epoch
                    && record.map.owner_of(domain_key).run_id != *run_id
            })
    }

    pub(super) fn record_activated(&self, key: ActivatedHandoffKey) -> bool {
        let mut registry = self.registry.write();
        let CrawlRegistry {
            by_partition_run,
            handoffs,
            ..
        } = &mut *registry;
        handoffs.record_activated(key, by_partition_run)
    }

    pub(super) fn record_fenced_removals(
        &self,
        crawl_id: &RunId,
        moves: impl IntoIterator<Item = FencedDomainMove>,
    ) {
        let mut registry = self.registry.write();
        let CrawlRegistry {
            known, handoffs, ..
        } = &mut *registry;
        handoffs.record_fenced_removals(crawl_id, moves, known);
    }

    pub(super) fn fenced_removals_for(
        &self,
        crawl_id: &RunId,
        from_member: &str,
    ) -> Vec<FencedDomainMove> {
        self.registry
            .read()
            .handoffs
            .fenced_removals_for(crawl_id, from_member)
    }

    pub(super) fn live_map_handle(
        &self,
        crawl_id: &RunId,
        initial: PartitionMap,
    ) -> Arc<RwLock<Arc<PartitionMap>>> {
        let mut registry = self.registry.write();
        if !registry.live_maps.contains_key(crawl_id) {
            registry
                .live_maps
                .retain(|_, handle| Arc::strong_count(handle) > 1);
            while registry.live_maps.len() >= MAX_KNOWN_CRAWLS {
                let Some(oldest) = registry.live_maps.keys().next().cloned() else {
                    break;
                };
                registry.live_maps.remove(&oldest);
            }
        }
        Arc::clone(
            registry
                .live_maps
                .entry(crawl_id.clone())
                .or_insert_with(|| Arc::new(RwLock::new(Arc::new(initial)))),
        )
    }

    pub(super) fn record_domains(
        &self,
        crawl_id: &RunId,
        domains: impl IntoIterator<Item = String>,
    ) {
        let mut registry = self.registry.write();
        let CrawlRegistry {
            known,
            known_domains,
            ..
        } = &mut *registry;
        CrawlRegistry::bound_crawl_map(known_domains, known, crawl_id);
        let set = known_domains.entry(crawl_id.clone()).or_default();
        for domain in domains {
            if set.len() >= MAX_KNOWN_DOMAINS_PER_CRAWL {
                break;
            }
            set.insert(domain);
        }
    }

    pub(super) async fn known_domains_of(&self, crawl_id: &RunId) -> Vec<String> {
        let per_major = self.per_major();
        let local_member = self.peer().map(|peer| peer.member_name().to_owned());
        let (mut set, folders, uncached_local_runs) = {
            let registry = self.registry.read();
            let set: BTreeSet<String> = registry
                .known_domains
                .get(crawl_id)
                .cloned()
                .unwrap_or_default();
            let mut folders = Vec::new();
            let mut uncached_local_runs = Vec::new();
            if let Some(record) = registry.known.get(crawl_id) {
                for slot in &record.map.slots {
                    if let Some(folder) = registry.run_folders.get(&slot.run_id) {
                        folders.push(folder.clone());
                    } else if local_member.as_deref() == Some(slot.member.as_str()) {
                        uncached_local_runs.push(slot.run_id.clone());
                    }
                }
            }
            (set, folders, uncached_local_runs)
        };
        let (resolved_folders, disk_domains) = self
            .run_blocking(move || {
                let mut resolved_folders = Vec::new();
                let mut all_folders = folders;
                if let Some(ref pm) = per_major {
                    for run_id in uncached_local_runs {
                        if let Some(indexed) = lookup_run_folder_in_index(pm, &run_id) {
                            resolved_folders.push((run_id, indexed.clone()));
                            all_folders.push(indexed);
                        } else {
                            all_folders.push(pm.join(RUNS).join(run_id.as_str()));
                        }
                    }
                }
                let mut disk_domains = Vec::new();
                for folder in all_folders {
                    if let Ok(domains) = try_distinct_domains_in_run_file(
                        &folder.join(RUN_FILE),
                        per_major.as_deref(),
                    ) {
                        disk_domains.extend(domains);
                    }
                }
                (resolved_folders, disk_domains)
            })
            .await;
        for (run_id, folder) in resolved_folders {
            self.set_run_folder(run_id, folder);
        }
        set.extend(disk_domains);
        set.into_iter().collect()
    }

    pub(super) fn active_protected_crawls(&self) -> BTreeSet<RunId> {
        let mut protected: BTreeSet<RunId> =
            self.reconcilers.lock().active.keys().cloned().collect();
        self.registry.read().collect_active_crawls(&mut protected);
        protected
    }

    pub(super) fn remove_crawl_metadata(
        &self,
        crawl_id: &RunId,
        guard: Option<&FailedStartGuard>,
    ) -> UnregisterOutcome {
        let now = self.monotonic_now();
        let cancelled = {
            let mut registry = self.registry.write();
            if let Some(failed_guard) = guard {
                let Some(record) = registry.known.get(crawl_id) else {
                    return UnregisterOutcome::Missing;
                };
                if !record.matches_failed_start(failed_guard)
                    || !registry.allows_live_failed_start_removal(
                        crawl_id,
                        failed_guard.expected_start_token(),
                        now,
                    )
                {
                    return UnregisterOutcome::Protected;
                }
            }
            let Some(part_ids) = registry.remove_crawl(crawl_id, guard) else {
                return UnregisterOutcome::Missing;
            };
            registry.detach_forwarders(&part_ids)
        };
        for handle in cancelled {
            handle.cancel();
        }
        self.cancel_reconciler(crawl_id);
        UnregisterOutcome::Deleted
    }

    fn detach_matching_start_forwarder(
        registry: &mut CrawlRegistry,
        part_run_id: &RunId,
        handle: &Arc<ForwarderHandle>,
        ticket: Option<&StartTicket>,
    ) -> Option<Arc<ForwarderHandle>> {
        let entry_attached = registry
            .prepared
            .get(part_run_id)
            .filter(|entry| entry.gate.matches_ticket(ticket))
            .and_then(|entry| entry.attached.clone());
        let matches = registry
            .active_forwarders
            .get(part_run_id)
            .is_some_and(|entry| {
                Arc::ptr_eq(&entry.handle, handle)
                    || entry_attached
                        .as_ref()
                        .is_some_and(|attached| Arc::ptr_eq(&entry.handle, attached))
                    || (ticket.is_some()
                        && entry
                            .gate
                            .as_ref()
                            .is_some_and(|gate| gate.matches_ticket(ticket)))
            });
        if matches {
            registry.remove_forwarder(part_run_id)
        } else {
            None
        }
    }

    pub(super) fn cleanup_failed_partition_start(
        &self,
        part_run_id: &RunId,
        failed_handle: &Arc<ForwarderHandle>,
        failed_ticket: Option<&StartTicket>,
        inserted_held_domains: &[(String, u64)],
    ) {
        let detached = {
            let mut registry = self.registry.write();
            let detached = Self::detach_matching_start_forwarder(
                &mut registry,
                part_run_id,
                failed_handle,
                failed_ticket,
            );
            if !inserted_held_domains.is_empty() {
                registry
                    .handoffs
                    .remove_unmodified_incoming_holds(part_run_id, inserted_held_domains);
            }
            detached
        };
        if let Some(current) = detached {
            current.cancel();
        } else {
            failed_handle.cancel();
        }
    }

    pub(super) fn prune_ended_start_forwarder(
        &self,
        part_run_id: &RunId,
        attached_handle: &Arc<ForwarderHandle>,
        ticket: Option<&StartTicket>,
    ) {
        let detached = {
            let mut registry = self.registry.write();
            Self::detach_matching_start_forwarder(
                &mut registry,
                part_run_id,
                attached_handle,
                ticket,
            )
        };
        if let Some(current) = detached {
            current.cancel();
        } else {
            attached_handle.cancel();
        }
    }

    fn sync_registry_indexes(registry: &mut CrawlRegistry, record: &PartitionedCrawlRecord) {
        if !record.known_domains.is_empty() {
            let set = registry
                .known_domains
                .entry(record.crawl_id.clone())
                .or_default();
            for domain in &record.known_domains {
                if set.len() >= MAX_KNOWN_DOMAINS_PER_CRAWL {
                    break;
                }
                set.insert(domain.clone());
            }
        }
        let dk = (!record.domain_keys.is_empty())
            .then(|| Arc::new(DomainKeys::new(record.domain_keys.clone())));
        for slot in &record.map.slots {
            registry.by_partition_run.insert(
                slot.run_id.clone(),
                (record.crawl_id.clone(), slot.partition),
            );
            if let Some(ref dk) = dk {
                let CrawlRegistry {
                    domain_keys,
                    by_partition_run,
                    ..
                } = &mut *registry;
                CrawlRegistry::bound_partition_run_map(domain_keys, by_partition_run, &slot.run_id);
                domain_keys
                    .entry(slot.run_id.clone())
                    .or_insert_with(|| Arc::clone(dk));
            }
        }
    }

    fn merge_departed(
        target: &mut Vec<crate::store::ArchivedPartition>,
        incoming: Vec<crate::store::ArchivedPartition>,
    ) {
        for entry in incoming {
            if let Some(existing) = target.iter_mut().find(|e| e.run_id == entry.run_id) {
                *existing = entry;
            } else {
                target.push(entry);
            }
        }
    }

    fn advance_live_map(live_map: Option<Arc<RwLock<Arc<PartitionMap>>>>, new_map: PartitionMap) {
        if let Some(handle) = live_map {
            let mut slot = handle.write();
            if new_map.map_epoch > slot.map_epoch {
                *slot = Arc::new(new_map);
            }
        }
    }

    fn merge_crawl_record(existing: &mut PartitionedCrawlRecord, record: PartitionedCrawlRecord) {
        if record.start_token.as_deref() == Some(SUPERSEDED_START_TOKEN)
            && existing.map.map_epoch == 1
        {
            existing.start_token = Some(SUPERSEDED_START_TOKEN.to_owned());
        }
        if record.map.map_epoch > existing.map.map_epoch {
            existing.map = record.map;
        }
        if existing.start_params.is_none() {
            existing.start_params = record.start_params;
        }
        if existing.report_domain_bytes.is_none()
            || record.report_budget_revision > existing.report_budget_revision
        {
            existing.report_domain_bytes = record.report_domain_bytes;
            existing.report_budget_revision = record.report_budget_revision;
        }
        if existing.domain_keys.is_empty() && !record.domain_keys.is_empty() {
            existing.domain_keys = record.domain_keys;
        }
        for domain in record.known_domains {
            if existing.known_domains.len() >= MAX_KNOWN_DOMAINS_PER_CRAWL {
                break;
            }
            existing.known_domains.insert(domain);
        }
        Self::merge_departed(&mut existing.departed, record.departed);
        balance::merge_forwarding(
            existing,
            record.incomplete_forwards,
            record.forwarding_settlements,
            ForwardingUpdate::Confirmed,
        );
    }

    pub(super) fn cache_record(&self, record: PartitionedCrawlRecord) -> PartitionedCrawlRecord {
        let mut now = self.monotonic_now();
        let mut protected: Option<BTreeSet<RunId>> = None;
        let (merged, live_map, _evicted_forwarders) = loop {
            let mut registry = self.registry.write();
            let needs_eviction = !registry.known.contains_key(&record.crawl_id)
                && registry.known.len() >= MAX_KNOWN_CRAWLS;
            if needs_eviction && protected.is_none() {
                drop(registry);
                protected = Some(self.active_protected_crawls());
                now = self.monotonic_now();
                continue;
            }
            let evicted_forwarders = match protected.as_ref() {
                Some(protected) => {
                    registry.evict_oldest_known_if_full(&record.crawl_id, protected, now)
                }
                None => Vec::new(),
            };
            let live_map = registry.live_maps.get(&record.crawl_id).cloned();
            let updated = if let Some(existing) = registry.known.get_mut(&record.crawl_id) {
                Self::merge_crawl_record(existing, record);
                existing.clone()
            } else {
                let mut record = record;
                balance::trim_record_forwarding(&mut record);
                registry
                    .known
                    .insert(record.crawl_id.clone(), record.clone());
                record
            };
            Self::sync_registry_indexes(&mut registry, &updated);
            break (updated, live_map, evicted_forwarders);
        };
        Self::advance_live_map(live_map, merged.map.clone());
        merged
    }

    pub(super) async fn commit_registration(
        self: &Arc<Self>,
        record: PartitionedCrawlRecord,
        local_member: Option<String>,
        force_committed: bool,
    ) -> Result<(bool, PartitionedCrawlRecord), CallError> {
        let store = self.bound_store()?;
        let crawl_id = record.crawl_id.clone();
        let publisher = Arc::clone(self);
        store::change_record(
            &store,
            crawl_id,
            move |current, _pending, attempts, _receipts| {
                let Some(existing) = current else {
                    let mut record = record;
                    balance::trim_record_forwarding(&mut record);
                    *attempts = if force_committed
                        || record.map.map_epoch != 1
                        || record.start_token.as_deref() == Some(SUPERSEDED_START_TOKEN)
                    {
                        RegistrationAttempts::Committed
                    } else {
                        RegistrationAttempts::Single
                    };
                    return Ok::<_, CallError>((false, record));
                };
                let same_single = !force_committed
                    && *attempts == RegistrationAttempts::Single
                    && existing.map.map_epoch == 1
                    && record.map.map_epoch == 1
                    && existing.created_at == record.created_at
                    && existing.start_token == record.start_token
                    && existing.start_token.as_deref() != Some(SUPERSEDED_START_TOKEN);
                let existed = !same_single;
                let incoming_attempt = StartAttempt::of(&record);
                let incoming_is_superseded =
                    record.start_token.as_deref() == Some(SUPERSEDED_START_TOKEN);
                let existing_is_superseded =
                    existing.start_token.as_deref() == Some(SUPERSEDED_START_TOKEN);
                let mut merged = existing.clone();
                Self::merge_crawl_record(&mut merged, record);
                if same_single {
                    // Idempotent self-retry of sole active attempt keeps Single.
                } else if force_committed || merged.map.map_epoch > 1 || incoming_is_superseded {
                    *attempts = RegistrationAttempts::Committed;
                    if merged.map.map_epoch == 1 {
                        merged.start_token = Some(SUPERSEDED_START_TOKEN.to_owned());
                    }
                } else {
                    match attempts {
                        RegistrationAttempts::Single => {
                            if existing_is_superseded {
                                *attempts = RegistrationAttempts::Committed;
                            } else {
                                *attempts = RegistrationAttempts::Multiple(vec![
                                    StartAttempt::of(existing),
                                    incoming_attempt,
                                ]);
                            }
                        }
                        RegistrationAttempts::Multiple(list) => {
                            if !list.contains(&incoming_attempt) {
                                list.push(incoming_attempt);
                                if list.len() > MAX_START_ATTEMPTS {
                                    *attempts = RegistrationAttempts::Committed;
                                }
                            }
                        }
                        RegistrationAttempts::Committed => {}
                    }
                    merged.start_token = Some(SUPERSEDED_START_TOKEN.to_owned());
                }
                Ok((existed, merged))
            },
            move |existed, merged, _pending| {
                let cached = publisher.cache_record(merged);
                if !existed && cached.map.map_epoch == 1 && cached.departed.is_empty() {
                    publisher.record_pending_partition_starts(&cached, local_member.as_deref());
                }
                (existed, cached)
            },
        )
        .await
        .map_err(|error| store_error(&error))?
    }

    /// Evaluate changes against the latest committed epoch. Install all
    /// incoming holds before exposing that epoch, even on cancellation.
    async fn commit_record<R: Send + 'static>(
        self: &Arc<Self>,
        crawl_id: &RunId,
        kind: RecordChange,
        change: impl FnOnce(
            Option<PartitionedCrawlRecord>,
            &mut PendingRebalance,
        ) -> Result<(R, PartitionedCrawlRecord), CallError>
        + Send
        + 'static,
        fence: impl FnOnce(
            &PartitionedCrawlRecord,
            Option<&store::PendingPublication>,
        ) -> Option<Incoming>
        + Send
        + 'static,
    ) -> Result<(R, PartitionedCrawlRecord), CallError> {
        let publisher = Arc::clone(self);
        let publish = move |(result, incoming): (R, Option<Incoming>),
                            record: PartitionedCrawlRecord,
                            pending: PendingRebalance| {
            let ack =
                incoming.and_then(|incoming| incoming.install(&publisher, record.map.map_epoch));
            publisher.cache_rebalance(&record.crawl_id, pending);
            (result, publisher.cache_record(record), ack)
        };
        let store = self.bound_store()?;
        let state = Arc::clone(self);
        let id = crawl_id.clone();
        let (result, record, ack) = store::change_record(
            &store,
            id.clone(),
            move |stored, pending, attempts, receipts| {
                let latest = match kind {
                    RecordChange::Metadata => stored.cloned(),
                    RecordChange::Assignment => state
                        .get_known(&id)
                        .filter(|live| {
                            stored.is_none_or(|disk| live.map.map_epoch > disk.map.map_epoch)
                        })
                        .or_else(|| stored.cloned()),
                };
                let (result, record) = change(latest, pending)?;
                if matches!(kind, RecordChange::Metadata) {
                    *attempts = RegistrationAttempts::Committed;
                }
                let mut incoming = fence(&record, pending.publication.as_ref());
                if let Some(hold) = &mut incoming {
                    receipts
                        .retain_unconfirmed(&id, &hold.target, hold.epoch, &mut hold.domains)
                        .map_err(|error| store_error(&error))?;
                }
                Ok::<_, CallError>(((result, incoming), record))
            },
            publish,
        )
        .await
        .map_err(|error| store_error(&error))??;
        if let Some(ack) = ack {
            ack.await?;
        }
        Ok((result, record))
    }

    /// Another coordinator can acknowledge a notice through the same file
    /// without updating this registry. Only the durable row settles it.
    pub(super) async fn committed_record(
        &self,
        id: &RunId,
    ) -> Result<PartitionedCrawlRecord, CallError> {
        store::load_record(&self.bound_store()?, id)
            .await
            .map_err(|error| store_error(&error))?
            .ok_or_else(|| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("unknown Partitioned crawl `{id}`"),
                )
            })
    }

    pub(super) async fn commit_known_record<R: Send + 'static>(
        self: &Arc<Self>,
        crawl_id: &RunId,
        change: impl FnOnce(&mut PartitionedCrawlRecord, &mut PendingRebalance) -> R + Send + 'static,
    ) -> Result<(R, PartitionedCrawlRecord), CallError> {
        let id = crawl_id.clone();
        self.commit_record(
            crawl_id,
            RecordChange::Metadata,
            move |current, pending| {
                let mut record = current.ok_or_else(|| {
                    CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!("unknown Partitioned crawl `{id}`"),
                    )
                })?;
                let result = change(&mut record, pending);
                Ok((result, record))
            },
            |_, _| None,
        )
        .await
    }

    /// The Lead may itself own a surviving Partition. In that case the
    /// local callback must fence it before the first peer sees the map.
    pub(super) async fn change_assignment<R: Send + 'static>(
        self: &Arc<Self>,
        crawl_id: &RunId,
        change: impl FnOnce(
            &mut PartitionedCrawlRecord,
            &mut BTreeMap<String, store::PublicationSource>,
            &mut BTreeSet<String>,
        ) -> R
        + Send
        + 'static,
    ) -> Result<(R, PartitionedCrawlRecord), CallError> {
        let local = self.peer().and_then(|peer| {
            self.get_known(crawl_id)?
                .map
                .slots
                .into_iter()
                .find(|slot| slot.member == peer.member_name())
        });
        let reserved = match &local {
            Some(slot) => self.runtime.reserve_incoming_hold(&slot.run_id).await?,
            None => None,
        };
        let id = crawl_id.clone();
        self.commit_record(
            crawl_id,
            RecordChange::Assignment,
            move |current, pending| {
                let mut record = current.ok_or_else(|| {
                    CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!("unknown Partitioned crawl `{id}`"),
                    )
                })?;
                let epoch = record.map.map_epoch;
                let outstanding = pending.publication.is_some();
                let mut sources = pending
                    .publication
                    .take()
                    .map(|item| item.sources)
                    .unwrap_or_default();
                let result = change(&mut record, &mut sources, &mut pending.deferred);
                if outstanding || record.map.map_epoch != epoch {
                    // An unacknowledged addition cannot have started a drain.
                    // If its target left and the exact source now owns the
                    // domain again, neither the Lead nor a peer must fence it.
                    sources.retain(|domain, source| {
                        let owner = record.map.owner_of(domain);
                        source.member != owner.member
                            || source.drain.as_ref().is_none_or(|(partition, run)| {
                                *partition != owner.partition || run != &owner.run_id
                            })
                    });
                    let drains = sources
                        .values()
                        .filter(|source| source.drain.is_some())
                        .count();
                    if pending.domains.len() + drains > MAX_KNOWN_DOMAINS_PER_CRAWL {
                        return Err(CallError::protocol(
                            ProtocolFailure::InternalError,
                            format!(
                                "too many unconfirmed domain transfers for Partitioned crawl `{id}`"
                            ),
                        ));
                    }
                    pending.publication = Some(store::PendingPublication {
                        epoch: record.map.map_epoch,
                        sources,
                    });
                }
                Ok((result, record))
            },
            move |record, pending| {
                let target = local?.run_id;
                let domains = pending?
                    .sources
                    .iter()
                    .filter(|(domain, _)| record.map.owner_of(domain).run_id == target)
                    .map(|(domain, source)| (domain.clone(), Some(source.member.clone())))
                    .collect();
                Some(Incoming {
                    target,
                    reserved,
                    domains,
                    epoch: record.map.map_epoch,
                })
            },
        )
        .await
    }

    /// Reject conflicting same-epoch publications and acknowledge stale
    /// requests with the current epoch (#4501).
    pub(super) async fn apply_published_map(
        self: &Arc<Self>,
        crawl_id: &RunId,
        map: PartitionMap,
        incoming: Option<Incoming>,
    ) -> Result<u64, CallError> {
        let created_at = epoch_millis(self.clock().unwrap_or_else(Clock::system).wall());
        let id = crawl_id.clone();
        let ((), updated) = self.commit_record(crawl_id, RecordChange::Assignment, move |current, _| {
            let record = if let Some(mut existing) = current {
                if map.map_epoch == existing.map.map_epoch && map != existing.map {
                    return Err(CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!(
                            "conflicting `partition.publish_map` at duplicate epoch {} for crawl `{id}`",
                            map.map_epoch
                        ),
                    ));
                }
                if map.map_epoch > existing.map.map_epoch {
                    existing.map = map;
                }
                existing
            } else {
                PartitionedCrawlRecord::from_map(id, map, created_at)
            };
            Ok(((), record))
        }, move |_, _| incoming).await?;
        Ok(updated.map.map_epoch)
    }

    pub(super) fn get_known(&self, crawl_id: &RunId) -> Option<PartitionedCrawlRecord> {
        self.registry.read().known.get(crawl_id).cloned()
    }

    pub(super) fn partition_of(
        &self,
        partition_run_id: &RunId,
    ) -> Option<(PartitionedCrawlRecord, u32)> {
        let registry = self.registry.read();
        let (crawl_id, idx) = registry.by_partition_run.get(partition_run_id)?;
        registry
            .known
            .get(crawl_id)
            .cloned()
            .map(|record| (record, *idx))
    }

    pub(super) async fn unregister(
        self: &Arc<Self>,
        crawl_id: &RunId,
        guard: Option<&FailedStartGuard>,
    ) -> Result<UnregisterOutcome, CallError> {
        let store = self.bound_store()?;
        let state_for_acquire = Arc::clone(self);
        let id_for_acquire = crawl_id.clone();
        let expected_for_acquire = guard.cloned();
        let state_for_commit = Arc::clone(self);
        let id_for_commit = crawl_id.clone();
        let expected_for_commit = guard.cloned();
        store::remove_record(
            &store,
            crawl_id,
            guard,
            move |_stored| {
                let now = state_for_acquire.monotonic_now();
                let mut registry = state_for_acquire.registry.write();
                if let Some(expected) = expected_for_acquire.as_ref()
                    && !registry.allows_live_failed_start_removal(
                        &id_for_acquire,
                        expected.expected_start_token(),
                        now,
                    )
                {
                    return None;
                }
                registry.unregistering = Some(id_for_acquire.clone());
                Some(UnregisterLease {
                    registry: Arc::clone(&state_for_acquire.registry),
                    crawl_id: id_for_acquire,
                    armed: true,
                })
            },
            move |result, lease| match result {
                store::Removal::Changed => UnregisterOutcome::Protected,
                store::Removal::RetiredAttempt => UnregisterOutcome::RetiredAttempt,
                store::Removal::Deleted => {
                    let cancelled = {
                        let mut registry = state_for_commit.registry.write();
                        if let Some(mut lease) = lease {
                            lease.clear_locked(&mut registry);
                        }
                        if let Some(part_ids) = registry.remove_crawl(&id_for_commit, None) {
                            registry.detach_forwarders(&part_ids)
                        } else {
                            Vec::new()
                        }
                    };
                    for handle in cancelled {
                        handle.cancel();
                    }
                    state_for_commit.cancel_reconciler(&id_for_commit);
                    UnregisterOutcome::Deleted
                }
                store::Removal::Missing => {
                    if let Some(mut lease) = lease {
                        let mut registry = state_for_commit.registry.write();
                        lease.clear_locked(&mut registry);
                    }
                    state_for_commit
                        .remove_crawl_metadata(&id_for_commit, expected_for_commit.as_ref())
                }
            },
        )
        .await
        .map_err(|error| store_error(&error))
    }

    pub(super) async fn activate_installed_domain(
        &self,
        key: &ActivatedHandoffKey,
    ) -> Result<bool, CallError> {
        let run_id = &key.target_run_id;
        match self
            .runtime
            .activate_domain(run_id, key.domain_key.clone())
            .await
        {
            Ok(()) => {}
            Err(error) if error.code() == RUN_NOT_FOUND.name => {
                // A pause between install and activation leaves a durable
                // hold. Only an ended Run's verified offline install is safe.
                if !self.registry.read().handoffs.is_offline_installed(key) {
                    return Ok(false);
                }
            }
            Err(error) => return Err(error),
        }
        self.registry
            .write()
            .handoffs
            .clear_fences(run_id, &key.domain_key, Some(key.map_epoch));
        Ok(true)
    }

    fn sweep_expired_prepared(
        prepared: &mut BTreeMap<RunId, MemberStart>,
        now: tokio::time::Instant,
    ) {
        prepared.retain(|_, entry| entry.gate.retain_in_prepared(now));
    }

    fn sweep_expired_pending_partition_starts(
        pending: &mut BTreeMap<RunId, PendingPartitionStart>,
        now: tokio::time::Instant,
    ) {
        pending.retain(|_, entry| entry.expires_at > now);
    }

    pub(super) fn record_pending_partition_starts(
        &self,
        record: &PartitionedCrawlRecord,
        local_member: Option<&str>,
    ) {
        let has_matching_slot = match local_member {
            Some(member) => record.map.slots.iter().any(|slot| slot.member == member),
            None => !record.map.slots.is_empty(),
        };
        if !has_matching_slot {
            return;
        }
        let now = self.monotonic_now();
        let expires_at = now + PENDING_PARTITION_START_TTL;
        let mut registry = self.registry.write();
        Self::sweep_expired_pending_partition_starts(&mut registry.pending_partition_starts, now);
        for slot in &record.map.slots {
            if let Some(member) = local_member
                && slot.member != member
            {
                continue;
            }
            if !registry.pending_partition_starts.contains_key(&slot.run_id)
                && registry.pending_partition_starts.len() >= MAX_PARTITION_RUN_ENTRIES
            {
                let Some(victim) = registry
                    .pending_partition_starts
                    .iter()
                    .min_by(|(id_a, a), (id_b, b)| {
                        a.expires_at.cmp(&b.expires_at).then_with(|| id_a.cmp(id_b))
                    })
                    .map(|(run_id, _)| run_id.clone())
                else {
                    break;
                };
                registry.pending_partition_starts.remove(&victim);
            }
            registry.pending_partition_starts.insert(
                slot.run_id.clone(),
                PendingPartitionStart {
                    crawl_id: record.crawl_id.clone(),
                    member: slot.member.clone(),
                    expires_at,
                },
            );
        }
    }

    pub(super) fn has_pending_partition_start(&self, run_id: &RunId, local_member: &str) -> bool {
        if self.registry.read().pending_partition_starts.is_empty() {
            return false;
        }
        let now = self.monotonic_now();
        let mut registry = self.registry.write();
        Self::sweep_expired_pending_partition_starts(&mut registry.pending_partition_starts, now);
        registry
            .pending_partition_starts
            .get(run_id)
            .is_some_and(|entry| entry.member == local_member)
    }

    pub(super) fn has_prepared_ticket(&self, run_id: &RunId, ticket: Option<&StartTicket>) -> bool {
        self.registry
            .read()
            .prepared
            .get(run_id)
            .is_some_and(|entry| entry.gate.matches_ticket(ticket))
    }

    pub(super) fn is_partition_opening_or_unregistering(&self, run_id: &RunId) -> bool {
        let registry = self.registry.read();
        if registry
            .prepared
            .get(run_id)
            .is_some_and(|entry| entry.gate.is_opening())
        {
            return true;
        }
        let Some(unregistering) = registry.unregistering.as_ref() else {
            return false;
        };
        if unregistering == run_id {
            return true;
        }
        registry
            .by_partition_run
            .get(run_id)
            .is_some_and(|(crawl_id, _)| crawl_id == unregistering)
    }

    // A folder read can race a complete open. Only replace the admitted
    // ticket observed before that read, never one published in the meantime.
    pub(super) fn admitted_ticket(&self, id: &RunId) -> Option<StartTicket> {
        let registry = self.registry.read();
        registry
            .prepared
            .get(id)
            .and_then(|entry| entry.gate.admitted_ticket())
    }

    pub(super) fn insert_prepared(
        &self,
        prepared: PreparedPartition,
        admission: Option<StartTicket>,
        previous: Option<&StartTicket>,
    ) -> Result<(), CallError> {
        let now = self.monotonic_now();
        let expires_at = now + PREPARED_TTL;
        let mut registry = self.registry.write();
        if registry.unregistering.as_ref() == Some(&prepared.crawl_id) {
            return Err(start_conflict(
                prepared.run_id,
                "Partitioned crawl is unregistering",
            ));
        }
        Self::sweep_expired_prepared(&mut registry.prepared, now);
        if let Some(existing) = registry.prepared.get(&prepared.run_id) {
            // Retransmission never changes the seeds or extends the first deadline.
            if admission.is_some() && existing.gate.matches_ticket(admission.as_ref()) {
                return Ok(());
            }
            if !existing.gate.can_be_replaced(admission.is_some(), previous) {
                return Err(start_conflict(
                    prepared.run_id,
                    "Partition is already prepared",
                ));
            }
        } else if registry.prepared.len() >= MAX_PREPARED_ENTRIES {
            // Completed decisions must never occupy an active preparation's place.
            registry
                .prepared
                .retain(|_, entry| !entry.gate.is_released());
        }
        if !registry.prepared.contains_key(&prepared.run_id)
            && registry.prepared.len() >= MAX_PREPARED_ENTRIES
        {
            return Err(CallError::new(
                &RUN_BUSY,
                format!(
                    "Partition preparation queue is full ({MAX_PREPARED_ENTRIES} pending); retry once in-flight Partition starts complete"
                ),
                &RunDetails {
                    run_id: prepared.run_id,
                    path: None,
                },
            ));
        }
        let run_id = prepared.run_id.clone();
        let gate = PartitionStartGate::new(prepared, admission, expires_at);
        registry.prepared.insert(
            run_id,
            MemberStart {
                gate,
                attached: None,
            },
        );
        Ok(())
    }

    pub(super) fn release_start(&self, run_id: &RunId, ticket: &StartTicket) -> bool {
        let now = self.monotonic_now();
        let gate = {
            let registry = self.registry.read();
            registry.prepared.get(run_id).map(|e| Arc::clone(&e.gate))
        };
        gate.is_some_and(|gate| gate.release(ticket, now))
    }

    pub(super) fn take_prepared(
        &self,
        run_id: &RunId,
        token: Option<&str>,
    ) -> Option<(PreparedPartition, Option<StartTicket>, OpeningPartition)> {
        if self.registry.read().prepared.is_empty() {
            return None;
        }
        let now = self.monotonic_now();
        let mut registry = self.registry.write();
        Self::sweep_expired_prepared(&mut registry.prepared, now);
        Self::sweep_expired_pending_partition_starts(&mut registry.pending_partition_starts, now);
        let CrawlRegistry {
            prepared,
            pending_partition_starts,
            unregistering,
            ..
        } = &mut *registry;
        let entry = prepared.get(run_id)?;
        if unregistering.as_ref() == Some(entry.gate.crawl_id()) || !entry.gate.matches_token(token)
        {
            return None;
        }
        let prepared_part = entry.gate.take_prepared()?;
        let gate = Arc::clone(&entry.gate);
        let admission = gate.ticket().cloned();
        pending_partition_starts.remove(run_id);
        Some((
            prepared_part,
            admission,
            OpeningPartition {
                registry: Arc::clone(&self.registry),
                gate,
                attached: None,
                settled: false,
            },
        ))
    }

    pub(super) fn remove_prepared(&self, run_id: &RunId, ticket: Option<&StartTicket>) -> bool {
        {
            let registry = self.registry.read();
            if registry.prepared.is_empty() && registry.pending_partition_starts.is_empty() {
                return false;
            }
        }
        let now = self.monotonic_now();
        let mut registry = self.registry.write();
        Self::sweep_expired_prepared(&mut registry.prepared, now);
        Self::sweep_expired_pending_partition_starts(&mut registry.pending_partition_starts, now);
        let CrawlRegistry {
            prepared,
            pending_partition_starts,
            ..
        } = &mut *registry;
        match prepared.get(run_id) {
            Some(entry) if !entry.gate.matches_ticket(ticket) => false,
            Some(entry) => match entry.gate.unprepare() {
                UnprepareOutcome::RemoveEntry => {
                    prepared.remove(run_id);
                    pending_partition_starts.remove(run_id);
                    true
                }
                UnprepareOutcome::KeepOpeningCancelled => {
                    pending_partition_starts.remove(run_id);
                    true
                }
                UnprepareOutcome::NotRemoved { remove_entry } => {
                    if remove_entry {
                        prepared.remove(run_id);
                    }
                    false
                }
            },
            None if ticket.is_some() => false,
            None => pending_partition_starts.remove(run_id).is_some(),
        }
    }

    pub(super) fn domain_keys_for(
        &self,
        record: &PartitionedCrawlRecord,
        run_id: &RunId,
        settings: &Map<String, Value>,
    ) -> Arc<DomainKeys> {
        if let Some(map) = settings
            .get("crawl")
            .and_then(|c| c.get("domain_keys"))
            .and_then(Value::as_object)
        {
            let mut overrides = record.domain_keys.clone();
            for (host, key) in map {
                if let Some(key_str) = key.as_str() {
                    overrides.insert(host.clone(), key_str.to_owned());
                }
            }
            let resolved = Arc::new(DomainKeys::new(overrides));
            self.set_domain_keys(run_id.clone(), Arc::clone(&resolved));
            return resolved;
        }
        if let Some(cached) = self.registry.read().domain_keys.get(run_id).cloned() {
            return cached;
        }
        if !record.domain_keys.is_empty() {
            let resolved = Arc::new(DomainKeys::new(record.domain_keys.clone()));
            self.set_domain_keys(run_id.clone(), Arc::clone(&resolved));
            return resolved;
        }
        Arc::new(DomainKeys::default())
    }

    pub(super) fn set_domain_keys(&self, run_id: RunId, domain_keys: Arc<DomainKeys>) {
        let mut registry = self.registry.write();
        let CrawlRegistry {
            domain_keys: map,
            by_partition_run,
            ..
        } = &mut *registry;
        CrawlRegistry::bound_partition_run_map(map, by_partition_run, &run_id);
        map.insert(run_id, domain_keys);
    }

    pub(super) fn set_run_folder(&self, run_id: RunId, folder: PathBuf) {
        let mut registry = self.registry.write();
        let CrawlRegistry {
            run_folders,
            by_partition_run,
            ..
        } = &mut *registry;
        CrawlRegistry::bound_partition_run_map(run_folders, by_partition_run, &run_id);
        run_folders.insert(run_id, folder);
    }

    pub(super) fn run_folder(&self, run_id: &RunId) -> Option<PathBuf> {
        self.registry.read().run_folders.get(run_id).cloned()
    }

    pub(super) fn all_known_crawls(&self) -> Vec<PartitionedCrawlRecord> {
        self.registry.read().known.values().cloned().collect()
    }

    pub(super) fn local_partitions_for_member(&self, member: &str) -> Vec<(RunId, RunId, u32)> {
        let registry = self.registry.read();
        registry
            .by_partition_run
            .iter()
            .filter_map(|(part_run_id, (crawl_id, part_idx))| {
                let record = registry.known.get(crawl_id)?;
                let slot = record.map.slot(*part_idx)?;
                (slot.member == member).then(|| (crawl_id.clone(), part_run_id.clone(), *part_idx))
            })
            .collect()
    }

    pub(super) fn get_start_params(&self, crawl_id: &RunId) -> Option<CrawlStartParams> {
        self.registry
            .read()
            .known
            .get(crawl_id)
            .and_then(|record| record.start_params.clone())
    }

    pub(super) fn prepare_resume_partition(
        self: Arc<Self>,
        run_id: RunId,
        settings: &goodfetch_engine::settings::Resolved,
        purpose: ResumePurpose,
    ) -> Pin<Box<dyn Future<Output = Result<(), CallError>> + Send>> {
        let policy = ForwardDurabilityPolicy::from_resolved(settings);
        Box::pin(async move {
            self.hydrate().await?;
            let Some((crawl, index)) = self.partition_of(&run_id) else {
                return Ok(());
            };
            let slot = crawl
                .map
                .slot(index)
                .filter(|slot| {
                    slot.run_id == run_id
                        && self
                            .peer()
                            .is_some_and(|peer| peer.member_name() == slot.member)
                })
                .ok_or_else(|| {
                    CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        "the Partition has no local owner",
                    )
                })?;
            self.commit_report_budget(
                &crawl.crawl_id,
                policy.report_domain_bytes,
                Some(slot.clone()),
            )
            .await?;
            let (record, partition_idx) = self.partition_of(&run_id).unwrap_or((crawl, index));
            let durability = ForwardDurabilityPolicy {
                report_domain_bytes: report_domain_bytes_for_record(&record),
                ..policy
            };
            self.set_durability_policy(run_id.clone(), durability);
            if purpose == ResumePurpose::Standalone
                && let Some((peer, clock, task_starter)) = self.reconciler_handles()
            {
                let domain_keys = self.domain_keys_for(&record, &run_id, &Map::new());
                let run_folder = self.run_folder(&run_id).or_else(|| {
                    self.per_major()
                        .map(|pm| pm.join(RUNS).join(run_id.as_str()))
                });
                let map_handle = self.live_map_handle(&record.crawl_id, record.map);
                let _router = self.attach_forwarder_with_handles(
                    ForwarderTarget {
                        crawl_id: record.crawl_id,
                        local_partition: partition_idx,
                        local_run_id: run_id,
                        map: map_handle,
                        domain_keys,
                        run_folder,
                        durability,
                        delivery_deadline: DEFAULT_FORWARD_DELIVERY_DEADLINE,
                    },
                    peer,
                    clock,
                    task_starter,
                    &ForwarderFor::StandaloneResume,
                );
            }
            Ok(())
        })
    }
}

pub(super) fn store_error(error: &impl std::fmt::Display) -> CallError {
    CallError::protocol(ProtocolFailure::InternalError, error.to_string())
}
