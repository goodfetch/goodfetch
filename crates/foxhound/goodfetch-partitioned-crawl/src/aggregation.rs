//! Aggregated reporting for a Partitioned crawl (ADR 0054, story:3-119):
//! - **Lifecycle:** `running` while any Partition runs; else `failed` if any
//!   Partition failed; else `stopped` if any Partition stopped; else
//!   `finished`.
//! - **Verdict:** worst of the Partitions' Verdicts: `rejected`, then
//!   `needs_review` (or an unknown Verdict), then `verified`.
//! - **Completeness:** `incomplete` if any Partition's is; else `unverified`
//!   if any Partition's is; else `complete`.
//! - **Usage:** summed across every Partition, preserving the `partitioned_crawl`
//!   Limit scope (and tightest remaining amount for each applied Limit).

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, SystemTime};

use goodfetch_protocol::foxhound::settings::FETCH_BLOCK_CLASSIFICATION;
use goodfetch_protocol::foxhound::yield_check::{
    CRAWL_YIELD_MIN_DOCUMENTS, MAX_YIELD_REPORT_IDENTITIES, REPORT_PART_FAILED,
    YIELD_EVIDENCE_UNAVAILABLE, YIELD_SHORTFALL, YieldEndingSnapshot, YieldReport, YieldStatus,
    build_comparison_input,
};
use goodfetch_protocol::model::ModelTokens;
use goodfetch_protocol::page::BROWSER_BLOCK_CLASSIFICATION;
use goodfetch_protocol::run::{
    AppliedLimit, AxisReason, Completeness, KindUsage, Lifecycle, ModelAllowance, ModelCounts,
    ModelUsage, PluginUsage, ProxyKindBytes, RunId, RunReport, RunUsage, RunWarning,
    UNCERTAIN_EFFECTS, UsageAmount, Verdict,
};
use goodfetch_protocol::settings::SESSION_PAGE_CHECK;
use serde_json::{Map, Value};

/// Aggregates Partition [`Lifecycle`]s according to ADR 0054.
#[must_use]
pub(crate) fn aggregate_lifecycle(lifecycles: impl IntoIterator<Item = Lifecycle>) -> Lifecycle {
    let mut any_running = false;
    let mut any_failed = false;
    let mut any_stopped = false;
    for lifecycle in lifecycles {
        match lifecycle {
            Lifecycle::Running => any_running = true,
            Lifecycle::Failed => any_failed = true,
            Lifecycle::Stopped => any_stopped = true,
            Lifecycle::Finished => {}
        }
    }
    if any_running {
        Lifecycle::Running
    } else if any_failed {
        Lifecycle::Failed
    } else if any_stopped {
        Lifecycle::Stopped
    } else {
        Lifecycle::Finished
    }
}

/// Aggregates Partition [`Verdict`]s according to ADR 0054:
/// `rejected` > `needs_review` / unknown > `verified`.
#[must_use]
pub(crate) fn aggregate_verdict<'a>(verdicts: impl IntoIterator<Item = &'a Verdict>) -> Verdict {
    let mut worst = Verdict::Verified;
    for verdict in verdicts {
        match (&worst, verdict) {
            (Verdict::Rejected, _) => {}
            (_, Verdict::Rejected) => worst = Verdict::Rejected,
            (Verdict::Verified, Verdict::NeedsReview) => worst = Verdict::NeedsReview,
            (Verdict::Verified, Verdict::Unknown(u)) => worst = Verdict::Unknown(u.clone()),
            _ => {}
        }
    }
    worst
}

/// Aggregates Partition [`Completeness`]es according to ADR 0054:
/// `incomplete` > `unverified` > `complete`.
#[must_use]
pub(crate) fn aggregate_completeness(
    completenesses: impl IntoIterator<Item = Completeness>,
) -> Completeness {
    let mut worst = Completeness::Complete;
    for completeness in completenesses {
        match (worst, completeness) {
            (Completeness::Incomplete, _) => {}
            (_, Completeness::Incomplete) => worst = Completeness::Incomplete,
            (Completeness::Complete, Completeness::Unverified) => {
                worst = Completeness::Unverified;
            }
            _ => {}
        }
    }
    worst
}

/// Sums [`RunUsage`] across every Partition (ADR 0054).
#[must_use]
pub(crate) fn sum_usage<'a>(usages: impl IntoIterator<Item = &'a RunUsage>) -> RunUsage {
    let mut total = RunUsage::default();
    let mut proxy_by_kind: BTreeMap<String, u64> = BTreeMap::new();
    let mut proxy_price: BTreeMap<Option<String>, u64> = BTreeMap::new();
    let mut paid_solves: BTreeMap<Option<String>, u64> = BTreeMap::new();
    let mut paid_fetches: BTreeMap<Option<String>, u64> = BTreeMap::new();
    let mut plugins: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut other: BTreeMap<(String, Option<String>), u64> = BTreeMap::new();
    let mut limits: Vec<AppliedLimit> = Vec::new();
    let mut allowances: Vec<ModelAllowance> = Vec::new();

    for usage in usages {
        add_model_usage(&mut total.model, &usage.model);
        total.browser_time = total.browser_time.saturating_add(usage.browser_time);
        total.proxy_bytes = total.proxy_bytes.saturating_add(usage.proxy_bytes);
        total.requests = total.requests.saturating_add(usage.requests);
        total.uncapped |= usage.uncapped;

        for entry in &usage.proxy_bytes_by_kind {
            *proxy_by_kind.entry(entry.kind.clone()).or_default() = proxy_by_kind
                .get(&entry.kind)
                .copied()
                .unwrap_or_default()
                .saturating_add(entry.bytes);
        }
        accumulate_amounts(&mut proxy_price, &usage.proxy_price);
        accumulate_amounts(&mut paid_solves, &usage.paid_solves);
        accumulate_amounts(&mut paid_fetches, &usage.paid_fetches);
        for p in &usage.plugins {
            let slot = plugins.entry(p.plugin.clone()).or_default();
            slot.0 = slot.0.saturating_add(p.calls);
            slot.1 = slot.1.saturating_add(p.time);
        }
        for k in &usage.other {
            let slot = other
                .entry((k.usage_kind.clone(), k.currency.clone()))
                .or_default();
            *slot = slot.saturating_add(k.amount);
        }
        merge_limits(&mut limits, &usage.limits);
        merge_allowances(&mut allowances, &usage.model_allowance);
    }

    total.proxy_bytes_by_kind = proxy_by_kind
        .into_iter()
        .map(|(kind, bytes)| ProxyKindBytes { kind, bytes })
        .collect();
    total.proxy_price = collect_amounts(proxy_price);
    total.paid_solves = collect_amounts(paid_solves);
    total.paid_fetches = collect_amounts(paid_fetches);
    total.plugins = plugins
        .into_iter()
        .map(|(plugin, (calls, time))| PluginUsage {
            plugin,
            calls,
            time,
        })
        .collect();
    total.other = other
        .into_iter()
        .map(|((usage_kind, currency), amount)| KindUsage {
            usage_kind,
            currency,
            amount,
        })
        .collect();
    total.limits = limits;
    total.model_allowance = allowances;
    total
}

