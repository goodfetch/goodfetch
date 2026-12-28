//! Consolidated Partition forwarding balance rules (ADRs 0054, 0055, and 0066;
//! #4478, #5143).
//!
//! Owns all forwarding balance invariants, domain-budget accounting and
//! diagnostic trimming ([`budget`]), settlement validation and
//! revision/permanent-loss monotonicity, `Observed` versus `Confirmed` balance
//! merges, Lead-only deferred outcome reconciliation and wire-ingress
//! rejection, outgoing registration payload sanitization, poll retry evidence
//! compaction ([`evidence`]), source-Partition settlement progression and
//! recovery construction, and Run report completeness projection ([`report`])
//! while keeping wire structs in [`crate::store`] and [`crate::handoff`]
//! byte-compatible.

mod budget;
mod evidence;
mod report;
#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests use #[tokio::test] for async UserStore and handler round-trips"
)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_engine::CallError;
use goodfetch_protocol::foxhound::crawl::PARTITION_FORWARD_INCOMPLETE;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::RunId;
use serde_json::Value;

pub(super) use self::budget::{
    DomainBudget, ReportDomains, report_domain_bytes_for_record, report_domain_bytes_from_resolved,
    trim_diagnostic, trim_failure, trim_forward_status, trim_retry_failure,
};
pub(super) use self::evidence::ForwardingEvidence;
pub(super) use self::report::apply_incomplete_forwards_to_report;
use crate::handoff::{
    ForwardRecoveredRequest, ForwardStatusResponse, ReportIncompleteForwardRequest,
};
use crate::rendezvous::PartitionMap;
use crate::store::{
    ForwardingIncompleteReason, ForwardingIncompleteRecord, ForwardingOutcome,
    ForwardingSettlement, PartitionedCrawlRecord,
};

// ---------------------------------------------------------------------------
// Crawl-wide forwarding trimming
// ---------------------------------------------------------------------------

pub(super) fn trim_forwarding(record: &mut PartitionedCrawlRecord, domain_bytes: u64) {
    // Charge every copy held across sources against one array budget.
    // Keeping a key in one snapshot cannot make its other copies free.
    let mut budget = DomainBudget::new(domain_bytes);
    for failure in &mut record.incomplete_forwards {
        let settlement = record
            .forwarding_settlements
            .iter_mut()
            .find(|s| !s.recovered && s.same_worker(failure));
        trim_failure(failure, settlement, &mut budget);
        if domain_bytes == 0 {
            failure.message = format!("Forwarding ended with reason {}", failure.reason);
        }
    }
}

pub(super) fn trim_record_forwarding(record: &mut PartitionedCrawlRecord) {
    if !record.incomplete_forwards.is_empty() {
        let budget = report_domain_bytes_for_record(record);
        trim_forwarding(record, budget);
    }
}

// ---------------------------------------------------------------------------
// Settlement invariants and wire-ingress validation
// ---------------------------------------------------------------------------

impl ForwardingSettlement {
    fn outcome(&self, failure: Option<&ForwardingIncompleteRecord>) -> ForwardingOutcome {
        if let Some(deferred) = self.deferred {
            return deferred;
        }
        match failure {
            None => ForwardingOutcome::Recovered,
            Some(entry) => ForwardingOutcome::Incomplete {
                pending: self.pending(entry),
                count_unknown: self.count_unknown,
                reason: entry.reason,
            },
        }
    }

    fn confirms(&self, previous: &Self, failure: Option<&ForwardingIncompleteRecord>) -> bool {
        self.revision == previous.revision
            && self.deferred.is_none()
            && self.lost == previous.lost
            && previous.deferred == Some(self.outcome(failure))
    }

    fn lost_count(&self) -> u64 {
        self.lost.values().copied().fold(0, u64::saturating_add)
    }

    fn pending(&self, failure: &ForwardingIncompleteRecord) -> u64 {
        failure.undelivered_count.saturating_sub(self.lost_count())
    }

