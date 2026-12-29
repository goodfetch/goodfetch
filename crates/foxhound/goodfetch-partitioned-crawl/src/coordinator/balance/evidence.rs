//! Poll retry evidence compaction across storage failures for Partition
//! forwarding balances (ADRs 0054 and 0055; #4478, #5143).

use super::budget::{DomainBudget, report_domain_bytes_for_record, trim_failure};
use super::{ForwardingUpdate, merge_forwarding, merge_unversioned, take_worker_failure};
use crate::handoff::ForwardStatusResponse;
use crate::store::{
    ForwardingIncompleteReason, ForwardingIncompleteRecord, ForwardingSettlement,
    PartitionedCrawlRecord,
};

/// Never put a later revision on an uncommitted peak. A recovery can
/// still be committed between these results before the next write.
struct WorkerObservation {
    settlement: ForwardingSettlement,
    failure: Option<ForwardingIncompleteRecord>,
}

impl WorkerObservation {
    fn pending(&self) -> u64 {
        self.failure
            .as_ref()
            .map_or(0, |entry| self.settlement.pending(entry))
    }

    fn covers(&self, older: &Self) -> bool {
        // A failed inspection can count zero rows. Only a confirmed
        // recovery may retire that failure, just as on the writer.
        (older.settlement.recovered || !self.settlement.recovered)
            && self.pending() >= older.pending()
            && (self.settlement.count_unknown || !older.settlement.count_unknown)
    }

    fn trim(&mut self, budget: &mut DomainBudget) {
        if let Some(entry) = &mut self.failure {
            trim_failure(entry, Some(&mut self.settlement), budget);
        }
    }
}

struct UnpublishedWorker {
    peak: Option<WorkerObservation>,
    latest: WorkerObservation,
}

impl UnpublishedWorker {
    fn trim(&mut self, budget: &mut DomainBudget) {
        let Some(peak) = &mut self.peak else {
            return self.latest.trim(budget);
        };
        // Keep new permanent loss names if the pending peak is retired.
        // Otherwise the older pending report owns the names.
        let (first, second) = if self.latest.settlement.lost.is_empty() {
            (peak, &mut self.latest)
        } else {
            (&mut self.latest, peak)
        };
        first.trim(budget);
        second.trim(budget);
    }

    fn observe(&mut self, next: WorkerObservation) -> Option<()> {
        if !next.settlement.advances(&self.latest.settlement) {
            return Some(());
        }
        if self.peak.as_ref().is_some_and(|peak| next.covers(peak)) {
            self.peak = None;
        }
        let previous = std::mem::replace(&mut self.latest, next);
        if !self.latest.covers(&previous) {
            // A second decrease can make the intermediate balance relevant
            // after a delayed recovery. Return the actual storage error.
            if self.peak.is_some() {
                return None;
            }
            self.peak = Some(previous);
        }
        Some(())
    }
}

/// Validated source snapshots for a round or retry, bounded by the map
/// and one domain budget. The writer consumes each raw pair in order.
#[derive(Clone, Default)]
pub(in crate::coordinator) struct ForwardingEvidence {
    pub(super) failures: Vec<ForwardingIncompleteRecord>,
    pub(super) settlements: Vec<ForwardingSettlement>,
}

impl ForwardingEvidence {
    pub(in crate::coordinator) fn is_empty(&self) -> bool {
        self.failures.is_empty() && self.settlements.is_empty()
    }

    pub(in crate::coordinator) fn observe(
        &mut self,
        mut status: ForwardStatusResponse,
        budget: &mut DomainBudget,
    ) {
        if status.pending > 0 && status.settlement.is_none() {
            // A live overflow is still settling. A closed router's refusal
            // total is final for those links even while its successor works.
            status.incomplete = status
                .incomplete
                .filter(|entry| entry.reason == ForwardingIncompleteReason::ForwarderClosed);
        }
        if let Some(mut failure) = status.incomplete {
            trim_failure(&mut failure, status.settlement.as_mut(), budget);
            self.failures.push(failure);
        }
        if let Some(mut refused) = status.refused {
            trim_failure(&mut refused, None, budget);
            self.failures.push(refused);
        }
        self.settlements.extend(status.settlement);
    }

    fn merge(mut self, current: &mut PartitionedCrawlRecord, update: ForwardingUpdate) {
        // A waiting member can cause many identical polls. Compare the
        // complete pairs on the writer, including deferred outcomes and
        // legacy evidence, before rebuilding and trimming the same row.
        if self.settlements == current.forwarding_settlements
            && self.failures == current.incomplete_forwards
        {
            return;
        }
        self.failures
            .retain(|entry| current.has_source(&entry.source_run_id, entry.source_partition));
        merge_forwarding(current, self.failures, self.settlements, update);
    }

    pub(in crate::coordinator) fn for_retry(
        self,
        earlier: Option<Self>,
        mut current: PartitionedCrawlRecord,
    ) -> Option<Self> {
        let mut workers = Vec::<UnpublishedWorker>::new();
        let bytes = report_domain_bytes_for_record(&current);
        let committed = std::mem::take(&mut current.forwarding_settlements);
        current.incomplete_forwards.clear();
        for mut round in earlier.into_iter().chain([self]) {
            for mut settlement in round.settlements {
                let failure = take_worker_failure(&settlement, &mut round.failures);
                if let Some(legacy) = settlement.unclassified.take() {
                    round.failures.push(*legacy);
                }
                if !settlement.belongs_to(&current)
                    || committed
                        .iter()
                        .any(|saved| settlement.same_source(saved) && !settlement.advances(saved))
                {
                    continue;
                }
                let next = WorkerObservation {
                    settlement,
                    failure,
                };
                if let Some(worker) = workers
                    .iter_mut()
                    .find(|worker| worker.latest.settlement.same_source(&next.settlement))
                {
                    worker.observe(next)?;
                } else {
                    workers.push(UnpublishedWorker {
                        peak: None,
                        latest: next,
                    });
                }
            }
            for entry in round.failures {
                if current.has_source(&entry.source_run_id, entry.source_partition) {
                    merge_unversioned(&mut current, entry);
                }
            }
        }
        let mut retry = Self::default();
        let mut budget = DomainBudget::new(bytes);
        for mut worker in workers {
            worker.trim(&mut budget);
            for observation in worker.peak.into_iter().chain([worker.latest]) {
                retry.settlements.push(observation.settlement);
                retry.failures.extend(observation.failure);
            }
        }
        // A typed failure must precede any independent loss for its source.
        for mut entry in current.incomplete_forwards {
            trim_failure(&mut entry, None, &mut budget);
            retry.failures.push(entry);
        }
        Some(retry)
    }

    pub(in crate::coordinator) fn apply(
        self,
        earlier: Option<Self>,
        current: &mut PartitionedCrawlRecord,
        update: ForwardingUpdate,
    ) {
        if let Some(previous) = earlier {
            previous.merge(current, ForwardingUpdate::Observed);
        }
        self.merge(current, update);
    }
}
