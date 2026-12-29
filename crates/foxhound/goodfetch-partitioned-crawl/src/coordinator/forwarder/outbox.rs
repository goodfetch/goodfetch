//! Durable, memory-bounded outbound link queue with SQLite spill and per-target
//! credit windows (ADRs 0054, 0060, and 0142; #4478, #5141).

mod store;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use goodfetch_crawl::partition::RoutedCrawlRequest;
use goodfetch_engine::tasks::BlockingThreads;

use self::store::OutboxStore;
use super::ForwardDurabilityPolicy;
use crate::coordinator::balance::ReportDomains;
use crate::forwarding::{CreditWindow, ForwardEnvelope, MAX_BATCH_LINKS};
use crate::rendezvous::PartitionMap;
use crate::store::ForwardingIncompleteReason;

/// SQLite sidecar filename inside a Partition's run folder storing pending
/// forwarded links under the effective durability policy / memory spill budget.
pub(in crate::coordinator) const FORWARD_OUTBOX_FILE: &str = "forward-outbox.sqlite";

#[derive(Default)]
struct TargetQueue {
    window: CreditWindow,
    pending_seqs: VecDeque<u64>,
    in_flight_seqs: Vec<u64>,
    in_flight_bytes: usize,
    pending_bytes: VecDeque<usize>,
}

impl TargetQueue {
    fn push(
        &mut self,
        seq: u64,
        link: ForwardEnvelope,
        est_bytes: usize,
    ) -> Result<(), Box<ForwardEnvelope>> {
        match self.window.push(link) {
            Ok(()) => {
                self.pending_seqs.push_back(seq);
                self.pending_bytes.push_back(est_bytes);
                Ok(())
            }
            Err(boxed) => Err(boxed),
        }
    }

    fn take_batch(&mut self) -> Option<(Vec<u64>, Vec<ForwardEnvelope>)> {
        let batch = self.window.take_batch()?;
        let count = batch.len();
        let mut seqs = Vec::with_capacity(count);
        let mut bytes = 0_usize;
        for _ in 0..count {
            if let Some(seq) = self.pending_seqs.pop_front() {
                seqs.push(seq);
            }
            if let Some(b) = self.pending_bytes.pop_front() {
                bytes = bytes.saturating_add(b);
            }
        }
        self.in_flight_seqs.clone_from(&seqs);
        self.in_flight_bytes = bytes;
        Some((seqs, batch))
    }

    fn acknowledge(&mut self, credits_granted: u32) -> (Vec<u64>, usize) {
        self.window.acknowledge(credits_granted);
        let seqs = std::mem::take(&mut self.in_flight_seqs);
        let bytes = std::mem::take(&mut self.in_flight_bytes);
        (seqs, bytes)
    }

    fn fail_in_flight(&mut self) {
        let count = self.in_flight_seqs.len();
        if count == 0 {
            return;
        }
        self.window.fail_in_flight();
        let seqs = std::mem::take(&mut self.in_flight_seqs);
        let total_bytes = std::mem::take(&mut self.in_flight_bytes);
        let per_item = total_bytes / count.max(1);
        for (idx, seq) in seqs.into_iter().rev().enumerate() {
            self.pending_seqs.push_front(seq);
            let b = if idx + 1 == count {
                total_bytes.saturating_sub(per_item.saturating_mul(count - 1))
            } else {
                per_item
            };
            self.pending_bytes.push_front(b);
        }
    }

    fn drain_all_unacked(&mut self) -> (Vec<(u64, ForwardEnvelope, usize)>, usize) {
        self.fail_in_flight();
        let mut out = Vec::new();
        let mut drained_bytes = 0_usize;
        while self.window.has_unacked() {
            if self.window.credits() == 0 {
                // `in_flight` is empty right after `fail_in_flight`, so
                // granting drain credits drops nothing and lets `take_batch`
                // empty `pending` cleanly without mutating `forwarding.rs`.
                self.window.acknowledge(64);
            }
            let Some(batch) = self.window.take_batch() else {
                break;
            };
            for link in batch {
                let seq = self.pending_seqs.pop_front().unwrap_or(0);
                let bytes = self
                    .pending_bytes
                    .pop_front()
                    .unwrap_or_else(|| estimate_envelope_bytes(&link));
                drained_bytes = drained_bytes.saturating_add(bytes);
                out.push((seq, link, bytes));
            }
            self.window.acknowledge(64);
        }
        (out, drained_bytes)
    }

    fn has_unacked(&self) -> bool {
        self.window.has_unacked()
    }

    fn unacked_len(&self) -> usize {
        self.pending_seqs.len() + self.in_flight_seqs.len()
    }

    fn credits(&self) -> u32 {
        self.window.credits()
    }

    fn is_full(&self) -> bool {
        self.window.is_full()
    }
}

fn estimate_envelope_bytes(envelope: &ForwardEnvelope) -> usize {
    let request = &envelope.request;
    let payload_bytes = request
        .payload
        .as_ref()
        .and_then(|v| serde_json::to_string(v).ok())
        .map_or(0, |s| s.len());
    let headers_bytes: usize = request
        .headers
        .iter()
        .map(|(k, v)| k.len() + v.len() + 8)
        .sum();
    let secret_headers_bytes = if request.secret_headers.is_empty() {
        0
    } else {
        serde_json::to_string(&request.secret_headers).map_or(0, |s| s.len())
    };
    let body_bytes = request.body.as_ref().map_or(0, |b| b.bytes().len());
    let key_bytes = request.key.as_ref().map_or(0, String::len);
    64 + request.url.len()
        + request.label.len()
        + envelope.domain_key.len()
        + payload_bytes
        + headers_bytes
        + secret_headers_bytes
        + body_bytes
        + key_bytes
}