    fn same_worker(&self, entry: &ForwardingIncompleteRecord) -> bool {
        entry.source_run_id == self.source_run_id
            && entry.source_partition == self.source_partition
            && entry.reason != ForwardingIncompleteReason::ForwarderClosed
    }

    fn same_source(&self, other: &Self) -> bool {
        self.source_run_id == other.source_run_id && self.source_partition == other.source_partition
    }

    fn advances(&self, previous: &Self) -> bool {
        self.revision > previous.revision && self.preserves_losses(previous)
    }

    fn preserves_losses(&self, previous: &Self) -> bool {
        previous
            .lost
            .iter()
            .all(|(reason, count)| self.lost.get(reason) >= Some(count))
    }

    fn belongs_to(&self, record: &PartitionedCrawlRecord) -> bool {
        record.has_source(&self.source_run_id, self.source_partition)
    }

    /// Validate the two halves of the worker snapshot before allowing it to
    /// replace anything. In particular only an explicit recovery can erase
    /// the previous terminal outcome.
    fn matches(&self, failure: Option<&ForwardingIncompleteRecord>) -> bool {
        if self.revision == 0
            || self
                .lost
                .contains_key(&ForwardingIncompleteReason::ForwarderClosed)
        {
            return false;
        }
        let Some(entry) = failure else {
            return self.recovered
                && self.lost.is_empty()
                && self.lost_domains.is_empty()
                && self.unclassified.is_none()
                && !self.count_unknown;
        };
        !self.recovered
            && self.same_worker(entry)
            && self
                .unclassified
                .as_ref()
                .is_none_or(|legacy| self.same_worker(legacy))
            && self.lost_domains.len() == entry.domains.len()
            && self
                .lost
                .values()
                .copied()
                .try_fold(0u64, u64::checked_add)
                .is_some_and(|lost| lost <= entry.undelivered_count)
    }
}

fn reject_deferred(
    settlement: &ForwardingSettlement,
    message: &'static str,
) -> Result<(), CallError> {
    if settlement.deferred.is_some() {
        return Err(CallError::protocol(ProtocolFailure::InvalidParams, message));
    }
    Ok(())
}

/// Reject Lead-only `deferred` forwarding outcomes on incoming
/// `partition.register` payloads (ADRs 0054 and 0055).
pub(super) fn validate_registration_ingress(
    record: &PartitionedCrawlRecord,
) -> Result<(), CallError> {
    for worker in &record.forwarding_settlements {
        reject_deferred(
            worker,
            "a registration cannot supply a deferred forwarding outcome",
        )?;
    }
    Ok(())
}

/// Validate a confirmed worker failure/settlement pair before committing it on
/// `partition.report_incomplete_forward`, `partition.forward_recovered`, or
/// local terminal reporting.
pub(super) fn validate_confirmed_settlement(
    entry: Option<&ForwardingIncompleteRecord>,
    settlement: Option<&ForwardingSettlement>,
) -> Result<(), CallError> {
    if let Some(worker) = settlement {
        reject_deferred(worker, "invalid forwarding settlement")?;
        if !worker.matches(entry) {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                "invalid forwarding settlement",
            ));
        }
    }
    Ok(())
}

/// Validate an incoming `partition.report_incomplete_forward` wire payload.
pub(super) fn validate_incomplete_report_ingress(
    req: &ReportIncompleteForwardRequest,
) -> Result<(), CallError> {
    validate_confirmed_settlement(Some(&req.record), req.settlement.as_ref())
}

/// Validate an incoming `partition.forward_recovered` wire payload.
pub(super) fn validate_recovery_ingress(req: &ForwardRecoveredRequest) -> Result<(), CallError> {
    validate_confirmed_settlement(None, Some(&req.settlement))
}