fn add_model_usage(dst: &mut ModelUsage, src: &ModelUsage) {
    add_model_counts(&mut dst.counts, &src.counts);
    for (name, counts) in &src.by_model {
        add_model_counts(dst.by_model.entry(name.clone()).or_default(), counts);
    }
}

fn add_model_counts(dst: &mut ModelCounts, src: &ModelCounts) {
    dst.calls = dst.calls.saturating_add(src.calls);
    dst.tokens = dst.tokens.saturating_add(src.tokens);
    dst.parts = ModelTokens {
        input_tokens: dst
            .parts
            .input_tokens
            .saturating_add(src.parts.input_tokens),
        cache_read_tokens: dst
            .parts
            .cache_read_tokens
            .saturating_add(src.parts.cache_read_tokens),
        cache_write_tokens: dst
            .parts
            .cache_write_tokens
            .saturating_add(src.parts.cache_write_tokens),
        output_tokens: dst
            .parts
            .output_tokens
            .saturating_add(src.parts.output_tokens),
        reasoning_tokens: dst
            .parts
            .reasoning_tokens
            .saturating_add(src.parts.reasoning_tokens),
    };
    dst.price = match (&dst.price, &src.price) {
        (Some(a), Some(b)) if a.currency == b.currency => Some(UsageAmount {
            currency: a.currency.clone(),
            amount: a.amount.saturating_add(b.amount),
        }),
        (None, Some(b)) if dst.calls == src.calls => Some(b.clone()),
        (Some(a), None) if src.calls == 0 => Some(a.clone()),
        _ => None,
    };
}

fn accumulate_amounts(dst: &mut BTreeMap<Option<String>, u64>, src: &[UsageAmount]) {
    for item in src {
        let entry = dst.entry(item.currency.clone()).or_default();
        *entry = entry.saturating_add(item.amount);
    }
}

fn collect_amounts(map: BTreeMap<Option<String>, u64>) -> Vec<UsageAmount> {
    map.into_iter()
        .map(|(currency, amount)| UsageAmount { currency, amount })
        .collect()
}

fn merge_limits(dst: &mut Vec<AppliedLimit>, src: &[AppliedLimit]) {
    for incoming in src {
        if let Some(existing) = dst.iter_mut().find(|existing| {
            existing.scope == incoming.scope
                && existing.usage_kind == incoming.usage_kind
                && existing.currency == incoming.currency
                && existing.period == incoming.period
                && existing.amount == incoming.amount
        }) {
            // Keep the tightest remaining budget observed across Partitions.
            existing.left = existing.left.min(incoming.left);
        } else {
            dst.push(incoming.clone());
        }
    }
}

fn merge_allowances(dst: &mut Vec<ModelAllowance>, src: &[ModelAllowance]) {
    for incoming in src {
        if let Some(existing) = dst.iter_mut().find(|existing| {
            existing.kind == incoming.kind && existing.currency == incoming.currency
        }) {
            existing.remains = existing.remains.min(incoming.remains);
            if existing.reached_at.is_none() {
                existing.reached_at = incoming.reached_at;
            }
        } else {
            dst.push(incoming.clone());
        }
    }
}

/// Aggregates Partition [`RunReport`]s into one [`RunReport`] for the
/// Partitioned crawl `crawl_id`, applying the crawl's minimum useful-document
/// yield check once globally across the identity union (ADR 0054, spec #4752,
/// issue #4847).
///
/// When `member_unavailable` is `true`, any declared yield check cannot pass
/// and records [`YieldStatus::Unavailable`] (`needs_review`, preserving any
/// local `Rejected` verdict and reasons).
///
/// # Panics
///
/// Panics if `reports` is empty.
#[must_use]
pub(crate) fn aggregate_reports_with_availability(
    crawl_id: &RunId,
    reports: &[RunReport],
    member_unavailable: bool,
) -> RunReport {
    assert!(
        !reports.is_empty(),
        "invariant: a Partitioned crawl has at least one Partition report"
    );

    let lifecycle = aggregate_lifecycle(reports.iter().map(|r| r.lifecycle));
    let completeness = aggregate_completeness(reports.iter().map(|r| r.completeness));
    let usage = sum_usage(reports.iter().map(|r| &r.usage));

    let member_yields: Vec<Option<YieldReport>> = reports
        .iter()
        .map(|r| {
            r.kind_parts
                .get("yield_report")
                .and_then(|v| serde_json::from_value::<YieldReport>(v.clone()).ok())
        })
        .collect();
    let yield_template = member_yields.iter().find_map(Option::as_ref);
    let (mut verdict, mut verdict_reasons) =
        aggregate_local_verdict_and_reasons(reports, yield_template.is_some());

    let started_at = reports
        .iter()
        .map(|r| r.started_at)
        .min()
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let ended_at = reports
        .iter()
        .map(|r| r.ended_at)
        .max()
        .unwrap_or(started_at);

    let stop_reason = (lifecycle == Lifecycle::Stopped)
        .then(|| reports.iter().find_map(|r| r.stop_reason.clone()))
        .flatten();
    let error = (lifecycle == Lifecycle::Failed)
        .then(|| reports.iter().find_map(|r| r.error.clone()))
        .flatten();

    let (completeness_reasons, warnings, weakened) = collect_shared_diagnostics(reports);
    let mut kind_parts = aggregate_crawl_kind_parts(reports);

    if let Some(template) = yield_template {
        let global_yield = aggregate_yield_report(
            template,
            &member_yields,
            member_unavailable,
            lifecycle,
            completeness,
            &mut verdict,
            &mut verdict_reasons,
        );
        kind_parts.insert(
            "yield_report".to_owned(),
            serde_json::to_value(global_yield).expect("invariant: YieldReport encodes"),
        );
    }

    RunReport {
        run_id: crawl_id.clone(),
        lifecycle,
        stop_reason,
        verdict,
        verdict_reasons,
        completeness,
        completeness_reasons,
        started_at,
        ended_at,
        usage,
        weakened,
        plan: None,
        policy_version: reports.iter().find_map(|r| r.policy_version.clone()),
        settings: reports.first().and_then(|r| r.settings.clone()),
        plugins: None,
        warnings,
        recording: None,
        cache_mode: reports.iter().find_map(|r| r.cache_mode.clone()),
        checkpoint: reports.iter().find_map(|r| {
            r.checkpoint.clone().map(|mut cp| {
                cp.run_id = crawl_id.clone();
                cp
            })
        }),
        nothing_done: None,
        uncertain_effects: None,
        error,
        clean_up_rules: reports.iter().find_map(|r| r.clean_up_rules.clone()),
        redone: aggregate_redone(reports),
        kind_parts,
    }
}