fn item_into_envelope(item: RoutedCrawlRequest) -> ForwardEnvelope {
    ForwardEnvelope {
        request: item.request,
        domain_key: item.domain_key,
    }
}

/// Terminal failure when [`ForwardOutbox`] cannot durably spill or reload
/// links exceeding in-memory `CreditWindow` or memory-budget bounds (#4478).
#[derive(Clone, Debug)]
pub(in crate::coordinator) struct SpillFailure {
    pub(super) reason: ForwardingIncompleteReason,
    pub(super) detail: String,
    pub(super) dropped_count: usize,
    pub(super) dropped_domains: ReportDomains,
}

/// A live owner accepted links whose rows [`ForwardOutbox`] could not delete
/// while other links still wait for delivery. Unlike a [`SpillFailure`] it
/// drops nothing: the accepted links are delivered, and every row stays
/// durable for a successor to offer again (at-least-once).
#[derive(Debug)]
pub(super) struct DeleteFailure {
    pub(super) detail: String,
}

/// Only an inspected outbox can establish that a previous balance has
/// drained. A worker without a Run folder has no such evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PriorOutbox {
    Missing,
    Uncounted,
    Counted,
}

/// Durable + memory-bounded outbound link queue with SQLite spill (#4478).
pub(in crate::coordinator) struct ForwardOutbox {
    policy: ForwardDurabilityPolicy,
    store: Option<OutboxStore>,
    next_seq: u64,
    windows: BTreeMap<u32, TargetQueue>,
    in_memory_bytes: usize,
    loaded_seqs: BTreeSet<u64>,
    /// Seqs currently tracked in memory (in `windows` or handed out as
    /// `local_items`) that have NOT yet been persisted to SQLite.
    unpersisted_loaded: BTreeSet<u64>,
    spilled_count: usize,
    prior: PriorOutbox,
    /// Domain keys currently represented in in-memory windows per target.
    in_memory_domains: BTreeMap<u64, String>,
}

impl ForwardOutbox {
    pub(in crate::coordinator) fn new(
        run_folder: Option<&Path>,
        policy: ForwardDurabilityPolicy,
        blocking: BlockingThreads,
    ) -> Self {
        let store = run_folder.map(|folder| {
            OutboxStore::new(
                folder.join(FORWARD_OUTBOX_FILE),
                policy.sync_writes,
                blocking,
            )
        });
        Self {
            policy,
            store,
            next_seq: 1,
            windows: BTreeMap::new(),
            in_memory_bytes: 0,
            loaded_seqs: BTreeSet::new(),
            unpersisted_loaded: BTreeSet::new(),
            spilled_count: 0,
            prior: PriorOutbox::Missing,
            in_memory_domains: BTreeMap::new(),
        }
    }

    pub(super) fn report_domain_bytes(&self) -> u64 {
        self.policy.report_domain_bytes
    }

    pub(super) fn has_store(&self) -> bool {
        self.store.is_some()
    }

    pub(super) fn prior_state(&self) -> PriorOutbox {
        self.prior
    }

    pub(super) fn unpersisted_count(&self) -> usize {
        self.unpersisted_loaded.len()
    }

    pub(super) fn durable_pending_count(&self) -> usize {
        self.total_unacked_count()
            .saturating_sub(self.unpersisted_loaded.len())
    }

    pub(super) fn collect_unpersisted_domains(&self, domains: &mut ReportDomains) {
        domains.extend(
            self.unpersisted_loaded
                .iter()
                .filter_map(|seq| self.in_memory_domains.get(seq)),
        );
    }

    /// Account for a predecessor's durable links before testing the stop signal.
    /// Loading links into delivery windows is a separate step for a live worker.
    pub(super) async fn recover_pending(&mut self) -> Result<(), SpillFailure> {
        let Some(store) = &self.store else {
            return Ok(());
        };
        let stats = store
            .open_existing_stats()
            .await
            .map_err(|(error, count)| {
                self.prior = if count.is_some() {
                    PriorOutbox::Counted
                } else {
                    PriorOutbox::Uncounted
                };
                self.spilled_count = count.unwrap_or_default();
                let mut dropped_domains = ReportDomains::new(self.policy.report_domain_bytes);
                dropped_domains.truncated = true;
                SpillFailure {
                    reason: ForwardingIncompleteReason::OutboxSpillFailed,
                    detail: format!("failed reading pending forwarded links: {error}"),
                    dropped_count: 0,
                    dropped_domains,
                }
            })?;
        if let Some((count, max_seq)) = stats {
            self.prior = PriorOutbox::Counted;
            self.spilled_count = count;
            self.next_seq = max_seq.saturating_add(1);
        }
        Ok(())
    }

    async fn persist_entries(&self, entries: Vec<(u64, ForwardEnvelope)>) -> Result<(), String> {
        if entries.is_empty() {
            return Ok(());
        }
        let Some(store) = self.store.as_ref() else {
            return Err("no run folder configured for forward outbox spill".to_owned());
        };
        store.persist_entries(entries).await
    }