/// Validate and normalize a `partition.forward_status` reply from a source
/// Partition (preserving older-minor single-slot `ForwarderClosed` placement
/// and independent `recovery` replies while rejecting Lead-only `deferred`
/// outcomes and contradictory evidence).
pub(super) fn validate_forward_status_response(
    mut status: ForwardStatusResponse,
    source_run_id: &RunId,
    source_partition: u32,
) -> Result<ForwardStatusResponse, CallError> {
    use ForwardingIncompleteReason::ForwarderClosed;

    // A single refusal can occupy the original slot for earlier peers.
    // The second slot is exclusively for a separate refusal total.
    let worker_failure = status
        .incomplete
        .as_ref()
        .filter(|entry| entry.reason != ForwarderClosed);
    if status.refused.as_ref().is_some_and(|entry| {
        entry.reason != ForwarderClosed || (status.incomplete.is_some() && worker_failure.is_none())
    }) || status
        .incomplete
        .iter()
        .chain(&status.refused)
        .any(|entry| {
            entry.source_run_id != *source_run_id || entry.source_partition != source_partition
        })
    {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "invalid forwarder status failure slots",
        ));
    }
    if let Some(worker) = &status.settlement {
        reject_deferred(
            worker,
            "a forwarder status cannot supply a deferred forwarding outcome",
        )?;
        if worker.source_run_id != *source_run_id
            || worker.source_partition != source_partition
            || !worker.matches(worker_failure)
        {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                "invalid forwarder status settlement",
            ));
        }
    }
    if let Some(recovery) = status.recovery.take() {
        reject_deferred(
            &recovery,
            "a forwarder recovery cannot supply a deferred forwarding outcome",
        )?;
        let Some(failure) = worker_failure else {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                "recovery slot requires a remaining failure",
            ));
        };
        if status.pending != 0
            || status.settlement.is_some()
            || !recovery.same_worker(failure)
            || recovery.lost_domains_truncated
            || !recovery.matches(None)
        {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                "contradictory forwarder recovery evidence",
            ));
        }
        // A recovery consumes no failure. Merge the remaining legacy loss
        // and any cumulative refusal through the usual independent slots.
        status.settlement = Some(recovery);
    }
    Ok(status)
}

// ---------------------------------------------------------------------------
// Merge rules, Lead-only deferred reconciliation, and registration sanitization
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ForwardingUpdate {
    /// A poll can reveal losses before it can establish delivery.
    Observed,
    /// Direct reports, settled sources in a final poll, and the publication
    /// of an already committed result can confirm a deferred outcome.
    Confirmed,
}

fn take_worker_failure(
    worker: &ForwardingSettlement,
    failures: &mut Vec<ForwardingIncompleteRecord>,
) -> Option<ForwardingIncompleteRecord> {
    if worker.recovered {
        return None;
    }
    let index = failures
        .iter()
        .position(|entry| worker.same_worker(entry))?;
    Some(failures.remove(index))
}

/// Validate source ownership and merge a confirmed forwarding report into
/// `record`, returning whether the settlement advanced.
pub(super) fn merge_confirmed_forwarding(
    record: &mut PartitionedCrawlRecord,
    entry: Option<ForwardingIncompleteRecord>,
    settlement: Option<ForwardingSettlement>,
) -> Result<bool, CallError> {
    if settlement.as_ref().is_some_and(|s| !s.belongs_to(record)) {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "unknown forwarding source",
        ));
    }
    Ok(merge_forwarding(
        record,
        entry,
        settlement,
        ForwardingUpdate::Confirmed,
    ))
}

pub(super) fn merge_forwarding(
    record: &mut PartitionedCrawlRecord,
    incoming: impl IntoIterator<Item = ForwardingIncompleteRecord>,
    settlements: impl IntoIterator<Item = ForwardingSettlement>,
    update: ForwardingUpdate,
) -> bool {
    let domain_bytes = report_domain_bytes_for_record(record);
    let mut remaining: Vec<_> = incoming.into_iter().collect();
    let mut advanced = false;
    for mut next in settlements {
        // Consume both halves before checking the revision. Rejecting a
        // stale pair must never transform its failure into a legacy one.
        let failure = take_worker_failure(&next, &mut remaining);
        if !next.belongs_to(record) || !next.matches(failure.as_ref()) {
            continue;
        }
        if let Some(legacy) = next.unclassified.take() {
            remaining.push(*legacy);
        }
        advanced |= merge_worker(record, next, failure, update);
    }
    for entry in remaining {
        merge_unversioned(record, entry);
    }
    trim_forwarding(record, domain_bytes);
    advanced
}

