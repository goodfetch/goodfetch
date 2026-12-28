//! Run report completeness projection from persisted Partition forwarding
//! balances (ADRs 0054 and 0055; #4478, #5143).

use std::collections::BTreeMap;

use goodfetch_protocol::foxhound::crawl::PARTITION_FORWARD_INCOMPLETE;
use goodfetch_protocol::run::{AxisReason, Completeness, EndingError, RunReport};
use serde_json::{Map, Value, json};

use super::budget::{ReportDomains, report_domain_bytes_for_record};
use crate::store::{
    ForwardingIncompleteReason, ForwardingIncompleteRecord, ForwardingSettlement,
    PartitionedCrawlRecord,
};

struct ForwardingCause {
    reason: ForwardingIncompleteReason,
    count: u64,
    uncertain: bool,
}

fn forwarding_causes(
    entry: &ForwardingIncompleteRecord,
    worker: Option<&ForwardingSettlement>,
) -> impl Iterator<Item = ForwardingCause> {
    let mut totals = worker.map_or_else(BTreeMap::new, |s| s.lost.clone());
    let pending = worker.map_or(entry.undelivered_count, |s| s.pending(entry));
    let uncertain = worker.is_some_and(|s| s.count_unknown || s.recovered);
    if pending > 0 || totals.is_empty() || uncertain {
        let total = totals.entry(entry.reason).or_default();
        *total = total.saturating_add(pending);
    }
    // The snapshots can overlap. Only count the excess as an additional
    // lower bound, without attributing it to a known worker loss.
    let legacy = worker
        .and_then(|worker| worker.unclassified.as_ref())
        .map(|previous| ForwardingCause {
            reason: previous.reason,
            count: previous
                .undelivered_count
                .saturating_sub(entry.undelivered_count),
            uncertain: true,
        });
    totals
        .into_iter()
        .map(move |(reason, count)| ForwardingCause {
            reason,
            count,
            uncertain: uncertain && reason == entry.reason,
        })
        .chain(legacy)
}

pub(in crate::coordinator) fn apply_incomplete_forwards_to_report(
    report: &mut RunReport,
    current: &PartitionedCrawlRecord,
) {
    if current.incomplete_forwards.is_empty() {
        return;
    }
    report.completeness = Completeness::Incomplete;
    let domain_bytes = report_domain_bytes_for_record(current);
    let mut domains = ReportDomains::new(domain_bytes);
    let mut count = 0u64;
    let mut unknown = false;
    let mut causes = Vec::new();
    for entry in &current.incomplete_forwards {
        domains.extend(&entry.domains);
        domains.truncated |= entry.domains_truncated;
        let worker = current
            .forwarding_settlements
            .iter()
            .find(|worker| worker.same_worker(entry));
        if let Some(legacy) = worker.and_then(|worker| worker.unclassified.as_ref()) {
            domains.extend(&legacy.domains);
            domains.truncated |= legacy.domains_truncated;
        }
        for ForwardingCause {
            reason,
            count: total,
            uncertain,
        } in forwarding_causes(entry, worker)
        {
            count = count.saturating_add(total);
            unknown |= uncertain;
            // Earlier peers may include domain keys in free-form messages.
            // Retain names exclusively in the budgeted array.
            report.completeness_reasons.push(AxisReason {
                code: PARTITION_FORWARD_INCOMPLETE.name.to_owned(),
                message: format!("Forwarding ended with reason {reason}"),
                count: (!uncertain).then_some(total),
                call_id: None,
            });
            let mut cause = json!({
                "source_partition": entry.source_partition,
                "source_run_id": entry.source_run_id,
                "reason": reason,
                "undelivered_count": total,
            });
            if uncertain {
                cause["undelivered_count_unknown"] = Value::Bool(true);
            }
            causes.push(cause);
        }
    }
    let mut details = if causes.len() == 1
        && let Some(Value::Object(cause)) = causes.pop()
    {
        cause
    } else {
        Map::from_iter([("causes".to_owned(), Value::Array(causes))])
    };
    details.insert("undelivered_count".to_owned(), Value::from(count));
    if unknown {
        details.insert("undelivered_count_unknown".to_owned(), Value::Bool(true));
    }
    details.insert("domains".to_owned(), json!(domains.keys));
    if domains.truncated {
        details.insert("domains_truncated".to_owned(), Value::Bool(true));
    }
    let code = PARTITION_FORWARD_INCOMPLETE.name.to_owned();
    if let Some(primary) = &mut report.error {
        primary.details.insert(code, Value::Object(details));
    } else {
        let message = if unknown {
            "The number of undelivered forwarded links could not be determined".to_owned()
        } else {
            format!("Forwarding ended with {count} undelivered links")
        };
        report.error = Some(EndingError {
            code,
            message,
            details,
        });
    }
}
