//! Bounded, epoch-fenced domain-handoff state table for one Daemon
//! (ADRs 0054, 0060, and 0148; #4426, #4505, #4512, #5142).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use goodfetch_protocol::run::RunId;

use super::{MAX_HANDOFF_HISTORY_ENTRIES, MAX_KNOWN_CRAWLS, MAX_KNOWN_DOMAINS_PER_CRAWL};
use crate::handoff::FencedDomainMove;
use crate::rendezvous::{PartitionMap, PartitionSlot};
use crate::store::{
    ActivatedHandoffKey, PartitionedCrawlRecord, PendingPublication, PendingRebalance,
};

/// Source-side post-ack cleanup metadata for a single handoff batch.
#[derive(Clone)]
pub(super) enum SourceCleanup {
    Live,
    Ended {
        run_file: PathBuf,
        per_major: Option<PathBuf>,
        run_epoch: u64,
    },
}

/// Source-side identity of one outbound domain handoff so repeated
/// `partition.drain_domains` calls after a lost drain or activate reply stay
/// idempotent without re-fencing, re-exporting, or duplicating trace events
/// (#4512).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct OutboundHandoffKey {
    pub(super) source_run_id: RunId,
    pub(super) to_run_id: RunId,
    pub(super) domain_key: String,
    pub(super) map_epoch: u64,
}

/// Source-side progress for an outbound domain handoff (#4512).
#[derive(Clone)]
pub(super) enum OutboundHandoffPhase {
    /// `partition.handoff_domain` was acked by the destination and durable
    /// `__goodfetch_draining_out` (if live) was persisted on the source; only
    /// `partition.activate_domain` and source cleanup remain.
    PendingActivate {
        had_refetch_stops: bool,
        cleanup: SourceCleanup,
        transferred_areas: Vec<String>,
    },
    /// Destination activation and source cleanup both succeeded.
    Completed,
}

/// Unactivated source provenance accumulated across `held_incoming` fence
/// placements on `(partition_run_id, domain_key)` until the fence is lifted
/// or activated (#4512).
#[derive(Clone, Debug, PartialEq, Eq)]
enum FenceSourceProvenance {
    /// Every still-unactivated fence placement came from this single member.
    Single(String),
    /// At least one still-unactivated fence placement had an unknown source
    /// (`None`) or multiple distinct members placed unactivated fences.
    MultipleOrUnknown,
}

impl FenceSourceProvenance {
    fn from_option(from_member: Option<String>) -> Self {
        match from_member {
            Some(member) => Self::Single(member),
            None => Self::MultipleOrUnknown,
        }
    }

    fn merge(&mut self, incoming: Option<String>) {
        match (&*self, incoming) {
            (Self::Single(existing), Some(member)) if *existing == member => {}
            _ => *self = Self::MultipleOrUnknown,
        }
    }

    fn is_sole_member(&self, member: &str) -> bool {
        matches!(self, Self::Single(sole) if sole == member)
    }
}

/// Tracked `held_incoming` fence metadata for `(partition_run_id, domain_key)`
/// so delayed activations, older-epoch drained-source cleanups, and unacked
/// withdrawn-target reconciliations never lift a newer epoch's or different
/// source's `held_incoming` fence (#4512).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HeldIncomingFence {
    map_epoch: u64,
    earliest_epoch: u64,
    sources: FenceSourceProvenance,
    snapshot_installed_epoch: Option<u64>,
    revision: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct DomainFenceEntry {
    held_incoming: Option<HeldIncomingFence>,
    draining_out_epoch: Option<u64>,
}

impl DomainFenceEntry {
    fn is_empty(&self) -> bool {
        self.held_incoming.is_none() && self.draining_out_epoch.is_none()
    }

