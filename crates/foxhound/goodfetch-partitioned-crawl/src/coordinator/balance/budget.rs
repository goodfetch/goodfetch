//! Domain-budget byte accounting and diagnostic trimming for Partition
//! forwarding reports (ADRs 0054 and 0055; #4478, #5141, #5143).

use std::collections::BTreeSet;

use goodfetch_engine::settings::{Resolved, Values};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::foxhound::crawl::{
    CRAWL_FORWARDING_MAX_REPORT_DOMAIN_BYTES, DEFAULT_REPORT_DOMAIN_BYTES, MAX_REPORT_DOMAIN_BYTES,
};
use goodfetch_protocol::settings::SettingsLayer;
use serde_json::Value;

use crate::handoff::ForwardStatusResponse;
use crate::store::{ForwardingIncompleteRecord, ForwardingSettlement, PartitionedCrawlRecord};

/// Forwarding report domain-byte budget from resolved settings, decoupled from
/// durability policy resolution (#5141).
pub(in crate::coordinator) fn report_domain_bytes_from_resolved(resolved: &Resolved) -> u64 {
    resolved.get(&CRAWL_FORWARDING_MAX_REPORT_DOMAIN_BYTES)
}

/// Forwarding report domain-byte budget for a Crawl record without parsing
/// durability settings (#5141).
pub(in crate::coordinator) fn report_domain_bytes_for_record(
    record: &PartitionedCrawlRecord,
) -> u64 {
    if let Some(bytes) = record.report_domain_bytes {
        return bytes.min(MAX_REPORT_DOMAIN_BYTES);
    }
    record
        .start_params
        .as_ref()
        .and_then(|params| {
            Values::read(SettingsLayer::Run, &params.settings, Product::Foxhound).ok()
        })
        .and_then(|values| {
            values
                .get(CRAWL_FORWARDING_MAX_REPORT_DOMAIN_BYTES.name)
                .and_then(Value::as_u64)
        })
        .map_or(DEFAULT_REPORT_DOMAIN_BYTES, |bytes| {
            bytes.min(MAX_REPORT_DOMAIN_BYTES)
        })
}

/// Count the same UTF-8 bytes the peer will see without allocating an escaped key.
struct JsonBytes(u64);

impl std::io::Write for JsonBytes {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .saturating_add(u64::try_from(buf.len()).unwrap_or(u64::MAX));
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// One compact JSON array. Reserve the closing bracket up front, then
/// charge the opening bracket or a comma with every retained key.
#[derive(Clone, Debug)]
pub(in crate::coordinator) struct DomainBudget(u64);

impl DomainBudget {
    pub(in crate::coordinator) fn new(bytes: u64) -> Self {
        Self(bytes.saturating_sub(1))
    }

    pub(in crate::coordinator) fn take(&mut self, key: &str) -> bool {
        if u64::try_from(key.len()).unwrap_or(u64::MAX) >= self.0 {
            return false;
        }
        let mut size = JsonBytes(1);
        serde_json::to_writer(&mut size, key)
            .expect("invariant: counting a JSON string is infallible");
        let Some(left) = self.0.checked_sub(size.0) else {
            return false;
        };
        self.0 = left;
        true
    }
}

/// Retain whole, distinct keys as they arrive. A large key can be skipped
/// without denying space to a later small one. Routing uses the full keys.
#[derive(Clone, Debug)]
pub(in crate::coordinator) struct ReportDomains {
    budget: DomainBudget,
    pub(in crate::coordinator) keys: BTreeSet<String>,
    pub(in crate::coordinator) truncated: bool,
}

impl ReportDomains {
    pub(in crate::coordinator) fn new(bytes: u64) -> Self {
        Self {
            budget: DomainBudget::new(bytes),
            keys: BTreeSet::new(),
            truncated: false,
        }
    }

    pub(in crate::coordinator) fn insert(&mut self, key: &str) {
        if self.keys.contains(key) {
            return;
        }
        if self.budget.take(key) {
            self.keys.insert(key.to_owned());
        } else {
            self.truncated = true;
        }
    }

    pub(in crate::coordinator) fn extend(
        &mut self,
        keys: impl IntoIterator<Item = impl AsRef<str>>,
    ) {
        for key in keys {
            self.insert(key.as_ref());
        }
    }
}

pub(in crate::coordinator) fn trim_diagnostic(
    failure: &mut ForwardingIncompleteRecord,
    settlement: Option<&mut ForwardingSettlement>,
    bytes: u64,
) {
    // A previous peer's free-form text can carry names outside the array.
    failure.message = format!("Forwarding ended with reason {}", failure.reason);
    trim_failure(failure, settlement, &mut DomainBudget::new(bytes));
}

pub(in crate::coordinator) fn trim_failure(
    failure: &mut ForwardingIncompleteRecord,
    mut settlement: Option<&mut ForwardingSettlement>,
    budget: &mut DomainBudget,
) {
    if let Some(legacy) = settlement
        .as_mut()
        .and_then(|worker| worker.unclassified.as_mut())
    {
        legacy.message = format!("Forwarding ended with reason {}", legacy.reason);
        trim_failure(legacy, None, budget);
    }
    let before = failure.domains.len();
    let mut index = 0;
    let mut retained = 0;
    failure.domains.retain(|key| {
        let keep = budget.take(key);
        if let Some(worker) = settlement.as_mut()
            && let Some(lost) = worker.lost_domains.get(index).copied()
        {
            if keep {
                worker.lost_domains[retained] = lost;
                retained += 1;
            } else {
                worker.lost_domains_truncated |= lost;
            }
        }
        index += 1;
        keep
    });
    if let Some(worker) = settlement {
        worker.lost_domains.truncate(retained);
    }
    if before != failure.domains.len() {
        failure.domains_truncated = true;
        failure.domains.shrink_to_fit();
    }
}

pub(in crate::coordinator) fn trim_forward_status(status: &mut ForwardStatusResponse, bytes: u64) {
    if let Some(failure) = &mut status.incomplete {
        trim_diagnostic(failure, status.settlement.as_mut(), bytes);
    }
    if let Some(failure) = &mut status.refused {
        trim_diagnostic(failure, None, bytes);
    }
}

pub(in crate::coordinator) fn trim_retry_failure(
    failure: &mut ForwardingIncompleteRecord,
    settlement: &mut ForwardingSettlement,
    limit: u64,
    active_limit: Option<u64>,
) {
    if let Some(bytes) = active_limit {
        trim_diagnostic(failure, Some(settlement), bytes.min(limit));
    } else {
        trim_failure(failure, Some(settlement), &mut DomainBudget::new(limit));
    }
}