fn aggregate_local_verdict_and_reasons(
    reports: &[RunReport],
    has_yield: bool,
) -> (Verdict, Vec<AxisReason>) {
    if has_yield {
        let local_verdicts: Vec<Verdict> = reports.iter().map(local_non_yield_verdict).collect();
        let mut reasons = Vec::new();
        for report in reports {
            reasons.extend(
                report
                    .verdict_reasons
                    .iter()
                    .filter(|reason| !is_yield_verdict_code(&reason.code))
                    .cloned(),
            );
        }
        (aggregate_verdict(local_verdicts.iter()), reasons)
    } else {
        let mut reasons = Vec::new();
        for report in reports {
            reasons.extend(report.verdict_reasons.iter().cloned());
        }
        (
            aggregate_verdict(reports.iter().map(|r| &r.verdict)),
            reasons,
        )
    }
}

fn collect_shared_diagnostics(
    reports: &[RunReport],
) -> (
    Vec<AxisReason>,
    Vec<RunWarning>,
    Vec<goodfetch_protocol::settings::WeakenedSetting>,
) {
    let mut completeness_reasons = Vec::new();
    let mut warnings = Vec::new();
    let mut weakened = Vec::new();
    for report in reports {
        completeness_reasons.extend(report.completeness_reasons.iter().cloned());
        warnings.extend(report.warnings.iter().cloned());
        for w in &report.weakened {
            if !weakened.contains(w) {
                weakened.push(w.clone());
            }
        }
    }
    (completeness_reasons, warnings, weakened)
}

fn aggregate_redone(reports: &[RunReport]) -> Option<goodfetch_protocol::run::RedoneReport> {
    let mut total = goodfetch_protocol::run::RedoneReport::default();
    for r in reports {
        if let Some(redone) = r.redone {
            total.attempts = total.attempts.saturating_add(redone.attempts);
            total.batch_writes = total.batch_writes.saturating_add(redone.batch_writes);
        }
    }
    (!total.is_empty()).then_some(total)
}

struct MemberYieldEvidence {
    union_identities: BTreeSet<String>,
    prior_endings: Vec<YieldEndingSnapshot>,
    any_truncated: bool,
    max_member_qualified: u64,
}

fn collect_member_yield_evidence(member_yields: &[Option<YieldReport>]) -> MemberYieldEvidence {
    let mut union_identities: BTreeSet<String> = BTreeSet::new();
    let mut prior_endings: Vec<YieldEndingSnapshot> = Vec::new();
    let mut any_truncated = false;
    let mut max_member_qualified = 0_u64;
    for yr in member_yields.iter().flatten() {
        let len_u64 = u64::try_from(yr.identities.len()).unwrap_or(u64::MAX);
        if let Some(q) = yr.qualified {
            max_member_qualified = max_member_qualified.max(q);
            if q > len_u64 {
                any_truncated = true;
            }
        }
        union_identities.extend(yr.identities.iter().cloned());
        for snap in &yr.prior_endings {
            if !prior_endings.iter().any(|existing| {
                existing.ended_at == snap.ended_at
                    && existing.lifecycle == snap.lifecycle
                    && existing.status == snap.status
                    && existing.qualified == snap.qualified
            }) {
                prior_endings.push(snap.clone());
            }
        }
    }
    prior_endings.sort_by_key(|snap| snap.ended_at);
    MemberYieldEvidence {
        union_identities,
        prior_endings,
        any_truncated,
        max_member_qualified,
    }
}

fn record_yield_unavailable(
    verdict: &mut Verdict,
    verdict_reasons: &mut Vec<AxisReason>,
    message: &'static str,
) {
    if *verdict == Verdict::Verified {
        *verdict = Verdict::NeedsReview;
    }
    verdict_reasons.push(AxisReason {
        code: YIELD_EVIDENCE_UNAVAILABLE.to_owned(),
        message: message.to_owned(),
        count: None,
        call_id: None,
    });
}