fn merge_worker(
    record: &mut PartitionedCrawlRecord,
    mut next: ForwardingSettlement,
    failure: Option<ForwardingIncompleteRecord>,
    update: ForwardingUpdate,
) -> bool {
    let previous = record
        .forwarding_settlements
        .iter()
        .position(|saved| next.same_source(saved));
    let prior = record
        .incomplete_forwards
        .iter()
        .position(|entry| next.same_worker(entry));
    if let Some(index) = previous {
        let saved = &mut record.forwarding_settlements[index];
        let confirms =
            matches!(update, ForwardingUpdate::Confirmed) && next.confirms(saved, failure.as_ref());
        if !next.advances(saved) && !confirms {
            return false;
        }
        if matches!(update, ForwardingUpdate::Observed)
            && !saved.recovered
            && let Some(entry) = prior
        {
            let old = &mut record.incomplete_forwards[entry];
            let pending = failure.as_ref().map_or(0, |new| next.pending(new));
            if next.recovered || pending < saved.pending(old) {
                saved.revision = next.revision;
                saved.deferred = Some(next.outcome(failure.as_ref()));
                if let Some(new) = failure {
                    retain_losses(saved, old, next, new);
                }
                return false;
            }
            if saved.count_unknown && !next.count_unknown {
                next.deferred = Some(next.outcome(failure.as_ref()));
                next.count_unknown = true;
            }
        }
    }
    // A recovery advances the revision even when the remaining failure
    // has no typed predecessor. Such a loss survives independently.
    let previous = previous.map(|index| record.forwarding_settlements.remove(index));
    let prior = prior.map(|index| record.incomplete_forwards.remove(index));
    let legacy = match previous {
        Some(saved) if !saved.recovered => saved.unclassified,
        _ => prior.map(Box::new),
    };
    if let Some(entry) = failure {
        next.unclassified = legacy;
        record.incomplete_forwards.push(entry);
    } else if let Some(entry) = legacy {
        record.incomplete_forwards.push(*entry);
    }
    record.forwarding_settlements.push(next);
    true
}

fn retain_losses(
    saved: &mut ForwardingSettlement,
    old: &mut ForwardingIncompleteRecord,
    next: ForwardingSettlement,
    new: ForwardingIncompleteRecord,
) {
    saved.count_unknown |= next.count_unknown;
    if next.lost == saved.lost {
        return;
    }
    old.undelivered_count = saved.pending(old).saturating_add(next.lost_count());
    saved.lost = next.lost;
    saved.lost_domains_truncated |= next.lost_domains_truncated;
    old.domains_truncated |= saved.lost_domains_truncated;
    let mut append = next.lost_domains;
    let mut losses: BTreeSet<_> = new
        .domains
        .iter()
        .zip(&append)
        .filter_map(|(name, lost)| lost.then_some(name.as_str()))
        .collect();
    for (name, flag) in old.domains.iter().zip(&mut saved.lost_domains) {
        if losses.remove(name.as_str()) {
            *flag = true;
        }
    }
    // Reuse the flags to move each new name once in source order.
    for (name, keep) in new.domains.iter().zip(&mut append) {
        *keep = losses.remove(name.as_str());
    }
    for (name, keep) in new.domains.into_iter().zip(append) {
        if keep {
            old.domains.push(name);
            saved.lost_domains.push(true);
        }
    }
}