    /// Deletes the rows of links a live owner accepted. On failure the rows
    /// all stay and leave delivery to a successor. That is an error only
    /// while other links wait: with nothing undelivered the worker goes on,
    /// so links found later still reach their owner.
    async fn forget_accepted(&mut self, seqs: Vec<u64>) -> Result<(), DeleteFailure> {
        if seqs.is_empty() {
            return Ok(());
        }
        let Some(store) = self.store.as_ref() else {
            return Ok(());
        };
        // Loaded sequences include local admissions outside the target windows.
        let drained = self.loaded_seqs.is_empty() && !self.has_spilled();
        store
            .forget_accepted(seqs, drained.then_some(self.next_seq))
            .await
    }

    /// Persists any unpersisted `overflow` items to SQLite (even under
    /// `durability=off`) before incrementing `spilled_count`. If no spill store
    /// is configured or the SQLite write fails, fails closed without bumping
    /// `spilled_count` so links are never silently lost and the drain loop
    /// cannot enter a 0-sleep livelock (#4478).
    async fn persist_or_fail_spill_overflow(
        &mut self,
        overflow: Vec<(u64, ForwardEnvelope)>,
    ) -> Result<(), SpillFailure> {
        if overflow.is_empty() {
            return Ok(());
        }
        let mut already_persisted = 0_usize;
        let mut need_persist = Vec::new();
        for (seq, link) in overflow {
            if self.unpersisted_loaded.contains(&seq) {
                need_persist.push((seq, link));
            } else {
                already_persisted = already_persisted.saturating_add(1);
            }
        }
        if already_persisted > 0 {
            self.spilled_count = self.spilled_count.saturating_add(already_persisted);
        }
        if need_persist.is_empty() {
            return Ok(());
        }
        let persist_count = need_persist.len();
        let persist_seqs: Vec<u64> = need_persist.iter().map(|(seq, _)| *seq).collect();
        let mut domains = ReportDomains::new(self.policy.report_domain_bytes);
        domains.extend(need_persist.iter().map(|(_, link)| &link.domain_key));
        match self.persist_entries(need_persist).await {
            Ok(()) => {
                for seq in persist_seqs {
                    self.unpersisted_loaded.remove(&seq);
                }
                self.spilled_count = self.spilled_count.saturating_add(persist_count);
                Ok(())
            }
            Err(error) => {
                for seq in persist_seqs {
                    self.unpersisted_loaded.remove(&seq);
                }
                Err(SpillFailure {
                    reason: ForwardingIncompleteReason::OutboxSpillFailed,
                    detail: format!(
                        "failed spilling {persist_count} overflow forwarded link(s) to outbox: {error}"
                    ),
                    dropped_count: persist_count,
                    dropped_domains: domains,
                })
            }
        }
    }

    /// A spill failure aborts local admission too. Only the links that have
    /// no durable copy belong to the loss, the rest return to the spill.
    pub(super) fn abandon_local(
        &mut self,
        mut failure: SpillFailure,
        local: &[(u64, ForwardEnvelope)],
    ) -> SpillFailure {
        for (seq, link) in local {
            self.loaded_seqs.remove(seq);
            if self.unpersisted_loaded.remove(seq) {
                failure.dropped_count = failure.dropped_count.saturating_add(1);
                failure.dropped_domains.insert(&link.domain_key);
            } else {
                self.spilled_count = self.spilled_count.saturating_add(1);
            }
        }
        failure
    }