fn aggregate_yield_report(
    template: &YieldReport,
    member_yields: &[Option<YieldReport>],
    member_unavailable: bool,
    lifecycle: Lifecycle,
    completeness: Completeness,
    verdict: &mut Verdict,
    verdict_reasons: &mut Vec<AxisReason>,
) -> YieldReport {
    let any_unavailable = member_unavailable
        || member_yields.iter().any(|entry| {
            entry
                .as_ref()
                .is_none_or(|yr| yr.status == YieldStatus::Unavailable)
        });

    let MemberYieldEvidence {
        union_identities,
        prior_endings,
        any_truncated,
        max_member_qualified,
    } = collect_member_yield_evidence(member_yields);

    let union_count = u64::try_from(union_identities.len()).unwrap_or(u64::MAX);
    let bounded_identities = |set: BTreeSet<String>| -> Vec<String> {
        set.into_iter().take(MAX_YIELD_REPORT_IDENTITIES).collect()
    };

    // While any Partition is still running, never emit a terminal yield verdict
    // or mark a running placeholder as `Unavailable` / `NeedsReview` (#4847).
    let (qualified, status, identities) = if lifecycle == Lifecycle::Running {
        let q = if any_unavailable {
            None
        } else {
            Some(union_count.max(max_member_qualified))
        };
        (
            q,
            YieldStatus::Running,
            bounded_identities(union_identities),
        )
    } else if any_unavailable {
        record_yield_unavailable(
            verdict,
            verdict_reasons,
            "Yield evidence was unavailable from one or more Partitions, so minimum useful-document coverage could not be verified.",
        );
        (None, YieldStatus::Unavailable, Vec::new())
    } else {
        let lower_bound = union_count.max(max_member_qualified);
        if any_truncated && lower_bound < template.minimum {
            record_yield_unavailable(
                verdict,
                verdict_reasons,
                "Partition yield identity lists reached their transfer bound before reaching the declared minimum, so global deduplicated yield could not be verified.",
            );
            (None, YieldStatus::Unavailable, Vec::new())
        } else if lower_bound >= template.minimum {
            (
                Some(lower_bound),
                YieldStatus::Passed,
                bounded_identities(union_identities),
            )
        } else {
            *verdict = Verdict::Rejected;
            verdict_reasons.push(AxisReason {
                code: YIELD_SHORTFALL.to_owned(),
                message: format!(
                    "Committed {lower_bound} distinct qualifying document(s) across all Partitions, below the declared minimum of {} (`{}`).",
                    template.minimum, CRAWL_YIELD_MIN_DOCUMENTS.name
                ),
                count: Some(lower_bound),
                call_id: None,
            });
            (
                Some(lower_bound),
                YieldStatus::Shortfall,
                bounded_identities(union_identities),
            )
        }
    };

    let comparison = build_comparison_input(
        lifecycle,
        verdict,
        completeness,
        Some(template.minimum),
        qualified,
        status,
    );
    YieldReport {
        minimum: template.minimum,
        output: template.output.clone(),
        eligibility: template.eligibility.clone(),
        normalize_url: template.normalize_url.clone(),
        qualified,
        status,
        identities,
        pre_yield_verdict: None,
        prior_endings,
        comparison: Some(comparison),
    }
}

/// Refreshes `kind_parts["yield_report"].comparison` after coordinator-level
/// mutations (such as forwarding unavailability or incomplete forwards) update
/// the aggregated report's axes.
pub(crate) fn refresh_yield_comparison(report: &mut RunReport) {
    let Some(raw) = report.kind_parts.get("yield_report") else {
        return;
    };
    let Ok(mut yr) = serde_json::from_value::<YieldReport>(raw.clone()) else {
        return;
    };
    yr.comparison = Some(build_comparison_input(
        report.lifecycle,
        &report.verdict,
        report.completeness,
        Some(yr.minimum),
        yr.qualified,
        yr.status,
    ));
    report.kind_parts.insert(
        "yield_report".to_owned(),
        serde_json::to_value(yr).expect("invariant: YieldReport encodes"),
    );
}

fn is_yield_verdict_code(code: &str) -> bool {
    code == YIELD_SHORTFALL || code == YIELD_EVIDENCE_UNAVAILABLE
}

fn is_known_needs_review_code(code: &str) -> bool {
    code == FETCH_BLOCK_CLASSIFICATION.name
        || code == BROWSER_BLOCK_CLASSIFICATION.name
        || code == SESSION_PAGE_CHECK.name
        || code == UNCERTAIN_EFFECTS
        || code == REPORT_PART_FAILED
        || matches!(code, "end_not_written" | "session_recovery_unconfirmed")
}

/// Computes a member Partition's local verdict excluding member-local yield
/// reasons (`yield_shortfall` / `yield_evidence_unavailable`), which are
/// evaluated once globally on the Partition identity union (#4847).
fn local_non_yield_verdict(report: &RunReport) -> Verdict {
    let had_shortfall = report
        .verdict_reasons
        .iter()
        .any(|r| r.code == YIELD_SHORTFALL);
    let had_unavailable = report
        .verdict_reasons
        .iter()
        .any(|r| r.code == YIELD_EVIDENCE_UNAVAILABLE);
    if !had_shortfall && !had_unavailable {
        return report.verdict.clone();
    }

    let non_yield: Vec<&AxisReason> = report
        .verdict_reasons
        .iter()
        .filter(|r| !is_yield_verdict_code(&r.code))
        .collect();

    if let Some(pre) = report
        .kind_parts
        .get("yield_report")
        .and_then(|raw| serde_json::from_value::<YieldReport>(raw.clone()).ok())
        .and_then(|yr| yr.pre_yield_verdict)
        && (pre != Verdict::Verified || non_yield.is_empty())
    {
        return pre;
    }

    match &report.verdict {
        Verdict::Rejected if had_shortfall => {
            if non_yield.is_empty() {
                Verdict::Verified
            } else if non_yield
                .iter()
                .all(|r| is_known_needs_review_code(&r.code))
            {
                Verdict::NeedsReview
            } else {
                Verdict::Rejected
            }
        }
        Verdict::NeedsReview if had_unavailable && non_yield.is_empty() => Verdict::Verified,
        other => other.clone(),
    }
}

/// Sums Foxhound crawl `kind_parts` (`requests` and `records`) across
/// Partitions.
fn aggregate_crawl_kind_parts(reports: &[RunReport]) -> Map<String, Value> {
    let mut out = Map::new();

    // Aggregate `requests` object if present in any Partition report.
    let mut req_succeeded = 0_u64;
    let mut req_failed = 0_u64;
    let mut req_skipped = 0_u64;
    let mut req_blocked = 0_u64;
    let mut req_pending = 0_u64;
    let mut any_requests = false;

    for report in reports {
        if let Some(requests) = report.kind_parts.get("requests").and_then(Value::as_object) {
            any_requests = true;
            req_succeeded = req_succeeded.saturating_add(
                requests
                    .get("succeeded")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            );
            req_failed = req_failed
                .saturating_add(requests.get("failed").and_then(Value::as_u64).unwrap_or(0));
            req_skipped = req_skipped
                .saturating_add(requests.get("skipped").and_then(Value::as_u64).unwrap_or(0));
            req_blocked = req_blocked
                .saturating_add(requests.get("blocked").and_then(Value::as_u64).unwrap_or(0));
            req_pending = req_pending
                .saturating_add(requests.get("pending").and_then(Value::as_u64).unwrap_or(0));
        }
    }
    if any_requests {
        let mut req_obj = Map::new();
        req_obj.insert("succeeded".to_owned(), Value::from(req_succeeded));
        req_obj.insert("failed".to_owned(), Value::from(req_failed));
        req_obj.insert("skipped".to_owned(), Value::from(req_skipped));
        req_obj.insert("blocked".to_owned(), Value::from(req_blocked));
        if req_pending > 0 {
            req_obj.insert("pending".to_owned(), Value::from(req_pending));
        }
        out.insert("requests".to_owned(), Value::Object(req_obj));
    }

    // Aggregate `records` per-dataset counts if present.
    let mut datasets: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();
    for report in reports {
        if let Some(records) = report.kind_parts.get("records").and_then(Value::as_object) {
            for (dataset, counts) in records {
                if let Some(obj) = counts.as_object() {
                    let entry = datasets.entry(dataset.clone()).or_default();
                    entry.0 = entry
                        .0
                        .saturating_add(obj.get("committed").and_then(Value::as_u64).unwrap_or(0));
                    entry.1 = entry
                        .1
                        .saturating_add(obj.get("dropped").and_then(Value::as_u64).unwrap_or(0));
                    entry.2 = entry
                        .2
                        .saturating_add(obj.get("rejected").and_then(Value::as_u64).unwrap_or(0));
                }
            }
        }
    }
    if !datasets.is_empty() {
        let mut rec_obj = Map::new();
        for (dataset, (committed, dropped, rejected)) in datasets {
            let mut ds = Map::new();
            ds.insert("committed".to_owned(), Value::from(committed));
            ds.insert("dropped".to_owned(), Value::from(dropped));
            ds.insert("rejected".to_owned(), Value::from(rejected));
            rec_obj.insert(dataset, Value::Object(ds));
        }
        out.insert("records".to_owned(), Value::Object(rec_obj));
    }

    out
}