fn merge_unversioned(record: &mut PartitionedCrawlRecord, mut entry: ForwardingIncompleteRecord) {
    use ForwardingIncompleteReason::ForwarderClosed;

    if let Some(worker) = record
        .forwarding_settlements
        .iter_mut()
        .find(|worker| !worker.recovered && worker.same_worker(&entry))
    {
        worker.unclassified = Some(Box::new(entry));
        return;
    }
    let cumulative = entry.reason == ForwarderClosed;
    if let Some(existing) = record.incomplete_forwards.iter_mut().find(|e| {
        e.source_run_id == entry.source_run_id
            && e.source_partition == entry.source_partition
            && (e.reason == ForwarderClosed) == cumulative
    }) {
        // A legacy worker may report fewer outstanding links after a
        // retry. Refusals, in contrast, never entered the outbox.
        if cumulative && entry.undelivered_count < existing.undelivered_count {
            existing.domains_truncated |= entry.domains_truncated;
            return;
        }
        if cumulative || entry.undelivered_count == existing.undelivered_count {
            entry.domains_truncated |= existing.domains_truncated;
        }
        *existing = entry;
    } else {
        record.incomplete_forwards.push(entry);
    }
}

/// Remove a typed pair without dropping independent unclassified losses
/// or the cumulative refusals of a closed router.
fn discard_worker_balances(
    failures: &mut Vec<ForwardingIncompleteRecord>,
    settlements: &mut Vec<ForwardingSettlement>,
    discard: impl Fn(&ForwardingSettlement) -> bool,
) {
    for worker in settlements.extract_if(.., |worker| discard(worker)) {
        if !worker.recovered {
            failures.retain(|entry| !worker.same_worker(entry));
        }
        if let Some(legacy) = worker.unclassified {
            failures.push(*legacy);
        }
    }
}

/// A registration carries actual source reports. Only the Lead's local
/// store owns a balance synthesized while waiting for confirmation.
pub(super) fn registration_payload(mut record: PartitionedCrawlRecord) -> (PartitionMap, Value) {
    discard_worker_balances(
        &mut record.incomplete_forwards,
        &mut record.forwarding_settlements,
        |worker| worker.deferred.is_some(),
    );
    let payload = serde_json::to_value(&record).expect("invariant: PartitionedCrawlRecord encodes");
    (record.map, payload)
}

/// Project one Partition's wire `ForwardStatusResponse` from its optional live
/// forwarder snapshot and persisted crawl record, stripping Lead-only deferred
/// settlements while retaining independent unclassified losses and refusals.
pub(super) fn project_forwarder_status(
    live: Option<ForwardStatusResponse>,
    crawl: &PartitionedCrawlRecord,
    run_id: &RunId,
    partition: u32,
) -> Option<ForwardStatusResponse> {
    if live.as_ref().is_some_and(|s| s.pending > 0) {
        return live;
    }
    let known = live.is_some();
    let mut status = live.unwrap_or_default();
    let saved = crawl
        .forwarding_settlements
        .iter()
        .find(|s| s.source_run_id == *run_id && s.source_partition == partition);
    // A Lead can also serve as a source. Its conservative balance is
    // not a worker result and cannot confirm its own deferred drain.
    let deferred = saved.filter(|s| s.deferred.is_some());
    let saved = saved.filter(|s| s.deferred.is_none());
    // The live worker may retain more names than the shared crawl
    // budget allowed on disk. Prefer it at equal revision unless the
    // store also carries an unclassified loss or a drain watermark.
    if let Some(worker) = &status.settlement
        && saved.is_none_or(|s| {
            s.revision < worker.revision
                || (s.revision == worker.revision && !s.recovered && s.unclassified.is_none())
        })
    {
        return Some(status);
    }
    status.settlement = saved.cloned();
    let mut refused = status.refused.take().or_else(|| {
        status
            .incomplete
            .take()
            .filter(|entry| entry.reason == ForwardingIncompleteReason::ForwarderClosed)
    });
    status.incomplete = deferred.and_then(|s| s.unclassified.as_deref().cloned());
    for failure in &crawl.incomplete_forwards {
        if failure.source_run_id == *run_id && failure.source_partition == partition {
            if failure.reason != ForwardingIncompleteReason::ForwarderClosed {
                if deferred.is_some() {
                    continue;
                }
                status.incomplete = Some(failure.clone());
                // This unversioned remainder is independent of the
                // recovery. A delayed notice must not revive the drain.
                if saved.is_some_and(|s| s.recovered) {
                    status.recovery = status.settlement.take();
                }
            } else if refused
                .as_ref()
                .is_none_or(|current| current.undelivered_count < failure.undelivered_count)
            {
                refused = Some(failure.clone());
            }
        }
    }
    if status.incomplete.is_none() {
        status.incomplete = refused;
    } else {
        status.refused = refused;
    }
    (known || status.incomplete.is_some() || status.settlement.is_some()).then_some(status)
}