    /// Enqueues newly discovered items, persisting under the effective
    /// durability policy and spilling excess items to SQLite whenever the
    /// memory budget (or per-target `CreditWindow` cap) would be exceeded.
    /// Returns any items already owned by `local_partition` under `map`, or a
    /// terminal [`SpillFailure`] if overflow links could not be spilled.
    pub(in crate::coordinator) async fn enqueue(
        &mut self,
        items: Vec<RoutedCrawlRequest>,
        map: &PartitionMap,
        local_partition: u32,
    ) -> Result<Vec<(u64, ForwardEnvelope)>, SpillFailure> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let mut assigned: Vec<(u64, ForwardEnvelope)> = Vec::with_capacity(items.len());
        for item in items {
            let seq = self.next_seq;
            self.next_seq = self.next_seq.saturating_add(1);
            assigned.push((seq, item_into_envelope(item)));
        }
        let batch_persisted = if self.policy.persist_pending && self.store.is_some() {
            match self.persist_entries(assigned.clone()).await {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!(%error, "failed persisting pending forwarded links to outbox");
                    false
                }
            }
        } else {
            false
        };
        let mut to_spill_only: Vec<(u64, ForwardEnvelope)> = Vec::new();
        let mut local_items: Vec<(u64, ForwardEnvelope)> = Vec::new();
        for (seq, link) in assigned {
            if !batch_persisted {
                self.unpersisted_loaded.insert(seq);
            }
            let owner = map.owner_of(&link.domain_key).partition;
            if owner == local_partition {
                self.loaded_seqs.insert(seq);
                local_items.push((seq, link));
                continue;
            }
            let est_bytes = estimate_envelope_bytes(&link);
            let fits_budget = self.policy.memory_budget_bytes > 0
                && self.in_memory_bytes.saturating_add(est_bytes)
                    <= self.policy.memory_budget_bytes;
            let can_spill = self.store.is_some();
            if fits_budget || !can_spill {
                let target_queue = self.windows.entry(owner).or_default();
                let domain_key = link.domain_key.clone();
                match target_queue.push(seq, link, est_bytes) {
                    Ok(()) => {
                        self.in_memory_bytes = self.in_memory_bytes.saturating_add(est_bytes);
                        self.loaded_seqs.insert(seq);
                        self.in_memory_domains.insert(seq, domain_key);
                    }
                    Err(overflow_link) => {
                        to_spill_only.push((seq, *overflow_link));
                    }
                }
            } else {
                to_spill_only.push((seq, link));
            }
        }
        if let Err(err) = self.persist_or_fail_spill_overflow(to_spill_only).await {
            return Err(self.abandon_local(err, &local_items));
        }
        Ok(local_items)
    }

    /// Reloads spilled links from SQLite into in-memory windows as budget and
    /// `CreditWindow` capacity allow. At `memory_budget_bytes == 0`, reloads
    /// up to one batch (`MAX_BATCH_LINKS`) whenever no in-memory links remain.
    pub(super) async fn refill_from_spill(
        &mut self,
        map: &PartitionMap,
        local_partition: u32,
    ) -> Result<Vec<(u64, ForwardEnvelope)>, SpillFailure> {
        if self.spilled_count == 0 {
            return Ok(Vec::new());
        }
        let zero_budget = self.policy.memory_budget_bytes == 0;
        if zero_budget && !self.in_memory_domains.is_empty() {
            return Ok(Vec::new());
        }
        if !zero_budget && self.in_memory_bytes >= self.policy.memory_budget_bytes {
            return Ok(Vec::new());
        }
        let Some(store) = self.store.as_ref() else {
            return Err(SpillFailure {
                reason: ForwardingIncompleteReason::OutboxSpillFailed,
                detail: format!(
                    "outbox expected {} spilled link(s) with no spill store configured",
                    self.spilled_count
                ),
                dropped_count: 0,
                dropped_domains: ReportDomains::new(self.policy.report_domain_bytes),
            });
        };
        let limit = if zero_budget {
            MAX_BATCH_LINKS
        } else {
            MAX_BATCH_LINKS * 4
        };
        let rows = store
            .read_unloaded(self.loaded_seqs.clone(), limit)
            .await
            .map_err(|error| SpillFailure {
                reason: ForwardingIncompleteReason::OutboxSpillFailed,
                detail: format!(
                    "failed reloading {} spilled forwarded link(s) from outbox: {error}",
                    self.spilled_count
                ),
                dropped_count: 0,
                dropped_domains: ReportDomains::new(self.policy.report_domain_bytes),
            })?;
        if rows.is_empty() {
            return Err(SpillFailure {
                reason: ForwardingIncompleteReason::OutboxSpillFailed,
                detail: format!(
                    "outbox expected {} spilled link(s) but SQLite returned no unloaded rows",
                    self.spilled_count
                ),
                dropped_count: 0,
                dropped_domains: ReportDomains::new(self.policy.report_domain_bytes),
            });
        }

        let mut local_items = Vec::new();
        for (seq, link) in rows {
            let owner = map.owner_of(&link.domain_key).partition;
            if owner == local_partition {
                self.spilled_count = self.spilled_count.saturating_sub(1);
                self.loaded_seqs.insert(seq);
                local_items.push((seq, link));
                continue;
            }
            let est_bytes = estimate_envelope_bytes(&link);
            if !zero_budget
                && !self.in_memory_domains.is_empty()
                && self.in_memory_bytes.saturating_add(est_bytes) > self.policy.memory_budget_bytes
            {
                break;
            }
            let queue = self.windows.entry(owner).or_default();
            if queue.is_full() {
                continue;
            }
            let domain_key = link.domain_key.clone();
            if queue.push(seq, link, est_bytes).is_ok() {
                self.in_memory_bytes = self.in_memory_bytes.saturating_add(est_bytes);
                self.loaded_seqs.insert(seq);
                self.in_memory_domains.insert(seq, domain_key);
                self.spilled_count = self.spilled_count.saturating_sub(1);
            }
        }
        Ok(local_items)
    }

    pub(super) fn target_ids(&self) -> Vec<u32> {
        self.windows.keys().copied().collect()
    }

    pub(super) fn target_has_unacked(&self, target: u32) -> bool {
        self.windows
            .get(&target)
            .is_some_and(TargetQueue::has_unacked)
    }

    pub(super) fn take_batch(&mut self, target: u32) -> Option<(Vec<u64>, Vec<ForwardEnvelope>)> {
        self.windows.get_mut(&target)?.take_batch()
    }

    /// Settles the in-flight batch `target` acknowledged, however many of its
    /// links were new to that owner, and returns how many links it held.
    pub(super) async fn acknowledge_batch(
        &mut self,
        target: u32,
        credits_granted: u32,
    ) -> Result<usize, DeleteFailure> {
        let Some(queue) = self.windows.get_mut(&target) else {
            return Ok(0);
        };
        let (seqs, freed_bytes) = queue.acknowledge(credits_granted);
        let acked_count = seqs.len();
        self.in_memory_bytes = self.in_memory_bytes.saturating_sub(freed_bytes);
        let mut persisted_seqs = Vec::with_capacity(seqs.len());
        for seq in seqs {
            self.loaded_seqs.remove(&seq);
            self.in_memory_domains.remove(&seq);
            if !self.unpersisted_loaded.remove(&seq) {
                persisted_seqs.push(seq);
            }
        }
        self.forget_accepted(persisted_seqs).await?;
        Ok(acked_count)
    }

    /// Re-inserts items whose local admission failed (e.g. because
    /// `local_partition` itself ended before `admit_forwarded` ran) back into
    /// `outbox` under `local_partition` so the pending count remains exact and
    /// ownership can be re-resolved off the ended local Partition (#4478).
    /// Persists any `CreditWindow` overflow to SQLite (even on `durability=off`)
    /// or returns a terminal [`SpillFailure`].
    pub(super) async fn restore_local_unadmitted(
        &mut self,
        local_partition: u32,
        items: Vec<(u64, ForwardEnvelope)>,
    ) -> Result<(), SpillFailure> {
        let mut spill_overflow = Vec::new();
        for (seq, link) in items {
            let est_bytes = estimate_envelope_bytes(&link);
            let domain_key = link.domain_key.clone();
            let queue = self.windows.entry(local_partition).or_default();
            match queue.push(seq, link, est_bytes) {
                Ok(()) => {
                    self.in_memory_bytes = self.in_memory_bytes.saturating_add(est_bytes);
                    self.loaded_seqs.insert(seq);
                    self.in_memory_domains.insert(seq, domain_key);
                }
                Err(overflow_link) => {
                    self.loaded_seqs.remove(&seq);
                    self.in_memory_domains.remove(&seq);
                    spill_overflow.push((seq, *overflow_link));
                }
            }
        }
        self.persist_or_fail_spill_overflow(spill_overflow).await
    }

    pub(super) async fn mark_local_admitted(&mut self, seqs: &[u64]) -> Result<(), DeleteFailure> {
        let mut persisted_seqs = Vec::with_capacity(seqs.len());
        for &seq in seqs {
            self.loaded_seqs.remove(&seq);
            self.in_memory_domains.remove(&seq);
            if !self.unpersisted_loaded.remove(&seq) {
                persisted_seqs.push(seq);
            }
        }
        self.forget_accepted(persisted_seqs).await
    }

    pub(super) fn fail_in_flight(&mut self, target: u32) {
        if let Some(queue) = self.windows.get_mut(&target) {
            queue.fail_in_flight();
        }
    }

    pub(super) fn is_credit_stalled(&self, target: u32) -> bool {
        self.windows
            .get(&target)
            .is_some_and(|q| q.has_unacked() && q.credits() == 0 && q.in_flight_seqs.is_empty())
    }

    /// Reclassifies all in-memory unacked items against an updated
    /// [`PartitionMap`], moving items whose domain owner changed to their new
    /// target window, persisting any `CreditWindow` overflow to SQLite (even
    /// under `durability=off`), and returning any items now owned by
    /// `local_partition`.
    pub(super) async fn reclassify_all(
        &mut self,
        map: &PartitionMap,
        local_partition: u32,
    ) -> Result<Vec<(u64, ForwardEnvelope)>, SpillFailure> {
        let targets: Vec<u32> = self.windows.keys().copied().collect();
        let mut drained = Vec::new();
        for target in targets {
            if let Some(mut queue) = self.windows.remove(&target) {
                let (items, bytes) = queue.drain_all_unacked();
                self.in_memory_bytes = self.in_memory_bytes.saturating_sub(bytes);
                drained.extend(items);
            }
        }
        let mut local_items = Vec::new();
        let mut spill_overflow = Vec::new();
        for (seq, link, est_bytes) in drained {
            let owner = map.owner_of(&link.domain_key).partition;
            if owner == local_partition {
                self.in_memory_domains.remove(&seq);
                local_items.push((seq, link));
                continue;
            }
            let queue = self.windows.entry(owner).or_default();
            match queue.push(seq, link, est_bytes) {
                Ok(()) => {
                    self.in_memory_bytes = self.in_memory_bytes.saturating_add(est_bytes);
                }
                Err(overflow_link) => {
                    self.loaded_seqs.remove(&seq);
                    self.in_memory_domains.remove(&seq);
                    spill_overflow.push((seq, *overflow_link));
                }
            }
        }
        if let Err(err) = self.persist_or_fail_spill_overflow(spill_overflow).await {
            return Err(self.abandon_local(err, &local_items));
        }
        Ok(local_items)
    }

    /// Distinct domain keys among all unacked (in-memory and spilled) links
    /// currently targeting `target` under `map`.
    pub(super) async fn domains_for_target(
        &self,
        target: u32,
        map: &PartitionMap,
    ) -> Result<Vec<String>, String> {
        let mut domains = BTreeSet::new();
        if let Some(queue) = self.windows.get(&target) {
            for seq in queue.in_flight_seqs.iter().chain(queue.pending_seqs.iter()) {
                if let Some(dk) = self.in_memory_domains.get(seq) {
                    domains.insert(dk.clone());
                }
            }
        }
        if self.spilled_count > 0
            && let Some(store) = self.store.as_ref()
        {
            domains.extend(store.domains_for_target(target, map.clone()).await?);
        }
        Ok(domains.into_iter().collect())
    }

    /// Keep known keys even when the spilled rows cannot all be read.
    pub(super) async fn collect_unacked_domains(
        &self,
        mut domains: ReportDomains,
    ) -> ReportDomains {
        domains.extend(self.in_memory_domains.values());
        if self.spilled_count > 0
            && let Some(store) = self.store.as_ref()
        {
            return store.report_domains(domains).await;
        }
        domains
    }

    /// Flushes any unpersisted in-memory outbox links and buffered inbox/channel
    /// items into `forward-outbox.sqlite` before exiting on forwarder
    /// replacement (`run.resume`) so the replacement task recovers 100% of
    /// undelivered links without poisoning `incomplete_forwards` (#4478).
    pub(super) async fn flush_for_replacement(
        &mut self,
        extra_items: Vec<RoutedCrawlRequest>,
    ) -> Result<(), SpillFailure> {
        let mut to_persist: Vec<(u64, ForwardEnvelope)> = Vec::new();
        if !self.unpersisted_loaded.is_empty() {
            for queue in self.windows.values_mut() {
                let (drained, _) = queue.drain_all_unacked();
                for (seq, link, _) in drained {
                    if self.unpersisted_loaded.remove(&seq) {
                        to_persist.push((seq, link));
                    } else {
                        // Loading this row removed it from the spill count. The
                        // durable copy remains even when the new write fails.
                        self.spilled_count = self.spilled_count.saturating_add(1);
                    }
                }
            }
            self.windows.clear();
            self.in_memory_domains.clear();
            self.in_memory_bytes = 0;
            self.loaded_seqs.clear();
        }
        for item in extra_items {
            let seq = self.next_seq;
            self.next_seq = self.next_seq.saturating_add(1);
            to_persist.push((seq, item_into_envelope(item)));
        }
        if to_persist.is_empty() {
            return Ok(());
        }
        let count = to_persist.len();
        let mut domains = ReportDomains::new(self.policy.report_domain_bytes);
        domains.extend(to_persist.iter().map(|(_, link)| &link.domain_key));
        match self.persist_entries(to_persist).await {
            Ok(()) => {
                self.spilled_count = self.spilled_count.saturating_add(count);
                Ok(())
            }
            Err(error) => Err(SpillFailure {
                reason: ForwardingIncompleteReason::OutboxSpillFailed,
                detail: format!(
                    "failed flushing {count} forwarded link(s) to outbox during forwarder replacement: {error}"
                ),
                dropped_count: count,
                dropped_domains: domains,
            }),
        }
    }

    pub(super) fn total_unacked_count(&self) -> usize {
        let mem: usize = self.windows.values().map(TargetQueue::unacked_len).sum();
        mem.saturating_add(self.spilled_count)
    }

    pub(super) fn has_unacked(&self) -> bool {
        self.spilled_count > 0 || self.windows.values().any(TargetQueue::has_unacked)
    }

    pub(super) fn has_spilled(&self) -> bool {
        self.spilled_count > 0
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests drive ForwardOutbox SQLite spill, WAL switching, delete failures, and replacement flushes directly"
)]
pub(super) mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_engine::run_state::Durability;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::foxhound::frontier::HttpMethod;
    use goodfetch_protocol::run::RunId;
    use goodfetch_protocol::run::durability::MEMORY_BUDGET;
    use goodfetch_test_support::TestEnv;
    use rusqlite::Connection;

    use super::store::FORWARD_OUTBOX_SCHEMA;
    use super::*;
    use crate::rendezvous::PartitionSlot;

    pub(in super::super) fn slot(partition: u32, member: &str, run_id: &str) -> PartitionSlot {
        PartitionSlot {
            partition,
            member: member.to_owned(),
            run_id: RunId::parse(run_id).unwrap(),
            peer_address: format!("{member}:9671"),
        }
    }

    pub(in super::super) fn forwarded_items(
        count: usize,
        domain: &str,
        target_partition: u32,
    ) -> Vec<RoutedCrawlRequest> {
        (1..=count)
            .map(|i| RoutedCrawlRequest {
                request: goodfetch_crawl::partition::TransferredCrawlRequest {
                    url: format!("https://{domain}/page-{i}"),
                    label: "page".to_owned(),
                    payload: None,
                    method: HttpMethod::get(),
                    headers: BTreeMap::new(),
                    secret_headers: BTreeMap::new(),
                    body: None,
                    key: None,
                    priority: 0,
                    forefront: false,
                    depth: 1,
                    is_seed: false,
                    attempts: 0,
                    retried_from: 0,
                },
                domain_key: domain.to_owned(),
                target_partition,
                map_epoch: 1,
            })
            .collect()
    }

    #[tokio::test]
    async fn outbox_spill_and_reload_preserves_headers_secret_headers_key_depth_and_accounts_bytes()
    {
        use goodfetch_protocol::foxhound::frontier::HttpBody;
        use goodfetch_protocol::page::request::SecretHeader;

        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let env = TestEnv::new();
        let mut map = PartitionMap::new(
            1,
            vec![
                slot(0, "part-0", "hdr-spill-p0"),
                slot(1, "part-1", "hdr-spill-p1"),
            ],
        );
        map.domain_overrides.insert("beta.test".to_owned(), 1);

        let base = ForwardEnvelope {
            request: goodfetch_crawl::partition::TransferredCrawlRequest {
                url: "https://beta.test/page".to_owned(),
                label: "page".to_owned(),
                payload: None,
                method: HttpMethod::get(),
                headers: BTreeMap::new(),
                secret_headers: BTreeMap::new(),
                body: None,
                key: None,
                priority: 0,
                forefront: false,
                depth: 2,
                is_seed: false,
                attempts: 0,
                retried_from: 0,
            },
            domain_key: "beta.test".to_owned(),
        };
        let mut rich = base.clone();
        rich.request
            .headers
            .insert("x-custom".to_owned(), "header-value-12345".to_owned());
        rich.request.secret_headers.insert(
            "Authorization".to_owned(),
            SecretHeader::Value {
                prefix: Some("Bearer ".to_owned()),
                placeholder: "${secret:api_token}".to_owned(),
            },
        );
        rich.request.body = Some(HttpBody::new(vec![b'x'; 128]));
        rich.request.key = Some("decl-key-1".to_owned());
        assert!(
            estimate_envelope_bytes(&rich) > estimate_envelope_bytes(&base) + 128,
            "byte estimate must include headers, secret_headers, body, and key"
        );

        let policy = ForwardDurabilityPolicy::from_run_state(Durability::FULL, 0);
        let mut outbox = ForwardOutbox::new(Some(env.folder()), policy, owner.blocking_threads());
        let routed = RoutedCrawlRequest {
            request: rich.request.clone(),
            domain_key: rich.domain_key.clone(),
            target_partition: 1,
            map_epoch: 1,
        };
        assert_eq!(outbox.enqueue(vec![routed], &map, 0).await.unwrap(), []);
        assert_eq!(outbox.spilled_count, 1);
        drop(outbox);

        let mut reloaded = ForwardOutbox::new(Some(env.folder()), policy, owner.blocking_threads());
        reloaded.recover_pending().await.unwrap();
        assert_eq!(reloaded.refill_from_spill(&map, 0).await.unwrap(), []);
        let (_seqs, batch) = reloaded.take_batch(1).expect("reloaded batch");
        assert_eq!(batch, vec![rich]);
        owner.stop().await;
    }

    #[tokio::test]
    async fn partial_spill_budget_memory_recovery_and_durability_off_policy() {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let mut map = PartitionMap::new(
            2,
            vec![
                slot(0, "part-0", "fwd-budget-p0"),
                slot(2, "part-2", "fwd-budget-p2"),
            ],
        );
        map.domain_overrides.insert("beta.test".to_owned(), 2);

        // 1. Partial-spill budget bounds in-memory bytes and spills excess to SQLite.
        let env_partial = TestEnv::new();
        let partial_policy = ForwardDurabilityPolicy::from_run_state(Durability::BATCH, 2048);
        {
            let mut outbox_p = ForwardOutbox::new(
                Some(env_partial.folder()),
                partial_policy,
                owner.blocking_threads(),
            );
            let _ = outbox_p
                .enqueue(forwarded_items(65, "beta.test", 2), &map, 0)
                .await
                .unwrap();
            assert!(outbox_p.in_memory_bytes <= 2048);
            assert!(outbox_p.spilled_count > 0);
            assert_eq!(outbox_p.total_unacked_count(), 65);
        }
        // 2. Restart recovery under memory budget reloads all 65 into memory.
        let mem_policy = ForwardDurabilityPolicy::from_run_state(Durability::BATCH, MEMORY_BUDGET);
        let mut recovered_mem = ForwardOutbox::new(
            Some(env_partial.folder()),
            mem_policy,
            owner.blocking_threads(),
        );
        recovered_mem.recover_pending().await.unwrap();
        assert_eq!(recovered_mem.refill_from_spill(&map, 0).await.unwrap(), []);
        assert_eq!(recovered_mem.total_unacked_count(), 65);
        assert_eq!(recovered_mem.spilled_count, 0);

        // 3. `durability: off` within memory budget does not write SQLite.
        let env_off = TestEnv::new();
        let off_policy = ForwardDurabilityPolicy::from_run_state(Durability::OFF, MEMORY_BUDGET);
        let mut outbox_off =
            ForwardOutbox::new(Some(env_off.folder()), off_policy, owner.blocking_threads());
        let _ = outbox_off
            .enqueue(forwarded_items(10, "beta.test", 2), &map, 0)
            .await
            .unwrap();
        assert_eq!(outbox_off.spilled_count, 0);
        assert!(!env_off.folder().join(FORWARD_OUTBOX_FILE).exists());
        owner.stop().await;
    }

    pub(in crate::coordinator::forwarder) fn locked_outbox(env: &TestEnv) -> Connection {
        let path = env.folder().join(FORWARD_OUTBOX_FILE);
        let other = Connection::open(&path).unwrap();
        other.execute_batch(FORWARD_OUTBOX_SCHEMA).unwrap();
        let initial_mode: String = other
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(initial_mode.to_ascii_lowercase(), "delete");
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        // Confirm that the pending writer blocks a WAL switch before
        // handing its still-open transaction to the release thread.
        let probe = Connection::open(&path).unwrap();
        probe.busy_timeout(Duration::ZERO).unwrap();
        let busy = goodfetch_engine::sqlite_wal::enter(&probe, Duration::ZERO).unwrap_err();
        assert_eq!(
            busy.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        other
    }

    #[tokio::test]
    async fn forward_outbox_switches_to_wal_beside_concurrent_write_lock() {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let env = TestEnv::new();
        let path = env.folder().join(FORWARD_OUTBOX_FILE);
        let other = locked_outbox(&env);
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            other.execute_batch("COMMIT").unwrap();
        });

        let mut map = PartitionMap::new(
            1,
            vec![
                slot(0, "part-0", "fwd-wal-p0"),
                slot(1, "part-1", "fwd-wal-p1"),
            ],
        );
        map.domain_overrides.insert("beta.test".to_owned(), 1);
        let policy = ForwardDurabilityPolicy::from_run_state(Durability::FULL, 0);
        let mut outbox = ForwardOutbox::new(Some(env.folder()), policy, owner.blocking_threads());
        let _ = outbox
            .enqueue(forwarded_items(2, "beta.test", 1), &map, 0)
            .await
            .unwrap();
        release.join().unwrap();
        drop(outbox);

        let verify = Connection::open(&path).unwrap();
        let mode: String = verify
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        let mut recovered =
            ForwardOutbox::new(Some(env.folder()), policy, owner.blocking_threads());
        recovered.recover_pending().await.unwrap();
        assert_eq!(recovered.refill_from_spill(&map, 0).await.unwrap(), []);
        assert_eq!(recovered.total_unacked_count(), 2);
        owner.stop().await;
    }

    #[tokio::test]
    async fn outbox_persist_spill_reload_delete_failure_and_replacement_flush() {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let mut map = PartitionMap::new(
            1,
            vec![
                slot(0, "part-0", "outbox-seam-p0"),
                slot(1, "part-1", "outbox-seam-p1"),
            ],
        );
        map.domain_overrides.insert("beta.test".to_owned(), 1);
        map.domain_overrides.insert("gamma.test".to_owned(), 1);

        // 1. Persist, spill under zero budget, reload batch, and acknowledge cleanly.
        let env_spill = TestEnv::new();
        let spill_policy = ForwardDurabilityPolicy::from_run_state(Durability::FULL, 0);
        let mut outbox = ForwardOutbox::new(
            Some(env_spill.folder()),
            spill_policy,
            owner.blocking_threads(),
        );
        assert_eq!(
            outbox
                .enqueue(forwarded_items(3, "beta.test", 1), &map, 0)
                .await
                .unwrap(),
            []
        );
        assert_eq!(outbox.in_memory_bytes, 0);
        assert_eq!(outbox.spilled_count, 3);
        assert_eq!(outbox.refill_from_spill(&map, 0).await.unwrap(), []);
        assert_eq!(outbox.spilled_count, 0);
        let (_seqs, batch) = outbox.take_batch(1).expect("reloaded batch");
        assert_eq!(batch.len(), 3);
        assert_eq!(outbox.acknowledge_batch(1, 3).await.unwrap(), 3);
        assert!(!outbox.has_unacked());

        // 2. Delete failure while other links wait returns DeleteFailure and retains rows.
        let env_del = TestEnv::new();
        let batch_policy =
            ForwardDurabilityPolicy::from_run_state(Durability::BATCH, MEMORY_BUDGET);
        let mut del_outbox = ForwardOutbox::new(
            Some(env_del.folder()),
            batch_policy,
            owner.blocking_threads(),
        );
        let _ = del_outbox
            .enqueue(forwarded_items(1, "beta.test", 1), &map, 0)
            .await
            .unwrap();
        let _ = del_outbox
            .enqueue(forwarded_items(1, "gamma.test", 1), &map, 0)
            .await
            .unwrap();
        let conn = Connection::open(env_del.folder().join(FORWARD_OUTBOX_FILE)).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER deny_outbox_delete BEFORE DELETE ON pending_forwards
             BEGIN SELECT RAISE(ABORT, 'delete refused'); END;",
        )
        .unwrap();
        drop(conn);
        let mut del_outbox2 = ForwardOutbox::new(
            Some(env_del.folder()),
            ForwardDurabilityPolicy::from_run_state(Durability::FULL, 0),
            owner.blocking_threads(),
        );
        del_outbox2.recover_pending().await.unwrap();
        assert_eq!(del_outbox2.prior_state(), PriorOutbox::Counted);
        let mut single_map = map.clone();
        single_map
            .domain_overrides
            .insert("alpha.test".to_owned(), 0);
        let local = del_outbox2
            .enqueue(forwarded_items(1, "alpha.test", 0), &single_map, 0)
            .await
            .unwrap();
        let local_seqs: Vec<u64> = local.iter().map(|(seq, _)| *seq).collect();
        let del_err = del_outbox2
            .mark_local_admitted(&local_seqs)
            .await
            .unwrap_err();
        assert!(
            del_err.detail.contains("delete refused"),
            "{}",
            del_err.detail
        );

        // 3. Replacement flush under `durability: off` persists unpersisted + extra items.
        let env_flush = TestEnv::new();
        let off_policy = ForwardDurabilityPolicy::from_run_state(Durability::OFF, MEMORY_BUDGET);
        let mut flush_outbox = ForwardOutbox::new(
            Some(env_flush.folder()),
            off_policy,
            owner.blocking_threads(),
        );
        let _ = flush_outbox
            .enqueue(forwarded_items(2, "beta.test", 1), &map, 0)
            .await
            .unwrap();
        assert_eq!(flush_outbox.unpersisted_count(), 2);
        flush_outbox
            .flush_for_replacement(forwarded_items(3, "gamma.test", 1))
            .await
            .unwrap();
        assert_eq!(flush_outbox.unpersisted_count(), 0);
        drop(flush_outbox);

        let mut successor = ForwardOutbox::new(
            Some(env_flush.folder()),
            off_policy,
            owner.blocking_threads(),
        );
        successor.recover_pending().await.unwrap();
        assert_eq!(successor.total_unacked_count(), 5);
        assert_eq!(
            successor.domains_for_target(1, &map).await.unwrap(),
            vec!["beta.test".to_owned(), "gamma.test".to_owned()]
        );

        // 4. Replacement flush without a run folder fails closed with SpillFailure.
        let mut no_folder = ForwardOutbox::new(None, off_policy, owner.blocking_threads());
        let _ = no_folder
            .enqueue(forwarded_items(2, "beta.test", 1), &map, 0)
            .await
            .unwrap();
        let err = no_folder
            .flush_for_replacement(Vec::new())
            .await
            .unwrap_err();
        assert_eq!(err.dropped_count, 2);
        assert!(err.dropped_domains.keys.contains("beta.test"));

        owner.stop().await;
    }
}