/// Builds a lightweight synthetic [`RunReport`] for a Partition that is still
/// running (used when `run.report` is called while one or more Partitions are
/// live).
#[must_use]
pub(crate) fn running_placeholder(
    run_id: &RunId,
    started_at: SystemTime,
    usage: RunUsage,
) -> RunReport {
    RunReport {
        run_id: run_id.clone(),
        lifecycle: Lifecycle::Running,
        stop_reason: None,
        verdict: Verdict::Verified,
        verdict_reasons: Vec::new(),
        completeness: Completeness::Complete,
        completeness_reasons: Vec::new(),
        started_at,
        ended_at: started_at + Duration::ZERO,
        usage,
        weakened: Vec::new(),
        plan: None,
        policy_version: None,
        settings: None,
        plugins: None,
        warnings: Vec::new(),
        recording: None,
        cache_mode: None,
        checkpoint: None,
        nothing_done: None,
        uncertain_effects: None,
        error: None,
        clean_up_rules: None,
        redone: None,
        kind_parts: Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use goodfetch_protocol::run::{
        Completeness, Lifecycle, RunId, RunReport, RunUsage, StopReason, Verdict,
    };

    use super::{
        aggregate_completeness, aggregate_lifecycle, aggregate_reports_with_availability,
        aggregate_verdict, running_placeholder, sum_usage,
    };

    fn aggregate_reports(crawl_id: &RunId, reports: &[RunReport]) -> RunReport {
        aggregate_reports_with_availability(crawl_id, reports, false)
    }

    fn sample_report(
        id: &str,
        lifecycle: Lifecycle,
        verdict: Verdict,
        completeness: Completeness,
        requests: u64,
        proxy_bytes: u64,
    ) -> RunReport {
        let mut report = running_placeholder(
            &RunId::parse(id).unwrap(),
            SystemTime::UNIX_EPOCH + Duration::from_secs(100),
            RunUsage {
                requests,
                proxy_bytes,
                browser_time: Duration::from_millis(250),
                ..RunUsage::default()
            },
        );
        report.lifecycle = lifecycle;
        report.verdict = verdict;
        report.completeness = completeness;
        if lifecycle == Lifecycle::Stopped {
            report.stop_reason = Some(StopReason::Pause);
        }
        report
    }

    /// Covers: story:3-119
    #[test]
    fn lifecycle_verdict_completeness_and_usage_aggregate_per_adr_0054() {
        assert_eq!(
            aggregate_lifecycle([Lifecycle::Finished, Lifecycle::Running, Lifecycle::Failed]),
            Lifecycle::Running
        );
        assert_eq!(
            aggregate_lifecycle([Lifecycle::Finished, Lifecycle::Stopped, Lifecycle::Failed]),
            Lifecycle::Failed
        );
        assert_eq!(
            aggregate_lifecycle([Lifecycle::Finished, Lifecycle::Stopped]),
            Lifecycle::Stopped
        );
        assert_eq!(
            aggregate_lifecycle([Lifecycle::Finished, Lifecycle::Finished]),
            Lifecycle::Finished
        );

        assert_eq!(
            aggregate_verdict(&[Verdict::Verified, Verdict::NeedsReview, Verdict::Rejected]),
            Verdict::Rejected
        );
        assert_eq!(
            aggregate_verdict(&[Verdict::Verified, Verdict::NeedsReview]),
            Verdict::NeedsReview
        );
        assert_eq!(
            aggregate_verdict(&[Verdict::Verified, Verdict::Verified]),
            Verdict::Verified
        );

        assert_eq!(
            aggregate_completeness([
                Completeness::Complete,
                Completeness::Unverified,
                Completeness::Incomplete,
            ]),
            Completeness::Incomplete
        );
        assert_eq!(
            aggregate_completeness([Completeness::Complete, Completeness::Unverified]),
            Completeness::Unverified
        );
        assert_eq!(
            aggregate_completeness([Completeness::Complete, Completeness::Complete]),
            Completeness::Complete
        );

        let r0 = sample_report(
            "crawl-p0",
            Lifecycle::Finished,
            Verdict::Verified,
            Completeness::Complete,
            12,
            1000,
        );
        let r1 = sample_report(
            "crawl-p1",
            Lifecycle::Stopped,
            Verdict::NeedsReview,
            Completeness::Unverified,
            8,
            500,
        );
        let r2 = sample_report(
            "crawl-p2",
            Lifecycle::Finished,
            Verdict::Verified,
            Completeness::Complete,
            5,
            250,
        );

        let usage = sum_usage([&r0.usage, &r1.usage, &r2.usage]);
        assert_eq!(usage.requests, 25);
        assert_eq!(usage.proxy_bytes, 1750);
        assert_eq!(usage.browser_time, Duration::from_millis(750));

        let agg = aggregate_reports(&RunId::parse("crawl-all").unwrap(), &[r0, r1, r2]);
        assert_eq!(agg.run_id.as_str(), "crawl-all");
        assert_eq!(agg.lifecycle, Lifecycle::Stopped);
        assert_eq!(agg.stop_reason, Some(StopReason::Pause));
        assert_eq!(agg.verdict, Verdict::NeedsReview);
        assert_eq!(agg.completeness, Completeness::Unverified);
        assert_eq!(agg.usage.requests, 25);
    }

    fn yield_partition_report(
        id: &str,
        lifecycle: Lifecycle,
        completeness: Completeness,
        minimum: u64,
        identities: Vec<String>,
        status: super::YieldStatus,
    ) -> RunReport {
        use goodfetch_protocol::run::AxisReason;

        let qualified = if status == super::YieldStatus::Unavailable {
            None
        } else {
            Some(u64::try_from(identities.len()).unwrap())
        };
        let mut report = sample_report(
            id,
            lifecycle,
            Verdict::Verified,
            completeness,
            u64::try_from(identities.len()).unwrap(),
            500,
        );
        if status == super::YieldStatus::Shortfall {
            report.verdict = Verdict::Rejected;
            report.verdict_reasons.push(AxisReason {
                code: super::YIELD_SHORTFALL.to_owned(),
                message: format!("shortfall: {}", identities.len()),
                count: qualified,
                call_id: None,
            });
        } else if status == super::YieldStatus::Unavailable {
            report.verdict = Verdict::NeedsReview;
            report.verdict_reasons.push(AxisReason {
                code: super::YIELD_EVIDENCE_UNAVAILABLE.to_owned(),
                message: "unavailable".to_owned(),
                count: None,
                call_id: None,
            });
        }
        let comparison = super::build_comparison_input(
            lifecycle,
            &report.verdict,
            completeness,
            Some(minimum),
            qualified,
            status,
        );
        let yr = super::YieldReport {
            minimum,
            output: "records".to_owned(),
            eligibility: "committed".to_owned(),
            normalize_url: "canonical".to_owned(),
            qualified,
            status,
            identities,
            pre_yield_verdict: None,
            prior_endings: Vec::new(),
            comparison: Some(comparison),
        };
        report
            .kind_parts
            .insert("yield_report".to_owned(), serde_json::to_value(yr).unwrap());
        report
    }

    fn doc_ids(range: std::ops::Range<usize>) -> Vec<String> {
        range.map(|i| format!("{i:032x}")).collect()
    }

    #[test]
    fn partition_yield_unions_overlapping_identities_once_globally_and_stays_running() {
        use super::{YieldReport, YieldStatus, aggregate_reports_with_availability};

        // Two real Partition reports with 50 qualifying documents each and 10 in common (0..50 & 40..90 => 90 unique).
        // Each member alone fell below minimum=90 (locally Rejected with yield_shortfall),
        // but the global union of 90 passes minimum=90 once.
        let p0 = yield_partition_report(
            "crawl-p0",
            Lifecycle::Finished,
            Completeness::Complete,
            90,
            doc_ids(0..50),
            YieldStatus::Shortfall,
        );
        let p1 = yield_partition_report(
            "crawl-p1",
            Lifecycle::Finished,
            Completeness::Complete,
            90,
            doc_ids(40..90),
            YieldStatus::Shortfall,
        );
        let agg = aggregate_reports(&RunId::parse("crawl-union-pass").unwrap(), &[p0, p1]);
        assert_eq!(agg.lifecycle, Lifecycle::Finished);
        assert_eq!(agg.verdict, Verdict::Verified);
        assert_eq!(
            agg.verdict_reasons,
            [] as [goodfetch_protocol::run::AxisReason; 0]
        );
        let yr: YieldReport =
            serde_json::from_value(agg.kind_parts["yield_report"].clone()).unwrap();
        assert_eq!(yr.qualified, Some(90));
        assert_eq!(yr.status, YieldStatus::Passed);
        assert_eq!(yr.identities.len(), 90);
        let cmp = yr.comparison.expect("comparison input emitted for #1060");
        assert!(cmp.eligible_for_deletion_comparison);
        assert!(cmp.baseline_eligible);

        // Same 90 union against minimum=91 -> single global yield_shortfall rejection.
        let p0_short = yield_partition_report(
            "crawl-p0",
            Lifecycle::Finished,
            Completeness::Complete,
            91,
            doc_ids(0..50),
            YieldStatus::Shortfall,
        );
        let p1_short = yield_partition_report(
            "crawl-p1",
            Lifecycle::Finished,
            Completeness::Complete,
            91,
            doc_ids(40..90),
            YieldStatus::Shortfall,
        );
        let agg_short = aggregate_reports(
            &RunId::parse("crawl-union-short").unwrap(),
            &[p0_short, p1_short],
        );
        assert_eq!(agg_short.verdict, Verdict::Rejected);
        assert_eq!(agg_short.verdict_reasons.len(), 1);
        assert_eq!(agg_short.verdict_reasons[0].code, super::YIELD_SHORTFALL);
        assert_eq!(agg_short.verdict_reasons[0].count, Some(90));
        let yr_short: YieldReport =
            serde_json::from_value(agg_short.kind_parts["yield_report"].clone()).unwrap();
        assert_eq!(yr_short.status, YieldStatus::Shortfall);
        assert!(
            !yr_short
                .comparison
                .unwrap()
                .eligible_for_deletion_comparison
        );

        // While one member is still running, the aggregate remains Running (never prematurely rejected or passed).
        let p0_done = yield_partition_report(
            "crawl-p0",
            Lifecycle::Finished,
            Completeness::Complete,
            90,
            doc_ids(0..50),
            YieldStatus::Shortfall,
        );
        let p1_live = yield_partition_report(
            "crawl-p1",
            Lifecycle::Running,
            Completeness::Complete,
            90,
            doc_ids(40..60),
            YieldStatus::Running,
        );
        let agg_running = aggregate_reports_with_availability(
            &RunId::parse("crawl-union-running").unwrap(),
            &[p0_done, p1_live],
            false,
        );
        assert_eq!(agg_running.lifecycle, Lifecycle::Running);
        assert_eq!(agg_running.verdict, Verdict::Verified);
        assert_eq!(
            agg_running.verdict_reasons,
            [] as [goodfetch_protocol::run::AxisReason; 0]
        );
        let yr_running: YieldReport =
            serde_json::from_value(agg_running.kind_parts["yield_report"].clone()).unwrap();
        assert_eq!(yr_running.status, YieldStatus::Running);
        assert_eq!(yr_running.qualified, Some(60));
        let cmp_running = yr_running.comparison.unwrap();
        assert!(!cmp_running.eligible_for_deletion_comparison);
        assert!(!cmp_running.baseline_eligible);
    }

    #[test]
    fn partition_yield_contrasts_unavailable_local_failure_and_incomplete_coverage() {
        use goodfetch_protocol::run::AxisReason;

        use super::{
            YieldReport, YieldStatus, aggregate_reports_with_availability, refresh_yield_comparison,
        };

        // 1. Unavailable member cannot pass even when the reporting member met the minimum.
        let p0_ok = yield_partition_report(
            "crawl-p0",
            Lifecycle::Finished,
            Completeness::Complete,
            90,
            doc_ids(0..95),
            YieldStatus::Passed,
        );
        let p1_lost = sample_report(
            "crawl-p1",
            Lifecycle::Finished,
            Verdict::Verified,
            Completeness::Complete,
            0,
            0,
        );
        let agg_unavail = aggregate_reports_with_availability(
            &RunId::parse("crawl-unavail").unwrap(),
            &[p0_ok.clone(), p1_lost.clone()],
            true,
        );
        assert_eq!(agg_unavail.verdict, Verdict::NeedsReview);
        assert_eq!(
            agg_unavail
                .verdict_reasons
                .iter()
                .map(|r| r.code.as_str())
                .collect::<Vec<_>>(),
            vec![super::YIELD_EVIDENCE_UNAVAILABLE]
        );
        let yr_unavail: YieldReport =
            serde_json::from_value(agg_unavail.kind_parts["yield_report"].clone()).unwrap();
        assert_eq!(yr_unavail.status, YieldStatus::Unavailable);
        assert_eq!(yr_unavail.qualified, None);
        assert!(
            !yr_unavail
                .comparison
                .unwrap()
                .eligible_for_deletion_comparison
        );

        // 2. Unavailable member + local failed check preserves worst local Verdict (Rejected) and ALL reasons.
        let mut p0_local_fail = p0_ok.clone();
        p0_local_fail.verdict = Verdict::Rejected;
        p0_local_fail.verdict_reasons.push(AxisReason {
            code: "local_check_failed".to_owned(),
            message: "local contract check failed".to_owned(),
            count: Some(1),
            call_id: None,
        });
        let agg_unavail_fail = aggregate_reports_with_availability(
            &RunId::parse("crawl-unavail-fail").unwrap(),
            &[p0_local_fail, p1_lost],
            true,
        );
        assert_eq!(agg_unavail_fail.verdict, Verdict::Rejected);
        let codes: Vec<&str> = agg_unavail_fail
            .verdict_reasons
            .iter()
            .map(|r| r.code.as_str())
            .collect();
        assert!(codes.contains(&"local_check_failed"));
        assert!(codes.contains(&super::YIELD_EVIDENCE_UNAVAILABLE));

        // 3. Passing global union (90 >= 90) still preserves a local failed check AND a weakened needs_review.
        let mut p0_weak = yield_partition_report(
            "crawl-p0",
            Lifecycle::Finished,
            Completeness::Complete,
            90,
            doc_ids(0..50),
            YieldStatus::Shortfall,
        );
        p0_weak.verdict_reasons.push(AxisReason {
            code: "fetch.block_classification".to_owned(),
            message: "block classification switched off".to_owned(),
            count: None,
            call_id: None,
        });
        let p1_half = yield_partition_report(
            "crawl-p1",
            Lifecycle::Finished,
            Completeness::Complete,
            90,
            doc_ids(40..90),
            YieldStatus::Shortfall,
        );
        let agg_weak = aggregate_reports(
            &RunId::parse("crawl-union-weak").unwrap(),
            &[p0_weak, p1_half.clone()],
        );
        assert_eq!(agg_weak.verdict, Verdict::NeedsReview);
        assert_eq!(
            agg_weak
                .verdict_reasons
                .iter()
                .map(|r| r.code.as_str())
                .collect::<Vec<_>>(),
            vec!["fetch.block_classification"]
        );

        // 4. Incomplete coverage despite passing global count (90 >= 90) withholds deletion while keeping missing keys unchanged.
        let mut agg_incomplete = aggregate_reports(
            &RunId::parse("crawl-union-incomplete").unwrap(),
            &[
                yield_partition_report(
                    "crawl-p0",
                    Lifecycle::Finished,
                    Completeness::Complete,
                    90,
                    doc_ids(0..50),
                    YieldStatus::Shortfall,
                ),
                p1_half,
            ],
        );
        // Simulate coordinator detecting incomplete forwarding after aggregation.
        agg_incomplete.completeness = Completeness::Incomplete;
        refresh_yield_comparison(&mut agg_incomplete);
        let yr_inc: YieldReport =
            serde_json::from_value(agg_incomplete.kind_parts["yield_report"].clone()).unwrap();
        assert_eq!(yr_inc.status, YieldStatus::Passed);
        assert_eq!(yr_inc.qualified, Some(90));
        let cmp = yr_inc.comparison.unwrap();
        assert!(!cmp.eligible_for_deletion_comparison);
        assert!(!cmp.baseline_eligible);
        assert!(
            cmp.withheld_reasons
                .iter()
                .any(|r| r == "completeness_incomplete")
        );
    }

    #[test]
    fn partition_yield_running_placeholder_and_all_needs_review_codes_preserve_verdict() {
        use goodfetch_protocol::run::AxisReason;

        use super::{
            YieldReport, YieldStatus, aggregate_reports_with_availability, running_placeholder,
        };

        // 1. Live running Partition placeholder (no yield_report + member_unavailable=true)
        // stays YieldStatus::Running + Verdict::Verified (never Unavailable / NeedsReview).
        let p0_done = yield_partition_report(
            "crawl-p0",
            Lifecycle::Finished,
            Completeness::Complete,
            90,
            doc_ids(0..50),
            YieldStatus::Shortfall,
        );
        let p1_placeholder = running_placeholder(
            &RunId::parse("crawl-p1").unwrap(),
            SystemTime::UNIX_EPOCH,
            RunUsage::default(),
        );
        let agg_live = aggregate_reports_with_availability(
            &RunId::parse("crawl-live-placeholder").unwrap(),
            &[p0_done, p1_placeholder],
            true,
        );
        assert_eq!(agg_live.lifecycle, Lifecycle::Running);
        assert_eq!(agg_live.verdict, Verdict::Verified);
        assert_eq!(agg_live.verdict_reasons, Vec::new());
        let yr_live: YieldReport =
            serde_json::from_value(agg_live.kind_parts["yield_report"].clone()).unwrap();
        assert_eq!(yr_live.status, YieldStatus::Running);
        assert_eq!(yr_live.qualified, None);

        // 2. Live NeedsReview codes (`browser.block_classification`, `session_recovery_unconfirmed`)
        // stay NeedsReview (never falsely escalated to Rejected) when global union passes.
        for code in [
            "browser.block_classification",
            "session_recovery_unconfirmed",
            super::REPORT_PART_FAILED,
        ] {
            let mut p0_nr = yield_partition_report(
                "crawl-p0",
                Lifecycle::Finished,
                Completeness::Complete,
                90,
                doc_ids(0..50),
                YieldStatus::Shortfall,
            );
            p0_nr.verdict_reasons.push(AxisReason {
                code: code.to_owned(),
                message: format!("{code} active"),
                count: None,
                call_id: None,
            });
            let p1_half = yield_partition_report(
                "crawl-p1",
                Lifecycle::Finished,
                Completeness::Complete,
                90,
                doc_ids(40..90),
                YieldStatus::Shortfall,
            );
            let agg = aggregate_reports(
                &RunId::parse("crawl-nr-preserve").unwrap(),
                &[p0_nr, p1_half],
            );
            assert_eq!(
                agg.verdict,
                Verdict::NeedsReview,
                "code `{code}` must stay NeedsReview, not Rejected"
            );
        }

        // 3. `pre_yield_verdict` on YieldReport preserves even an unknown future NeedsReview code.
        let mut p0_future = yield_partition_report(
            "crawl-p0",
            Lifecycle::Finished,
            Completeness::Complete,
            90,
            doc_ids(0..50),
            YieldStatus::Shortfall,
        );
        p0_future.verdict_reasons.push(AxisReason {
            code: "future_review_check".to_owned(),
            message: "future review check".to_owned(),
            count: None,
            call_id: None,
        });
        let mut yr_future: YieldReport =
            serde_json::from_value(p0_future.kind_parts["yield_report"].clone()).unwrap();
        yr_future.pre_yield_verdict = Some(Verdict::NeedsReview);
        p0_future.kind_parts.insert(
            "yield_report".to_owned(),
            serde_json::to_value(yr_future).unwrap(),
        );
        let p1_half = yield_partition_report(
            "crawl-p1",
            Lifecycle::Finished,
            Completeness::Complete,
            90,
            doc_ids(40..90),
            YieldStatus::Shortfall,
        );
        let agg_future = aggregate_reports(
            &RunId::parse("crawl-future-nr").unwrap(),
            &[p0_future, p1_half],
        );
        assert_eq!(agg_future.verdict, Verdict::NeedsReview);
    }

    #[test]
    fn partition_yield_preserves_post_yield_needs_review_despite_stale_verified_pre_yield_verdict()
    {
        use goodfetch_protocol::run::AxisReason;

        use super::{REPORT_PART_FAILED, UNCERTAIN_EFFECTS, YieldReport, YieldStatus};

        for code in [UNCERTAIN_EFFECTS, REPORT_PART_FAILED] {
            // Case A: local `YieldStatus::Shortfall` (global union 90 >= 90 passes) with
            // stale `pre_yield_verdict: Some(Verdict::Verified)` + post-yield `NeedsReview` reason.
            let mut p0_shortfall = yield_partition_report(
                "crawl-p0",
                Lifecycle::Finished,
                Completeness::Complete,
                90,
                doc_ids(0..50),
                YieldStatus::Shortfall,
            );
            let mut yr0: YieldReport =
                serde_json::from_value(p0_shortfall.kind_parts["yield_report"].clone()).unwrap();
            yr0.pre_yield_verdict = Some(Verdict::Verified);
            p0_shortfall.kind_parts.insert(
                "yield_report".to_owned(),
                serde_json::to_value(yr0).unwrap(),
            );
            p0_shortfall.verdict_reasons.push(AxisReason {
                code: code.to_owned(),
                message: format!("{code} recorded after yield"),
                count: Some(1),
                call_id: None,
            });
            let p1_half = yield_partition_report(
                "crawl-p1",
                Lifecycle::Finished,
                Completeness::Complete,
                90,
                doc_ids(40..90),
                YieldStatus::Shortfall,
            );
            let agg_shortfall = aggregate_reports(
                &RunId::parse("crawl-post-yield-shortfall").unwrap(),
                &[p0_shortfall, p1_half],
            );
            assert_eq!(
                agg_shortfall.verdict,
                Verdict::NeedsReview,
                "post-yield `{code}` under Shortfall must stay NeedsReview, not Verified"
            );
            assert!(
                agg_shortfall.verdict_reasons.iter().any(|r| r.code == code),
                "post-yield `{code}` reason must be preserved"
            );

            // Case B: local `YieldStatus::Passed` with `report.verdict == Verdict::NeedsReview`,
            // stale `pre_yield_verdict: Some(Verdict::Verified)`, and post-yield reason.
            let mut p0_passed = yield_partition_report(
                "crawl-p0",
                Lifecycle::Finished,
                Completeness::Complete,
                90,
                doc_ids(0..90),
                YieldStatus::Passed,
            );
            let mut yr_passed: YieldReport =
                serde_json::from_value(p0_passed.kind_parts["yield_report"].clone()).unwrap();
            yr_passed.pre_yield_verdict = Some(Verdict::Verified);
            p0_passed.kind_parts.insert(
                "yield_report".to_owned(),
                serde_json::to_value(yr_passed).unwrap(),
            );
            p0_passed.needs_review(AxisReason {
                code: code.to_owned(),
                message: format!("{code} recorded after yield"),
                count: Some(1),
                call_id: None,
            });
            let p1_passed = yield_partition_report(
                "crawl-p1",
                Lifecycle::Finished,
                Completeness::Complete,
                90,
                doc_ids(0..90),
                YieldStatus::Passed,
            );
            let agg_passed = aggregate_reports(
                &RunId::parse("crawl-post-yield-passed").unwrap(),
                &[p0_passed, p1_passed],
            );
            assert_eq!(
                agg_passed.verdict,
                Verdict::NeedsReview,
                "post-yield `{code}` under Passed must stay NeedsReview, not Verified"
            );
            assert!(
                agg_passed.verdict_reasons.iter().any(|r| r.code == code),
                "post-yield `{code}` reason must be preserved"
            );
        }
    }
}