    fn highest_epoch(&self) -> u64 {
        self.held_incoming
            .as_ref()
            .map(|fence| fence.map_epoch)
            .into_iter()
            .chain(self.draining_out_epoch)
            .max()
            .unwrap_or(0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ReceiverReceipt {
    acked: bool,
    offline_installed: bool,
    activated: bool,
}

impl ReceiverReceipt {
    fn is_empty(self) -> bool {
        !self.acked && !self.offline_installed && !self.activated
    }
}

#[derive(Default)]
struct CrawlHandoffQueue {
    /// Domain handoffs already fenced during `on_removal_drain` so a later
    /// `runs adopt` emits `adopt_handoff` directly without duplicating
    /// `fence_domain` (ADRs 0054 and 0060).
    fenced_removals: BTreeSet<FencedDomainMove>,
    /// Unconfirmed member-addition domain handoffs awaiting Lead reconciliation
    /// (#4512).
    pending_rebalance: PendingRebalance,
    /// Unconfirmed ended-owner forwarding reroute handoffs keyed by
    /// `domain_key` -> `(ended_slot, target_slot, map_epoch)` so retries finish
    /// draining seen fingerprints + ADR 0052 refetch stops before exposing
    /// `target_slot` (#4478).
    pending_ended_owners: BTreeMap<String, (PartitionSlot, PartitionSlot, u64)>,
}

impl CrawlHandoffQueue {
    fn is_empty(&self) -> bool {
        self.fenced_removals.is_empty()
            && self.pending_rebalance.is_empty()
            && self.pending_ended_owners.is_empty()
    }

    fn protects_crawl(&self) -> bool {
        !self.pending_rebalance.is_empty() || !self.pending_ended_owners.is_empty()
    }
}

/// Unified, bounded, epoch-fenced domain-handoff state for one Daemon.
///
/// Replaces the nine former `CrawlRegistry` handoff maps/sets behind one
/// cohesive interface so epoch-fence checks, receiver receipts, outbound
/// handoff phases, crawl-scoped rebalance/removal queues, bounded eviction,
/// and whole-crawl removal stay consistent in one place (#5142).
#[derive(Default)]
pub(super) struct DomainHandoffTable {
    /// Per-`(partition_run_id, domain_key)` active incoming holds and
    /// draining-out epochs, bounded by [`MAX_HANDOFF_HISTORY_ENTRIES`].
    domain_fences: BTreeMap<(RunId, String), DomainFenceEntry>,
    /// Source-scoped receiver receipts (`acked`, `offline_installed`,
    /// `activated`), bounded by [`MAX_HANDOFF_HISTORY_ENTRIES`].
    receipts: BTreeMap<ActivatedHandoffKey, ReceiverReceipt>,
    /// Source-side outbound handoff phases, bounded by
    /// [`MAX_HANDOFF_HISTORY_ENTRIES`].
    outbound: BTreeMap<OutboundHandoffKey, OutboundHandoffPhase>,
    /// Crawl-scoped removal fences, pending member-addition rebalances, and
    /// pending ended-owner reroutes, bounded by [`MAX_KNOWN_CRAWLS`],
    /// [`MAX_KNOWN_DOMAINS_PER_CRAWL`], and [`MAX_HANDOFF_HISTORY_ENTRIES`].
    crawl_queues: BTreeMap<RunId, CrawlHandoffQueue>,
    /// Strictly increasing sequence stamped on every `HeldIncomingFence`
    /// insert or update so failed-start cleanup removes an initial hold only
    /// if no concurrent `PublishMap` or handoff touched it.
    fence_seq: u64,
}

impl DomainHandoffTable {
    pub(super) fn record_incoming_hold(
        &mut self,
        run_id: &RunId,
        map_epoch: u64,
        domains: impl IntoIterator<Item = (String, Option<String>)>,
        snapshot_installed: bool,
        by_partition_run: &BTreeMap<RunId, (RunId, u32)>,
    ) -> Vec<(String, u64)> {
        let mut inserted = Vec::new();
        self.fence_seq = self.fence_seq.wrapping_add(1);
        let revision = self.fence_seq;
        for (domain_key, from_member) in domains {
            let key = (run_id.clone(), domain_key.clone());
            let is_new_hold = self
                .domain_fences
                .get(&key)
                .is_none_or(|entry| entry.held_incoming.is_none());
            if !self.domain_fences.contains_key(&key) {
                self.bound_domain_fences(by_partition_run);
            }
            let snapshot_installed_epoch = snapshot_installed.then_some(map_epoch);
            let entry = self.domain_fences.entry(key).or_default();
            match &mut entry.held_incoming {
                Some(existing) => {
                    existing.map_epoch = existing.map_epoch.max(map_epoch);
                    existing.earliest_epoch = existing.earliest_epoch.min(map_epoch);
                    if let Some(installed_epoch) = snapshot_installed_epoch {
                        existing.snapshot_installed_epoch = Some(
                            existing
                                .snapshot_installed_epoch
                                .map_or(installed_epoch, |prev| prev.max(installed_epoch)),
                        );
                    }
                    existing.sources.merge(from_member);
                    existing.revision = revision;
                }
                None => {
                    entry.held_incoming = Some(HeldIncomingFence {
                        map_epoch,
                        earliest_epoch: map_epoch,
                        sources: FenceSourceProvenance::from_option(from_member),
                        snapshot_installed_epoch,
                        revision,
                    });
                }
            }
            if is_new_hold {
                inserted.push((domain_key, revision));
            }
        }
        inserted
    }

    pub(super) fn remove_unmodified_incoming_holds(
        &mut self,
        part_run_id: &RunId,
        inserted_held_domains: &[(String, u64)],
    ) {
        for (domain, inserted_revision) in inserted_held_domains {
            let key = (part_run_id.clone(), domain.clone());
            let mut remove_entry = false;
            if let Some(entry) = self.domain_fences.get_mut(&key)
                && entry
                    .held_incoming
                    .as_ref()
                    .is_some_and(|fence| fence.revision == *inserted_revision)
            {
                entry.held_incoming = None;
                remove_entry = entry.is_empty();
            }
            if remove_entry {
                self.domain_fences.remove(&key);
            }
        }
    }

    pub(super) fn has_newer_held_incoming(
        &self,
        run_id: &RunId,
        domain_key: &str,
        map_epoch: u64,
    ) -> bool {
        self.domain_fences
            .get(&(run_id.clone(), domain_key.to_owned()))
            .and_then(|entry| entry.held_incoming.as_ref())
            .is_some_and(|fence| fence.map_epoch > map_epoch)
    }

    pub(super) fn clear_held_incoming(
        &mut self,
        run_id: &RunId,
        domain_key: &str,
        max_epoch: Option<u64>,
    ) {
        let key = (run_id.clone(), domain_key.to_owned());
        let mut remove_entry = false;
        if let Some(entry) = self.domain_fences.get_mut(&key)
            && entry
                .held_incoming
                .as_ref()
                .is_some_and(|fence| max_epoch.is_none_or(|limit| fence.map_epoch <= limit))
        {
            entry.held_incoming = None;
            remove_entry = entry.is_empty();
        }
        if remove_entry {
            self.domain_fences.remove(&key);
        }
    }

    pub(super) fn record_draining_out(
        &mut self,
        run_id: &RunId,
        map_epoch: u64,
        domains: impl IntoIterator<Item = String>,
        by_partition_run: &BTreeMap<RunId, (RunId, u32)>,
    ) {
        for domain_key in domains {
            let key = (run_id.clone(), domain_key);
            if !self.domain_fences.contains_key(&key) {
                self.bound_domain_fences(by_partition_run);
            }
            let entry = self.domain_fences.entry(key).or_default();
            entry.draining_out_epoch = Some(
                entry
                    .draining_out_epoch
                    .map_or(map_epoch, |prev| prev.max(map_epoch)),
            );
        }
    }

    pub(super) fn has_newer_draining_out(
        &self,
        run_id: &RunId,
        domain_key: &str,
        map_epoch: u64,
    ) -> bool {
        self.domain_fences
            .get(&(run_id.clone(), domain_key.to_owned()))
            .and_then(|entry| entry.draining_out_epoch)
            .is_some_and(|draining_epoch| draining_epoch > map_epoch)
    }

    pub(super) fn clear_draining_out(
        &mut self,
        run_id: &RunId,
        domain_key: &str,
        max_epoch: Option<u64>,
    ) {
        let key = (run_id.clone(), domain_key.to_owned());
        let mut remove_entry = false;
        if let Some(entry) = self.domain_fences.get_mut(&key)
            && entry
                .draining_out_epoch
                .is_some_and(|epoch| max_epoch.is_none_or(|limit| epoch <= limit))
        {
            entry.draining_out_epoch = None;
            remove_entry = entry.is_empty();
        }
        if remove_entry {
            self.domain_fences.remove(&key);
        }
    }

    pub(super) fn clear_fences(
        &mut self,
        run_id: &RunId,
        domain_key: &str,
        max_epoch: Option<u64>,
    ) {
        let key = (run_id.clone(), domain_key.to_owned());
        let mut remove_entry = false;
        if let Some(entry) = self.domain_fences.get_mut(&key) {
            if entry
                .held_incoming
                .as_ref()
                .is_some_and(|fence| max_epoch.is_none_or(|limit| fence.map_epoch <= limit))
            {
                entry.held_incoming = None;
            }
            if entry
                .draining_out_epoch
                .is_some_and(|epoch| max_epoch.is_none_or(|limit| epoch <= limit))
            {
                entry.draining_out_epoch = None;
            }
            remove_entry = entry.is_empty();
        }
        if remove_entry {
            self.domain_fences.remove(&key);
        }
    }

    /// Returns `Some(lift_epoch)` when `reconcile_withdrawn_target_moves`'s
    /// unacked (`None`) branch for `(source_run_id -> withdrawn_member,
    /// domain_key, map_epoch)` may safely lift a `PublishMap` `held_incoming`
    /// fence on `source_run_id`: refuses if a newer outbound handoff or
    /// `draining_out` exists, if `domain_key` moved away from `source_run_id`
    /// at a newer epoch, if a real snapshot was installed, or if the active
    /// `held_incoming` fence came from a newer epoch with a different or
    /// unknown source member (#4512).
    pub(super) fn can_lift_withdrawn_target_hold(
        &self,
        current_map: Option<&PartitionMap>,
        source_run_id: &RunId,
        domain_key: &str,
        withdrawn_member: &str,
        map_epoch: u64,
    ) -> Option<u64> {
        if self.outbound.keys().any(|key| {
            key.source_run_id == *source_run_id
                && key.domain_key == domain_key
                && key.map_epoch > map_epoch
        }) {
            return None;
        }
        if current_map.is_some_and(|map| {
            map.map_epoch > map_epoch && map.owner_of(domain_key).run_id != *source_run_id
        }) {
            return None;
        }
        let entry = self
            .domain_fences
            .get(&(source_run_id.clone(), domain_key.to_owned()))?;
        if entry
            .draining_out_epoch
            .is_some_and(|draining_epoch| draining_epoch > map_epoch)
        {
            return None;
        }
        let fence = entry.held_incoming.as_ref()?;
        if fence.earliest_epoch <= map_epoch || fence.snapshot_installed_epoch.is_some() {
            return None;
        }
        fence
            .sources
            .is_sole_member(withdrawn_member)
            .then_some(fence.map_epoch)
    }

    /// Returns `true` when `source_run_id` has already installed a newer-epoch
    /// snapshot or activated `domain_key` at a strictly newer `map_epoch` than
    /// `map_epoch`, so delayed epoch-`map_epoch` source cleanup MUST NOT delete
    /// `source_run_id`'s live rows (#4512).
    pub(super) fn domain_reassigned_to_source_since(
        &self,
        source_run_id: &RunId,
        domain_key: &str,
        map_epoch: u64,
    ) -> bool {
        if self
            .domain_fences
            .get(&(source_run_id.clone(), domain_key.to_owned()))
            .and_then(|entry| entry.held_incoming.as_ref())
            .is_some_and(|fence| {
                fence
                    .snapshot_installed_epoch
                    .is_some_and(|epoch| epoch > map_epoch)
            })
        {
            return true;
        }
        self.receipts.iter().any(|(key, receipt)| {
            receipt.activated
                && key.target_run_id == *source_run_id
                && key.domain_key == domain_key
                && key.map_epoch > map_epoch
        })
    }

    pub(super) fn is_acked(&self, key: &ActivatedHandoffKey) -> bool {
        self.receipts.get(key).is_some_and(|receipt| receipt.acked)
    }

    pub(super) fn record_acked(
        &mut self,
        key: ActivatedHandoffKey,
        by_partition_run: &BTreeMap<RunId, (RunId, u32)>,
    ) -> bool {
        if !self.receipts.contains_key(&key) {
            self.bound_receipts(by_partition_run);
        }
        let receipt = self.receipts.entry(key).or_default();
        !std::mem::replace(&mut receipt.acked, true)
    }

    pub(super) fn record_install(
        &mut self,
        key: &ActivatedHandoffKey,
        offline: bool,
        by_partition_run: &BTreeMap<RunId, (RunId, u32)>,
    ) {
        if !offline {
            let mut remove_entry = false;
            if let Some(receipt) = self.receipts.get_mut(key) {
                receipt.offline_installed = false;
                remove_entry = receipt.is_empty();
            }
            if remove_entry {
                self.receipts.remove(key);
            }
            return;
        }
        if !self.receipts.contains_key(key) {
            self.bound_receipts(by_partition_run);
        }
        self.receipts
            .entry(key.clone())
            .or_default()
            .offline_installed = true;
    }

    pub(super) fn is_offline_installed(&self, key: &ActivatedHandoffKey) -> bool {
        self.receipts
            .get(key)
            .is_some_and(|receipt| receipt.offline_installed)
    }

    pub(super) fn record_activated(
        &mut self,
        key: ActivatedHandoffKey,
        by_partition_run: &BTreeMap<RunId, (RunId, u32)>,
    ) -> bool {
        if !self.receipts.contains_key(&key) {
            self.bound_receipts(by_partition_run);
        }
        let receipt = self.receipts.entry(key).or_default();
        receipt.offline_installed = false;
        !std::mem::replace(&mut receipt.activated, true)
    }

    pub(super) fn local_activation_epoch(&self, key: &ActivatedHandoffKey) -> Option<u64> {
        let end = ActivatedHandoffKey {
            map_epoch: u64::MAX,
            from_partition: u32::MAX,
            ..key.clone()
        };
        self.receipts
            .range(key.clone()..=end)
            .rfind(|(done, receipt)| receipt.activated && done.from_partition == key.from_partition)
            .map(|(done, _)| done.map_epoch)
    }

    pub(super) fn activated_from(
        &self,
        run_id: &RunId,
        domain: &str,
        from: &str,
        epoch: u64,
    ) -> bool {
        let key = |from_partition| ActivatedHandoffKey {
            target_run_id: run_id.clone(),
            from_member: from.to_owned(),
            domain_key: domain.to_owned(),
            map_epoch: epoch,
            from_partition,
        };
        self.receipts
            .range(key(0)..=key(u32::MAX))
            .any(|(_, receipt)| receipt.activated)
    }

    pub(super) fn outbound_phase(&self, key: &OutboundHandoffKey) -> Option<OutboundHandoffPhase> {
        self.outbound.get(key).cloned()
    }

    pub(super) fn set_outbound_phase(
        &mut self,
        key: OutboundHandoffKey,
        phase: OutboundHandoffPhase,
        by_partition_run: &BTreeMap<RunId, (RunId, u32)>,
    ) {
        if !self.outbound.contains_key(&key) {
            self.bound_outbound(by_partition_run);
        }
        self.outbound.insert(key, phase);
    }

    pub(super) fn pending_publication(&self, crawl_id: &RunId) -> Option<PendingPublication> {
        self.crawl_queues
            .get(crawl_id)?
            .pending_rebalance
            .publication
            .clone()
    }

    pub(super) fn cache_rebalance(
        &mut self,
        crawl_id: &RunId,
        pending: PendingRebalance,
        known: &BTreeMap<RunId, PartitionedCrawlRecord>,
    ) {
        if pending.is_empty() {
            self.clear_pending_added_handoffs(crawl_id);
            return;
        }
        self.bound_crawl_queues(known, crawl_id);
        self.crawl_queues
            .entry(crawl_id.clone())
            .or_default()
            .pending_rebalance = pending;
    }

    pub(super) fn pending_added_handoffs(&self, crawl_id: &RunId) -> PendingRebalance {
        self.crawl_queues
            .get(crawl_id)
            .map(|queue| queue.pending_rebalance.clone())
            .unwrap_or_default()
    }

    pub(super) fn clear_pending_added_handoffs(&mut self, crawl_id: &RunId) {
        let mut remove_entry = false;
        if let Some(queue) = self.crawl_queues.get_mut(crawl_id) {
            queue.pending_rebalance = PendingRebalance::default();
            remove_entry = queue.is_empty();
        }
        if remove_entry {
            self.crawl_queues.remove(crawl_id);
        }
    }

    pub(super) fn has_pending_added_handoffs(&self, crawl_id: &RunId) -> bool {
        self.crawl_queues
            .get(crawl_id)
            .is_some_and(|queue| !queue.pending_rebalance.is_empty())
    }

    pub(super) fn crawls_with_pending_rebalance(&self) -> Vec<RunId> {
        self.crawl_queues
            .iter()
            .filter(|(_, queue)| !queue.pending_rebalance.is_empty())
            .map(|(crawl_id, _)| crawl_id.clone())
            .collect()
    }

    pub(super) fn record_fenced_removals(
        &mut self,
        crawl_id: &RunId,
        moves: impl IntoIterator<Item = FencedDomainMove>,
        known: &BTreeMap<RunId, PartitionedCrawlRecord>,
    ) {
        let mut moves = moves.into_iter().peekable();
        if moves.peek().is_none() {
            return;
        }
        self.bound_crawl_queues(known, crawl_id);
        let set = &mut self
            .crawl_queues
            .entry(crawl_id.clone())
            .or_default()
            .fenced_removals;
        for mv in moves {
            if set.len() >= MAX_KNOWN_DOMAINS_PER_CRAWL {
                break;
            }
            set.insert(mv);
        }
    }

    pub(super) fn fenced_removals_for(
        &self,
        crawl_id: &RunId,
        from_member: &str,
    ) -> Vec<FencedDomainMove> {
        self.crawl_queues
            .get(crawl_id)
            .map(|queue| {
                queue
                    .fenced_removals
                    .iter()
                    .filter(|entry| entry.from_member == from_member)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(super) fn pending_ended_owner(
        &self,
        crawl_id: &RunId,
        domain_key: &str,
    ) -> Option<(PartitionSlot, PartitionSlot, u64)> {
        self.crawl_queues
            .get(crawl_id)?
            .pending_ended_owners
            .get(domain_key)
            .cloned()
    }

    pub(super) fn set_pending_ended_owner(
        &mut self,
        crawl_id: RunId,
        domain_key: String,
        ended: PartitionSlot,
        target: PartitionSlot,
        map_epoch: u64,
        known: &BTreeMap<RunId, PartitionedCrawlRecord>,
    ) {
        let already_present = self
            .crawl_queues
            .get(&crawl_id)
            .is_some_and(|queue| queue.pending_ended_owners.contains_key(&domain_key));
        if !already_present {
            self.bound_pending_ended_owners(known);
        }
        self.bound_crawl_queues(known, &crawl_id);
        self.crawl_queues
            .entry(crawl_id)
            .or_default()
            .pending_ended_owners
            .insert(domain_key, (ended, target, map_epoch));
    }

    pub(super) fn clear_pending_ended_owner(&mut self, crawl_id: &RunId, domain_key: &str) {
        let mut remove_entry = false;
        if let Some(queue) = self.crawl_queues.get_mut(crawl_id) {
            queue.pending_ended_owners.remove(domain_key);
            remove_entry = queue.is_empty();
        }
        if remove_entry {
            self.crawl_queues.remove(crawl_id);
        }
    }

    pub(super) fn collect_protected_crawls(
        &self,
        by_partition_run: &BTreeMap<RunId, (RunId, u32)>,
        protected: &mut BTreeSet<RunId>,
    ) {
        for (crawl_id, queue) in &self.crawl_queues {
            if queue.protects_crawl() {
                protected.insert(crawl_id.clone());
            }
        }
        for (key, phase) in &self.outbound {
            if !matches!(phase, OutboundHandoffPhase::Completed) {
                if let Some((cid, _)) = by_partition_run.get(&key.source_run_id) {
                    protected.insert(cid.clone());
                }
                if let Some((cid, _)) = by_partition_run.get(&key.to_run_id) {
                    protected.insert(cid.clone());
                }
            }
        }
    }

    pub(super) fn remove_crawl(&mut self, crawl_id: &RunId, part_ids: &BTreeSet<RunId>) {
        self.crawl_queues.remove(crawl_id);
        if !part_ids.is_empty() {
            self.receipts
                .retain(|key, _| !part_ids.contains(&key.target_run_id));
            self.outbound.retain(|key, _| {
                !part_ids.contains(&key.source_run_id) && !part_ids.contains(&key.to_run_id)
            });
            self.domain_fences
                .retain(|(run_id, _), _| !part_ids.contains(run_id));
        }
    }

    fn bound_domain_fences(&mut self, by_partition_run: &BTreeMap<RunId, (RunId, u32)>) {
        if self.domain_fences.len() < MAX_HANDOFF_HISTORY_ENTRIES {
            return;
        }
        self.domain_fences
            .retain(|(rid, _), _| by_partition_run.contains_key(rid));
        while self.domain_fences.len() >= MAX_HANDOFF_HISTORY_ENTRIES {
            let Some(victim) = self
                .domain_fences
                .iter()
                .min_by_key(|(_, entry)| entry.highest_epoch())
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.domain_fences.remove(&victim);
        }
    }

    fn bound_receipts(&mut self, by_partition_run: &BTreeMap<RunId, (RunId, u32)>) {
        if self.receipts.len() < MAX_HANDOFF_HISTORY_ENTRIES {
            return;
        }
        self.receipts
            .retain(|key, _| by_partition_run.contains_key(&key.target_run_id));
        while self.receipts.len() >= MAX_HANDOFF_HISTORY_ENTRIES {
            let Some(victim) = self
                .receipts
                .keys()
                .min_by_key(|key| key.map_epoch)
                .cloned()
            else {
                break;
            };
            self.receipts.remove(&victim);
        }
    }

    fn bound_outbound(&mut self, by_partition_run: &BTreeMap<RunId, (RunId, u32)>) {
        if self.outbound.len() < MAX_HANDOFF_HISTORY_ENTRIES {
            return;
        }
        self.outbound.retain(|key, phase| {
            !matches!(phase, OutboundHandoffPhase::Completed)
                || by_partition_run.contains_key(&key.source_run_id)
        });
        while self.outbound.len() >= MAX_HANDOFF_HISTORY_ENTRIES {
            let victim = self
                .outbound
                .iter()
                .filter(|(_, phase)| matches!(phase, OutboundHandoffPhase::Completed))
                .min_by_key(|(key, _)| key.map_epoch)
                .map(|(key, _)| key.clone())
                .or_else(|| {
                    self.outbound
                        .keys()
                        .min_by_key(|key| key.map_epoch)
                        .cloned()
                });
            let Some(victim) = victim else {
                break;
            };
            self.outbound.remove(&victim);
        }
    }

    fn bound_crawl_queues(
        &mut self,
        known: &BTreeMap<RunId, PartitionedCrawlRecord>,
        incoming: &RunId,
    ) {
        if self.crawl_queues.contains_key(incoming) || self.crawl_queues.len() < MAX_KNOWN_CRAWLS {
            return;
        }
        self.crawl_queues.retain(|cid, _| known.contains_key(cid));
        while self.crawl_queues.len() >= MAX_KNOWN_CRAWLS {
            let victim = self
                .crawl_queues
                .iter()
                .find(|(_, queue)| !queue.protects_crawl())
                .map(|(cid, _)| cid.clone())
                .or_else(|| self.crawl_queues.keys().next().cloned());
            let Some(victim) = victim else {
                break;
            };
            self.crawl_queues.remove(&victim);
        }
    }

    fn bound_pending_ended_owners(&mut self, known: &BTreeMap<RunId, PartitionedCrawlRecord>) {
        let mut total: usize = self
            .crawl_queues
            .values()
            .map(|queue| queue.pending_ended_owners.len())
            .sum();
        if total < MAX_HANDOFF_HISTORY_ENTRIES {
            return;
        }
        self.crawl_queues.retain(|cid, queue| {
            if !known.contains_key(cid) {
                total = total.saturating_sub(queue.pending_ended_owners.len());
                queue.pending_ended_owners.clear();
            }
            !queue.is_empty()
        });
        while total >= MAX_HANDOFF_HISTORY_ENTRIES {
            let victim = self
                .crawl_queues
                .iter()
                .flat_map(|(cid, queue)| {
                    queue
                        .pending_ended_owners
                        .iter()
                        .map(move |(domain, (_, _, epoch))| (*epoch, cid, domain))
                })
                .min_by_key(|(epoch, _, _)| *epoch)
                .map(|(_, cid, domain)| (cid.clone(), domain.clone()));
            let Some((cid, domain)) = victim else {
                break;
            };
            self.clear_pending_ended_owner(&cid, &domain);
            total = total.saturating_sub(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handoff::DomainMove;

    fn run_id(name: &str) -> RunId {
        RunId::parse(name).expect("valid test run_id")
    }

    fn slot(partition: u32, member: &str, id: &str) -> PartitionSlot {
        PartitionSlot {
            partition,
            member: member.to_owned(),
            run_id: run_id(id),
            peer_address: format!("{member}:9671"),
        }
    }

    fn receipt_key(
        target: &str,
        from_member: &str,
        from_partition: u32,
        domain: &str,
        epoch: u64,
    ) -> ActivatedHandoffKey {
        ActivatedHandoffKey {
            target_run_id: run_id(target),
            from_member: from_member.to_owned(),
            from_partition,
            domain_key: domain.to_owned(),
            map_epoch: epoch,
        }
    }

    #[test]
    fn incoming_hold_revisions_and_combined_clear_fences_preserve_newer_epochs() {
        let mut table = DomainHandoffTable::default();
        let by_part = BTreeMap::new();
        let part = run_id("p0");

        let inserted = table.record_incoming_hold(
            &part,
            2,
            [
                ("untouched.test".to_owned(), None),
                ("touched.test".to_owned(), Some("worker-b".to_owned())),
            ],
            false,
            &by_part,
        );
        assert_eq!(inserted.len(), 2);

        // Concurrent same-epoch update bumps revision on `touched.test`, and
        // a sibling `draining_out` on `untouched.test` at epoch 4 must survive.
        let _ = table.record_incoming_hold(
            &part,
            2,
            [("touched.test".to_owned(), Some("worker-b".to_owned()))],
            false,
            &by_part,
        );
        table.record_draining_out(&part, 4, ["untouched.test".to_owned()], &by_part);

        table.remove_unmodified_incoming_holds(&part, &inserted);
        assert!(!table.has_newer_held_incoming(&part, "untouched.test", 0));
        assert!(table.has_newer_draining_out(&part, "untouched.test", 0));
        assert!(table.has_newer_held_incoming(&part, "touched.test", 0));

        // `clear_fences` up to epoch 3 leaves epoch-4 draining_out intact, then
        // up to epoch 4 clears the entry cleanly.
        table.clear_fences(&part, "untouched.test", Some(3));
        assert!(table.has_newer_draining_out(&part, "untouched.test", 0));
        table.clear_fences(&part, "untouched.test", Some(4));
        assert!(!table.has_newer_draining_out(&part, "untouched.test", 0));
        assert!(
            !table
                .domain_fences
                .contains_key(&(part, "untouched.test".to_owned()))
        );
    }

    #[test]
    fn withdrawn_target_hold_lift_enforces_epoch_source_snapshot_and_outbound_fences() {
        let mut table = DomainHandoffTable::default();
        let by_part = BTreeMap::new();
        let src = run_id("p0");
        let map_e3 = PartitionMap::new(
            3,
            vec![slot(0, "worker-a", "p0"), slot(1, "worker-b", "p1")],
        );

        // Sole placement by `worker-c` at epoch 3 > epoch 2 allows lifting.
        let _ = table.record_incoming_hold(
            &src,
            3,
            [("lift.test".to_owned(), Some("worker-c".to_owned()))],
            false,
            &by_part,
        );
        assert_eq!(
            table.can_lift_withdrawn_target_hold(Some(&map_e3), &src, "lift.test", "worker-c", 2),
            Some(3)
        );
        // Different withdrawn member is rejected.
        assert_eq!(
            table.can_lift_withdrawn_target_hold(Some(&map_e3), &src, "lift.test", "worker-b", 2),
            None
        );

        // Merging a second distinct source poisons sole-member provenance.
        let _ = table.record_incoming_hold(
            &src,
            4,
            [("lift.test".to_owned(), Some("worker-d".to_owned()))],
            false,
            &by_part,
        );
        assert_eq!(
            table.can_lift_withdrawn_target_hold(Some(&map_e3), &src, "lift.test", "worker-c", 2),
            None
        );

        // Real snapshot install blocks lifting and marks source reassigned.
        let _ = table.record_incoming_hold(
            &src,
            3,
            [("snap.test".to_owned(), Some("worker-c".to_owned()))],
            true,
            &by_part,
        );
        assert_eq!(
            table.can_lift_withdrawn_target_hold(Some(&map_e3), &src, "snap.test", "worker-c", 2),
            None
        );
        assert!(table.domain_reassigned_to_source_since(&src, "snap.test", 2));
        assert!(!table.domain_reassigned_to_source_since(&src, "snap.test", 3));

        // Newer draining_out or outbound handoff blocks lifting.
        let _ = table.record_incoming_hold(
            &src,
            3,
            [("drain.test".to_owned(), Some("worker-c".to_owned()))],
            false,
            &by_part,
        );
        table.record_draining_out(&src, 3, ["drain.test".to_owned()], &by_part);
        assert_eq!(
            table.can_lift_withdrawn_target_hold(Some(&map_e3), &src, "drain.test", "worker-c", 2),
            None
        );

        let _ = table.record_incoming_hold(
            &src,
            3,
            [("out.test".to_owned(), Some("worker-c".to_owned()))],
            false,
            &by_part,
        );
        table.set_outbound_phase(
            OutboundHandoffKey {
                source_run_id: src.clone(),
                to_run_id: run_id("p1"),
                domain_key: "out.test".to_owned(),
                map_epoch: 3,
            },
            OutboundHandoffPhase::Completed,
            &by_part,
        );
        assert_eq!(
            table.can_lift_withdrawn_target_hold(Some(&map_e3), &src, "out.test", "worker-c", 2),
            None
        );
    }

    #[test]
    fn receiver_receipts_isolate_same_epoch_partitions_and_clear_offline_on_activate() {
        let mut table = DomainHandoffTable::default();
        let by_part = BTreeMap::new();
        let k1 = receipt_key("p0", "worker-a", 1, "shared.test", 2);
        let k2 = receipt_key("p0", "worker-a", 2, "shared.test", 2);

        assert!(table.record_acked(k1.clone(), &by_part));
        assert!(!table.record_acked(k1.clone(), &by_part));
        assert!(table.is_acked(&k1));
        assert!(!table.is_acked(&k2));

        table.record_install(&k1, true, &by_part);
        assert!(table.is_offline_installed(&k1));
        assert!(!table.is_offline_installed(&k2));

        assert!(table.record_activated(k1.clone(), &by_part));
        assert!(!table.is_offline_installed(&k1));
        assert_eq!(table.local_activation_epoch(&k1), Some(2));
        assert_eq!(table.local_activation_epoch(&k2), None);
        assert!(table.activated_from(&run_id("p0"), "shared.test", "worker-a", 2));
        assert!(table.domain_reassigned_to_source_since(&run_id("p0"), "shared.test", 1));
    }

    #[test]
    fn remove_crawl_clears_every_handoff_index_without_touching_other_crawls() {
        let mut table = DomainHandoffTable::default();
        let crawl_a = run_id("crawl-a");
        let crawl_b = run_id("crawl-b");
        let pa0 = run_id("crawl-a-p0");
        let pa1 = run_id("crawl-a-p1");
        let pb0 = run_id("crawl-b-p0");
        let by_part = BTreeMap::from([
            (pa0.clone(), (crawl_a.clone(), 0)),
            (pa1.clone(), (crawl_a.clone(), 1)),
            (pb0.clone(), (crawl_b.clone(), 0)),
        ]);
        let known = BTreeMap::new();

        let _ = table.record_incoming_hold(&pa0, 2, [("a.test".to_owned(), None)], false, &by_part);
        let _ = table.record_incoming_hold(&pb0, 2, [("b.test".to_owned(), None)], false, &by_part);
        table.record_draining_out(&pa1, 2, ["a.test".to_owned()], &by_part);
        table.record_draining_out(&pb0, 2, ["b.test".to_owned()], &by_part);
        table.record_acked(receipt_key("crawl-a-p0", "w", 1, "a.test", 2), &by_part);
        table.record_acked(receipt_key("crawl-b-p0", "w", 1, "b.test", 2), &by_part);
        table.set_outbound_phase(
            OutboundHandoffKey {
                source_run_id: pa1.clone(),
                to_run_id: pa0.clone(),
                domain_key: "a.test".to_owned(),
                map_epoch: 2,
            },
            OutboundHandoffPhase::PendingActivate {
                had_refetch_stops: false,
                cleanup: SourceCleanup::Live,
                transferred_areas: Vec::new(),
            },
            &by_part,
        );
        table.cache_rebalance(
            &crawl_a,
            PendingRebalance {
                deferred: BTreeSet::new(),
                publication: None,
                domains: vec![DomainMove {
                    domain_key: "a.test".to_owned(),
                    from_partition: 1,
                    from_member: "w1".to_owned(),
                    from_run_id: pa1.clone(),
                    to_partition: 0,
                    to_member: "w0".to_owned(),
                    to_run_id: pa0.clone(),
                    to_peer_address: "w0:9671".to_owned(),
                    map_epoch: 2,
                }],
            },
            &known,
        );
        table.record_fenced_removals(
            &crawl_a,
            [FencedDomainMove {
                domain_key: "a.test".to_owned(),
                from_member: "w1".to_owned(),
                to_member: "w0".to_owned(),
                map_epoch: 2,
            }],
            &known,
        );
        table.set_pending_ended_owner(
            crawl_a.clone(),
            "a.test".to_owned(),
            slot(1, "w1", "crawl-a-p1"),
            slot(0, "w0", "crawl-a-p0"),
            2,
            &known,
        );

        let mut protected = BTreeSet::new();
        table.collect_protected_crawls(&by_part, &mut protected);
        assert!(protected.contains(&crawl_a));
        assert!(!protected.contains(&crawl_b));

        table.remove_crawl(&crawl_a, &BTreeSet::from([pa0.clone(), pa1.clone()]));
        assert!(!table.has_newer_held_incoming(&pa0, "a.test", 0));
        assert!(!table.has_newer_draining_out(&pa1, "a.test", 0));
        assert!(!table.is_acked(&receipt_key("crawl-a-p0", "w", 1, "a.test", 2)));
        assert!(table.outbound.is_empty());
        assert!(!table.has_pending_added_handoffs(&crawl_a));
        assert_eq!(
            table.fenced_removals_for(&crawl_a, "w1"),
            Vec::<FencedDomainMove>::new()
        );
        assert!(table.pending_ended_owner(&crawl_a, "a.test").is_none());

        assert!(table.has_newer_held_incoming(&pb0, "b.test", 0));
        assert!(table.has_newer_draining_out(&pb0, "b.test", 0));
        assert!(table.is_acked(&receipt_key("crawl-b-p0", "w", 1, "b.test", 2)));
    }

    #[test]
    fn cap_eviction_bounds_fences_receipts_outbound_and_ended_owners() {
        let mut table = DomainHandoffTable::default();
        let crawl = run_id("bounded");
        let p0 = run_id("bounded-p0");
        let p1 = run_id("bounded-p1");
        let by_part = BTreeMap::from([
            (p0.clone(), (crawl.clone(), 0)),
            (p1.clone(), (crawl.clone(), 1)),
        ]);
        let known = BTreeMap::new();

        for idx in 0..=(MAX_HANDOFF_HISTORY_ENTRIES + 5) {
            let domain = format!("dom-{idx}.test");
            let epoch = u64::try_from(idx + 1).expect("epoch fits u64");
            let _ =
                table.record_incoming_hold(&p0, epoch, [(domain.clone(), None)], false, &by_part);
            let key = receipt_key("bounded-p0", "worker-a", 1, &domain, epoch);
            table.record_acked(key.clone(), &by_part);
            table.record_activated(key, &by_part);
            table.set_outbound_phase(
                OutboundHandoffKey {
                    source_run_id: p1.clone(),
                    to_run_id: p0.clone(),
                    domain_key: domain.clone(),
                    map_epoch: epoch,
                },
                OutboundHandoffPhase::Completed,
                &by_part,
            );
            table.set_pending_ended_owner(
                crawl.clone(),
                domain,
                slot(1, "worker-a", "bounded-p1"),
                slot(0, "worker-b", "bounded-p0"),
                epoch,
                &known,
            );
        }

        assert!(table.domain_fences.len() <= MAX_HANDOFF_HISTORY_ENTRIES);
        assert!(table.receipts.len() <= MAX_HANDOFF_HISTORY_ENTRIES);
        assert!(table.outbound.len() <= MAX_HANDOFF_HISTORY_ENTRIES);
        let ended_total: usize = table
            .crawl_queues
            .values()
            .map(|queue| queue.pending_ended_owners.len())
            .sum();
        assert!(ended_total <= MAX_HANDOFF_HISTORY_ENTRIES);
    }
}