// ---------------------------------------------------------------------------
// Source-Partition settlement progression and recovery construction
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PreviousBalance {
    Settled,
    /// An earlier inspection counted an empty table but could not read it.
    Empty,
    /// The lower bound can be zero when even the row count was unavailable.
    Pending(usize),
}

/// Outbox inspection coverage for proving whether a previous pending balance
/// has drained.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PriorBalanceEvidence {
    Missing,
    Uncounted,
    Counted,
}

fn lost_count_usize(settlement: &ForwardingSettlement) -> usize {
    usize::try_from(settlement.lost_count()).unwrap_or(usize::MAX)
}

pub(super) fn build_incomplete_record(
    source_partition: u32,
    source_run_id: RunId,
    reason: ForwardingIncompleteReason,
    message: String,
    undelivered_count: usize,
    domains: ReportDomains,
) -> ForwardingIncompleteRecord {
    ForwardingIncompleteRecord {
        code: PARTITION_FORWARD_INCOMPLETE.name.to_owned(),
        message,
        source_partition,
        source_run_id,
        undelivered_count: u64::try_from(undelivered_count).unwrap_or(u64::MAX),
        domains: domains.keys.into_iter().collect(),
        domains_truncated: domains.truncated,
        reason,
    }
}

/// Read the previous outcome only after the predecessor released its outbox.
/// Keep permanent losses separate from rows a successor may recover.
pub(super) fn next_settlement(
    source_partition: u32,
    source_run_id: RunId,
    crawl: Option<&PartitionedCrawlRecord>,
    uncommitted: Option<(&ForwardingSettlement, &ForwardingIncompleteRecord)>,
    domains: Option<&mut ReportDomains>,
) -> (ForwardingSettlement, PreviousBalance) {
    let mut next = ForwardingSettlement {
        source_partition,
        source_run_id,
        revision: 1,
        recovered: false,
        lost: BTreeMap::new(),
        lost_domains: Vec::new(),
        lost_domains_truncated: false,
        count_unknown: false,
        unclassified: None,
        deferred: None,
    };
    let Some(crawl) = crawl else {
        return (next, PreviousBalance::Settled);
    };
    let prior = crawl
        .incomplete_forwards
        .iter()
        .find(|f| next.same_worker(f));
    let committed = crawl
        .forwarding_settlements
        .iter()
        .find(|s| next.same_source(s));
    let (previous, prior) = if let Some((settlement, record)) = uncommitted
        && committed.is_none_or(|saved| saved.revision < settlement.revision)
    {
        (settlement, Some(record))
    } else if let Some(saved) = committed {
        (saved, prior)
    } else {
        // An older peer recorded no distinction between durable rows and
        // lost links. An empty outbox cannot disprove that failure.
        return (next, PreviousBalance::Settled);
    };
    next.revision = previous.revision.saturating_add(1);
    next.lost.clone_from(&previous.lost);
    if let Some(previous_failure) = prior.filter(|_| !previous.recovered) {
        if let Some(domains) = domains {
            domains.truncated |= previous.lost_domains_truncated;
            domains.extend(
                previous_failure
                    .domains
                    .iter()
                    .zip(&previous.lost_domains)
                    .filter(|(_, lost)| **lost)
                    .map(|(name, _)| name),
            );
        }
        let pending = previous.pending(previous_failure);
        if pending > 0 || previous.count_unknown {
            return (
                next,
                PreviousBalance::Pending(usize::try_from(pending).unwrap_or(usize::MAX)),
            );
        }
        if previous_failure.undelivered_count == 0 {
            return (next, PreviousBalance::Empty);
        }
    }
    (next, PreviousBalance::Settled)
}

pub(super) struct IncompleteSettlementInput {
    pub(super) source_partition: u32,
    pub(super) source_run_id: RunId,
    pub(super) reason: ForwardingIncompleteReason,
    pub(super) detail: String,
    pub(super) lost: usize,
    pub(super) pending: usize,
    pub(super) prior_evidence: PriorBalanceEvidence,
    pub(super) prior: PreviousBalance,
    pub(super) settlement: ForwardingSettlement,
    pub(super) lost_domains: ReportDomains,
    pub(super) all_domains: ReportDomains,
}

/// Complete a terminal incomplete settlement and structured record after
/// collecting durable outbox domains.
pub(super) fn finish_incomplete_settlement(
    input: IncompleteSettlementInput,
) -> (ForwardingIncompleteRecord, ForwardingSettlement) {
    let mut settlement = input.settlement;
    settlement.count_unknown = input.prior_evidence == PriorBalanceEvidence::Uncounted;
    if input.lost > 0 {
        let total = settlement.lost.entry(input.reason).or_default();
        *total = total.saturating_add(u64::try_from(input.lost).unwrap_or(u64::MAX));
    }
    settlement.lost_domains_truncated = input.lost_domains.truncated && !settlement.lost.is_empty();
    let mut all = input.all_domains;
    // A missing or unreadable file says nothing about the previous rows.
    // Fresh losses are disjoint from that lower bound.
    let mut count = lost_count_usize(&settlement).saturating_add(input.pending);
    if input.prior_evidence != PriorBalanceEvidence::Counted
        && let PreviousBalance::Pending(lower) = input.prior
    {
        count = count.saturating_add(lower);
        settlement.count_unknown = true;
        all.truncated = true;
    }
    settlement.lost_domains = all
        .keys
        .iter()
        .map(|key| input.lost_domains.keys.contains(key))
        .collect();
    let message = match input.reason {
        ForwardingIncompleteReason::Cancelled => format!(
            "forwarding cancelled {} with {count} undelivered link(s)",
            input.detail
        ),
        ForwardingIncompleteReason::DeadlineExceeded => format!(
            "forwarding delivery deadline exceeded with {count} undelivered link(s): {}",
            input.detail
        ),
        _ => input.detail,
    };
    let record = build_incomplete_record(
        input.source_partition,
        input.source_run_id,
        input.reason,
        message,
        count,
        all,
    );
    (record, settlement)
}

/// Construct the post-drain recovery settlement or residual permanent-loss
/// outcome when a counted outbox retires a previous pending balance.
pub(super) fn build_recovery_settlement(
    source_partition: u32,
    source_run_id: RunId,
    crawl: Option<&PartitionedCrawlRecord>,
    uncommitted: Option<(&ForwardingSettlement, &ForwardingIncompleteRecord)>,
    report_domain_bytes: u64,
) -> Option<(Option<ForwardingIncompleteRecord>, ForwardingSettlement)> {
    let mut domains = ReportDomains::new(report_domain_bytes);
    let (mut next, prior) = next_settlement(
        source_partition,
        source_run_id.clone(),
        crawl,
        uncommitted,
        Some(&mut domains),
    );
    if matches!(prior, PreviousBalance::Settled) {
        return None;
    }
    let failure = if let Some(&reason) = next.lost.keys().next() {
        next.lost_domains = vec![true; domains.keys.len()];
        next.lost_domains_truncated = domains.truncated;
        Some(build_incomplete_record(
            source_partition,
            source_run_id,
            reason,
            "Some forwarded links could not be recovered".to_owned(),
            lost_count_usize(&next),
            domains,
        ))
    } else {
        next.recovered = true;
        None
    };
    Some((failure, next))
}
