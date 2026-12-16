//! `run.compare_quality` handler and pure comparison evaluator (spec #4752,
//! issue #4849).
//!
//! Reads committed Run state and Dataset Records strictly through the engine's
//! authorized `context.runs()` reader and `goodfetch_dataset::read` (never
//! touching `goodfetch-dataset`'s internal record staging). When disabled,
//! performs zero Run or Dataset reads.

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_dataset::{Declarations, Query};
use goodfetch_engine::run::{run_error, through_owner};
use goodfetch_engine::run_state::run_row;
use goodfetch_engine::runs::RunError;
use goodfetch_engine::{CallContext, CallError, Handler};
use goodfetch_protocol::connection::{CALL_CANCELLED, CallCancelledDetails, CancelledBy};
use goodfetch_protocol::foxhound::dataset::{DATASET_UNKNOWN, DatasetUnknownDetails};
use goodfetch_protocol::foxhound::outcomes::RESPONSE_UNAVAILABLE;
use goodfetch_protocol::foxhound::quality_compare::{
    DEFAULT_QUALITY_WINDOW, FieldCoverage, MAX_BASIS_POINTS, MAX_QUALITY_WINDOW,
    QualityErrorBreakdown, QualityFinding, QualityFindingSeverity, QualityPopulation,
    QualityStatus, QualityThresholds, RUN_COMPARE_QUALITY, RunCompareQualityParams,
    RunCompareQualityResult, RunQualityEntry,
};
use goodfetch_protocol::foxhound::report::RequestCounts;
use goodfetch_protocol::foxhound::yield_check::{
    CRAWL_YIELD_ELIGIBILITY, CRAWL_YIELD_NORMALIZE_URL, CRAWL_YIELD_OUTPUT, YieldEndingSnapshot,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::{Completeness, Lifecycle, RunId, RunKind, Verdict};
use rusqlite::Connection;
use serde_json::Value;

use crate::batch_ledger::{CallerAuthority, authorize_batch, read_meta};

const RECORD_PAGE_SIZE: usize = 256;

/// Registers the `run.compare_quality` handler on Foxhound's crawl contribution.
pub(crate) fn handler() -> Handler {
    Handler::new(&RUN_COMPARE_QUALITY, compare_quality)
}

struct ScannedRun {
    entry: RunQualityEntry,
    output_scope: Option<String>,
    normalize_scope: Option<String>,
    field_counts: BTreeMap<String, u64>,
    observed_fields: BTreeSet<String>,
}

async fn compare_quality(
    params: RunCompareQualityParams,
    context: CallContext,
) -> Result<RunCompareQualityResult, CallError> {
    validate_params(&params)?;

    let window = params.window.unwrap_or(DEFAULT_QUALITY_WINDOW);
    let population = if params.sample_size.is_some() {
        QualityPopulation::Sample
    } else {
        QualityPopulation::Complete
    };

    if params.disabled == Some(true) {
        return Ok(disabled_result(&params, window, population));
    }

    if let Some(answer) =
        through_owner(&context, &RUN_COMPARE_QUALITY, &params.run_id, &params).await?
    {
        return Ok(answer);
    }

    check_cancelled(&context)?;
    let caller = CallerAuthority::from_context(&context);
    let (dataset, current_scan) = inspect_current_run(&context, &params, &caller).await?;
    let mut reads_performed = 1_u64;

    let expected_eligibility = params
        .eligibility
        .clone()
        .or_else(|| current_scan.entry.eligibility.clone())
        .unwrap_or_else(|| "committed".to_owned());

    let mut seen_history = BTreeSet::new();
    let unique_history: Vec<&RunId> = params
        .history_run_ids
        .iter()
        .filter(|id| seen_history.insert((*id).clone()))
        .take(window as usize)
        .collect();

    let mut history_scans = Vec::with_capacity(unique_history.len());
    for hist_id in unique_history {
        check_cancelled(&context)?;
        if hist_id == &params.run_id {
            history_scans.push(excluded_entry(
                hist_id.clone(),
                false,
                "same_run_as_current",
            ));
            continue;
        }
        let scan = inspect_history_run(
            &context,
            hist_id,
            &dataset,
            params.sample_size,
            &expected_eligibility,
            current_scan.output_scope.as_deref(),
            current_scan.normalize_scope.as_deref(),
            &caller,
        )
        .await;
        reads_performed = reads_performed.saturating_add(1);
        history_scans.push(scan);
    }

    Ok(evaluate_comparison(
        &params,
        dataset,
        window,
        population,
        reads_performed,
        &expected_eligibility,
        current_scan,
        history_scans,
    ))
}

fn validate_params(params: &RunCompareQualityParams) -> Result<(), CallError> {
    if let Some(window) = params.window
        && (window == 0 || window > MAX_QUALITY_WINDOW)
    {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("`window` must be between 1 and {MAX_QUALITY_WINDOW}, got {window}"),
        ));
    }
    if params.sample_size == Some(0) {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "`sample_size` must be at least 1 when set".to_owned(),
        ));
    }
    if let Some(t) = &params.thresholds {
        for (name, val) in [
            ("min_field_coverage_bps", t.min_field_coverage_bps),
            ("max_field_drop_bps", t.max_field_drop_bps),
            ("max_volume_drop_bps", t.max_volume_drop_bps),
            ("max_blocked_bps", t.max_blocked_bps),
            ("max_error_bps", t.max_error_bps),
            ("max_unavailable_bps", t.max_unavailable_bps),
        ] {
            if let Some(bps) = val
                && bps > MAX_BASIS_POINTS
            {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("`thresholds.{name}` must be <= {MAX_BASIS_POINTS}, got {bps}"),
                ));
            }
        }
    }
    Ok(())
}

fn cancelled_error() -> CallError {
    CallError::new(
        &CALL_CANCELLED,
        "The call was cancelled by its Client.",
        &CallCancelledDetails {
            by: CancelledBy::Client,
            closed: None,
            person: None,
        },
    )
}

fn check_cancelled(context: &CallContext) -> Result<(), CallError> {
    if context.is_cancelled() {
        return Err(cancelled_error());
    }
    Ok(())
}

fn disabled_result(
    params: &RunCompareQualityParams,
    window: u32,
    population: QualityPopulation,
) -> RunCompareQualityResult {
    let dataset = params
        .dataset
        .clone()
        .unwrap_or_else(|| "default".to_owned());
    RunCompareQualityResult {
        run_id: params.run_id.clone(),
        dataset,
        status: QualityStatus::Disabled,
        population,
        window,
        sample_size: params.sample_size,
        reads_performed: 0,
        incomplete_coverage: false,
        suppressed_reasons: Vec::new(),
        current: RunQualityEntry {
            run_id: params.run_id.clone(),
            accessible: false,
            comparable: false,
            exclusion_reason: Some("disabled".to_owned()),
            lifecycle: None,
            verdict: None,
            completeness: None,
            eligibility: None,
            records_total: None,
            records_inspected: 0,
            errors: None,
            prior_endings: Vec::new(),
        },
        history: Vec::new(),
        field_coverage: Vec::new(),
        findings: Vec::new(),
    }
}

async fn inspect_current_run(
    context: &CallContext,
    params: &RunCompareQualityParams,
    caller: &CallerAuthority,
) -> Result<(String, ScannedRun), CallError> {
    let failed = |error: RunError| run_error(error, context);
    let mut reader = context
        .runs()
        .reader(params.run_id.clone())
        .await
        .map_err(failed)?;
    let report = context
        .runs()
        .report_snapshot(params.run_id.clone())
        .await
        .map_err(failed)?;

    let run_id = params.run_id.clone();
    let caller = caller.clone();
    let requested_ds = params.dataset.clone();
    let sample_size = params.sample_size;
    let raw = reader
        .read(move |conn| {
            if let Some(meta) = read_meta(conn)?
                && let Err(err) = authorize_batch(&run_id, Some(&meta), &caller)
            {
                return Ok(Err(err));
            }
            read_run_snapshot(conn, requested_ds.as_deref(), sample_size).map(Ok)
        })
        .await
        .map_err(failed)??;

    if !raw.is_crawl {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("Run `{}` is not a crawl Run", params.run_id),
        ));
    }
    if let Some(explicit) = &params.dataset
        && !raw.dataset_exists
    {
        return Err(CallError::new(
            &DATASET_UNKNOWN,
            format!(
                "Dataset `{explicit}` is not declared on Run `{}`",
                params.run_id
            ),
            &DatasetUnknownDetails {
                dataset: explicit.clone(),
                declared: raw.declared_datasets,
            },
        ));
    }

    let entry = RunQualityEntry {
        run_id: params.run_id.clone(),
        accessible: true,
        comparable: true,
        exclusion_reason: None,
        lifecycle: Some(report.lifecycle),
        verdict: Some(report.verdict),
        completeness: Some(report.completeness),
        eligibility: Some(raw.eligibility),
        records_total: Some(raw.records_total),
        records_inspected: raw.records_inspected,
        errors: Some(raw.errors),
        prior_endings: raw.prior_endings,
    };
    Ok((
        raw.resolved_dataset,
        ScannedRun {
            entry,
            output_scope: Some(raw.output_scope),
            normalize_scope: Some(raw.normalize_scope),
            field_counts: raw.field_counts,
            observed_fields: raw.observed_fields,
        },
    ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "history inspection compares caller authorization and scope invariants against current run"
)]
async fn inspect_history_run(
    context: &CallContext,
    hist_id: &RunId,
    dataset: &str,
    sample_size: Option<u32>,
    expected_eligibility: &str,
    expected_output: Option<&str>,
    expected_norm: Option<&str>,
    caller: &CallerAuthority,
) -> ScannedRun {
    let Ok(mut reader) = context.runs().reader(hist_id.clone()).await else {
        return excluded_entry(hist_id.clone(), false, "inaccessible_history");
    };
    let Ok(report) = context.runs().report_snapshot(hist_id.clone()).await else {
        return excluded_entry(hist_id.clone(), false, "inaccessible_history");
    };
    let ds = dataset.to_owned();
    let hist_run_id = hist_id.clone();
    let caller = caller.clone();
    let Ok(raw_result) = reader
        .read(move |conn| {
            if let Some(meta) = read_meta(conn)?
                && let Err(err) = authorize_batch(&hist_run_id, Some(&meta), &caller)
            {
                return Ok(Err(err));
            }
            read_run_snapshot(conn, Some(&ds), sample_size).map(Ok)
        })
        .await
    else {
        return excluded_entry(hist_id.clone(), false, "inaccessible_history");
    };
    let Ok(raw) = raw_result else {
        return excluded_entry(hist_id.clone(), false, "inaccessible_history");
    };
    if !raw.is_crawl {
        return excluded_entry(hist_id.clone(), true, "mismatched_scope");
    }

    let exclusion_reason = if !raw.dataset_exists {
        Some("mismatched_scope".to_owned())
    } else if report.lifecycle != Lifecycle::Finished {
        Some("history_not_finished".to_owned())
    } else if report.completeness != Completeness::Complete {
        Some("history_incomplete".to_owned())
    } else if report.verdict == Verdict::Rejected {
        Some("history_rejected".to_owned())
    } else if raw.eligibility != expected_eligibility {
        Some("mismatched_eligibility".to_owned())
    } else if expected_output.is_some_and(|exp| exp != raw.output_scope)
        || expected_norm.is_some_and(|exp| exp != raw.normalize_scope)
    {
        Some("mismatched_scope".to_owned())
    } else {
        None
    };

    let comparable = exclusion_reason.is_none();
    ScannedRun {
        entry: RunQualityEntry {
            run_id: hist_id.clone(),
            accessible: true,
            comparable,
            exclusion_reason,
            lifecycle: Some(report.lifecycle),
            verdict: Some(report.verdict),
            completeness: Some(report.completeness),
            eligibility: Some(raw.eligibility),
            records_total: raw.dataset_exists.then_some(raw.records_total),
            records_inspected: raw.records_inspected,
            errors: Some(raw.errors),
            prior_endings: raw.prior_endings,
        },
        output_scope: Some(raw.output_scope),
        normalize_scope: Some(raw.normalize_scope),
        field_counts: raw.field_counts,
        observed_fields: raw.observed_fields,
    }
}

fn excluded_entry(run_id: RunId, accessible: bool, reason: &str) -> ScannedRun {
    ScannedRun {
        entry: RunQualityEntry {
            run_id,
            accessible,
            comparable: false,
            exclusion_reason: Some(reason.to_owned()),
            lifecycle: None,
            verdict: None,
            completeness: None,
            eligibility: None,
            records_total: None,
            records_inspected: 0,
            errors: None,
            prior_endings: Vec::new(),
        },
        output_scope: None,
        normalize_scope: None,
        field_counts: BTreeMap::new(),
        observed_fields: BTreeSet::new(),
    }
}

struct RawRunSnapshot {
    is_crawl: bool,
    resolved_dataset: String,
    dataset_exists: bool,
    declared_datasets: Vec<String>,
    eligibility: String,
    output_scope: String,
    normalize_scope: String,
    records_total: u64,
    records_inspected: u64,
    errors: QualityErrorBreakdown,
    prior_endings: Vec<YieldEndingSnapshot>,
    field_counts: BTreeMap<String, u64>,
    observed_fields: BTreeSet<String>,
}

fn read_run_snapshot(
    connection: &Connection,
    requested_dataset: Option<&str>,
    sample_size: Option<u32>,
) -> rusqlite::Result<RawRunSnapshot> {
    if !run_row::is_of_kind(connection, RunKind::Crawl)? {
        return Ok(RawRunSnapshot {
            is_crawl: false,
            resolved_dataset: requested_dataset.unwrap_or("default").to_owned(),
            dataset_exists: false,
            declared_datasets: Vec::new(),
            eligibility: String::new(),
            output_scope: String::new(),
            normalize_scope: String::new(),
            records_total: 0,
            records_inspected: 0,
            errors: QualityErrorBreakdown::default(),
            prior_endings: Vec::new(),
            field_counts: BTreeMap::new(),
            observed_fields: BTreeSet::new(),
        });
    }

    let fixed_raw: String = connection
        .prepare_cached("SELECT fixed_settings FROM run")?
        .query_row([], |row| row.get(0))?;
    let fixed: serde_json::Map<String, Value> =
        serde_json::from_str(&fixed_raw).unwrap_or_default();
    let eligibility = fixed
        .get(CRAWL_YIELD_ELIGIBILITY.name)
        .and_then(Value::as_str)
        .unwrap_or("committed")
        .to_owned();
    let output_scope = fixed
        .get(CRAWL_YIELD_OUTPUT.name)
        .and_then(Value::as_str)
        .unwrap_or("records")
        .to_owned();
    let normalize_scope = fixed
        .get(CRAWL_YIELD_NORMALIZE_URL.name)
        .and_then(Value::as_str)
        .unwrap_or("canonical")
        .to_owned();

    let (requests, record_counts) = crate::report::ended(connection)?;
    let errors = breakdown_errors(&requests);
    let prior_endings = crate::yield_check::read_prior_endings(connection).unwrap_or_default();

    let declarations = Declarations::read(connection)?;
    let declared_datasets: Vec<String> = declarations
        .declarations()
        .iter()
        .map(|d| d.name.clone())
        .collect();
    let (resolved_dataset, dataset_exists) = resolve_dataset(&declarations, requested_dataset);
    let records_total = record_counts
        .iter()
        .find(|ds| ds.dataset == resolved_dataset)
        .map_or(0, |ds| ds.committed);

    let (records_inspected, field_counts, observed_fields) = if dataset_exists {
        scan_dataset_fields(connection, &resolved_dataset, sample_size)?
    } else {
        (0, BTreeMap::new(), BTreeSet::new())
    };

    Ok(RawRunSnapshot {
        is_crawl: true,
        resolved_dataset,
        dataset_exists,
        declared_datasets,
        eligibility,
        output_scope,
        normalize_scope,
        records_total,
        records_inspected,
        errors,
        prior_endings,
        field_counts,
        observed_fields,
    })
}

fn resolve_dataset(declarations: &Declarations, requested: Option<&str>) -> (String, bool) {
    if let Some(name) = requested {
        let exists = declarations.readable(name).is_ok();
        return (name.to_owned(), exists);
    }
    if declarations.readable("default").is_ok() {
        return ("default".to_owned(), true);
    }
    if declarations.readable("pages").is_ok() {
        return ("pages".to_owned(), true);
    }
    ("default".to_owned(), false)
}

fn scan_dataset_fields(
    connection: &Connection,
    dataset: &str,
    sample_size: Option<u32>,
) -> rusqlite::Result<(u64, BTreeMap<String, u64>, BTreeSet<String>)> {
    let mut after = 0_u64;
    let mut inspected = 0_u64;
    let limit = sample_size.map(u64::from);
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut observed: BTreeSet<String> = BTreeSet::new();

    loop {
        let remaining = match limit {
            Some(cap) => {
                let left = cap.saturating_sub(inspected);
                if left == 0 {
                    break;
                }
                usize::try_from(left)
                    .unwrap_or(RECORD_PAGE_SIZE)
                    .min(RECORD_PAGE_SIZE)
            }
            None => RECORD_PAGE_SIZE,
        };
        let page = goodfetch_dataset::read(
            connection,
            Query {
                dataset,
                after,
                through: None,
                wall: None,
            },
            remaining,
        )?;
        if page.is_empty() {
            break;
        }
        for record in &page {
            after = record.number;
            inspected = inspected.saturating_add(1);
            if let Some(obj) = record.value.as_object() {
                for (key, value) in obj {
                    observed.insert(key.clone());
                    if !value.is_null() {
                        *counts.entry(key.clone()).or_default() += 1;
                    }
                }
            }
        }
        if page.len() < remaining {
            break;
        }
    }
    Ok((inspected, counts, observed))
}

/// Distinguishes blocked responses, unavailable responses, and page failures.
pub(crate) fn breakdown_errors(requests: &RequestCounts) -> QualityErrorBreakdown {
    let response_unavailable: u64 = requests
        .by_error_code
        .iter()
        .filter(|entry| is_unavailable_error_code(&entry.name))
        .map(|entry| entry.count)
        .sum();
    let failed = requests.failed.saturating_sub(response_unavailable);
    let denominator = requests
        .succeeded
        .saturating_add(requests.blocked)
        .saturating_add(response_unavailable)
        .saturating_add(failed);
    QualityErrorBreakdown {
        succeeded: requests.succeeded,
        blocked: requests.blocked,
        response_unavailable,
        failed,
        skipped: requests.skipped,
        denominator,
        blocked_bps: ratio_bps(requests.blocked, denominator),
        unavailable_bps: ratio_bps(response_unavailable, denominator),
        failed_bps: ratio_bps(failed, denominator),
    }
}

fn is_unavailable_error_code(code: &str) -> bool {
    code == RESPONSE_UNAVAILABLE.name
        || code.ends_with("_unavailable")
        || matches!(
            code,
            "name_not_resolved"
                | "name_lookup_failed"
                | "timeout"
                | "navigation_timeout"
                | "network_error"
        )
}

pub(crate) fn ratio_bps(numerator: u64, denominator: u64) -> Option<u32> {
    if denominator == 0 {
        return None;
    }
    let scaled = u128::from(numerator).saturating_mul(u128::from(MAX_BASIS_POINTS))
        / u128::from(denominator);
    Some(u32::try_from(scaled).unwrap_or(MAX_BASIS_POINTS))
}

#[expect(
    clippy::too_many_arguments,
    reason = "pure comparison evaluator takes explicit already-validated inputs"
)]
fn evaluate_comparison(
    params: &RunCompareQualityParams,
    dataset: String,
    window: u32,
    population: QualityPopulation,
    reads_performed: u64,
    expected_eligibility: &str,
    mut current: ScannedRun,
    history: Vec<ScannedRun>,
) -> RunCompareQualityResult {
    let mut suppressed_reasons = Vec::new();
    let mut incomplete_coverage = population == QualityPopulation::Sample;

    if current.entry.completeness != Some(Completeness::Complete) {
        incomplete_coverage = true;
    }
    if current.entry.eligibility.as_deref() != Some(expected_eligibility) {
        current.entry.comparable = false;
        current.entry.exclusion_reason = Some("mismatched_eligibility".to_owned());
        push_unique(&mut suppressed_reasons, "mismatched_eligibility");
    }
    let current_not_finished_reason = match current.entry.lifecycle {
        Some(Lifecycle::Finished) => None,
        Some(Lifecycle::Running) => Some("current_run_running"),
        Some(Lifecycle::Stopped) => Some("current_run_stopped"),
        Some(Lifecycle::Failed) => Some("current_run_failed"),
        None => Some("current_run_not_finished"),
    };
    if current_not_finished_reason.is_some() {
        incomplete_coverage = true;
    }

    let comparable_history: Vec<&ScannedRun> =
        history.iter().filter(|h| h.entry.comparable).collect();
    let any_history_excluded = history
        .iter()
        .any(|h| !h.entry.accessible || !h.entry.comparable);
    if any_history_excluded {
        incomplete_coverage = true;
    }

    let field_coverage = build_field_coverage(&params.fields, &current, &comparable_history);
    let mut findings = Vec::new();

    if let Some(thresholds) = &params.thresholds {
        if let Some(reason) = current_not_finished_reason {
            push_unique(&mut suppressed_reasons, reason);
        } else if !current.entry.comparable {
            push_unique(&mut suppressed_reasons, "mismatched_eligibility");
        } else {
            evaluate_thresholds(
                thresholds,
                population,
                &current,
                &history,
                &comparable_history,
                any_history_excluded,
                &field_coverage,
                &mut findings,
                &mut suppressed_reasons,
            );
        }
    } else if !params.history_run_ids.is_empty()
        && (comparable_history.is_empty() || any_history_excluded)
    {
        record_history_suppression(&history, &mut suppressed_reasons);
    }

    let status = resolve_status(&findings, &suppressed_reasons);

    RunCompareQualityResult {
        run_id: params.run_id.clone(),
        dataset,
        status,
        population,
        window,
        sample_size: params.sample_size,
        reads_performed,
        incomplete_coverage,
        suppressed_reasons,
        current: current.entry,
        history: history.into_iter().map(|h| h.entry).collect(),
        field_coverage,
        findings,
    }
}

fn build_field_coverage(
    requested_fields: &[String],
    current: &ScannedRun,
    comparable_history: &[&ScannedRun],
) -> Vec<FieldCoverage> {
    let fields: Vec<String> = if requested_fields.is_empty() {
        let mut all = current.observed_fields.clone();
        for hist in comparable_history {
            all.extend(hist.observed_fields.iter().cloned());
        }
        all.into_iter().collect()
    } else {
        let mut seen = BTreeSet::new();
        requested_fields
            .iter()
            .filter(|f| seen.insert((*f).clone()))
            .cloned()
            .collect()
    };

    let has_baseline = !comparable_history.is_empty();
    let baseline_den: u64 = comparable_history
        .iter()
        .map(|h| h.entry.records_inspected)
        .sum();
    let current_den = current.entry.records_inspected;

    fields
        .into_iter()
        .map(|field| {
            let num = current.field_counts.get(&field).copied().unwrap_or(0);
            let cov = ratio_bps(num, current_den);
            let (base_num, base_den, base_cov, delta) = if has_baseline {
                let b_num: u64 = comparable_history
                    .iter()
                    .map(|h| h.field_counts.get(&field).copied().unwrap_or(0))
                    .sum();
                let b_cov = ratio_bps(b_num, baseline_den);
                let delta = match (cov, b_cov) {
                    (Some(c), Some(b)) => {
                        Some(i32::try_from(c).unwrap_or(0) - i32::try_from(b).unwrap_or(0))
                    }
                    _ => None,
                };
                (Some(b_num), Some(baseline_den), b_cov, delta)
            } else {
                (None, None, None, None)
            };
            FieldCoverage {
                field,
                numerator: num,
                denominator: current_den,
                coverage_bps: cov,
                baseline_numerator: base_num,
                baseline_denominator: base_den,
                baseline_coverage_bps: base_cov,
                delta_bps: delta,
            }
        })
        .collect()
}

#[expect(
    clippy::too_many_arguments,
    reason = "threshold evaluator aggregates current, history, and field coverage together"
)]
fn evaluate_thresholds(
    thresholds: &QualityThresholds,
    population: QualityPopulation,
    current: &ScannedRun,
    all_history: &[ScannedRun],
    comparable_history: &[&ScannedRun],
    any_history_excluded: bool,
    field_coverage: &[FieldCoverage],
    findings: &mut Vec<QualityFinding>,
    suppressed_reasons: &mut Vec<String>,
) {
    let severity = match population {
        QualityPopulation::Complete => QualityFindingSeverity::Reject,
        QualityPopulation::Sample => QualityFindingSeverity::Warn,
    };

    evaluate_current_error_thresholds(thresholds, severity, current, findings, suppressed_reasons);

    // Only a complete current Run may reject on field coverage or volume drops (#4849).
    if current.entry.completeness != Some(Completeness::Complete) {
        if thresholds.min_field_coverage_bps.is_some()
            || thresholds.max_field_drop_bps.is_some()
            || thresholds.max_volume_drop_bps.is_some()
        {
            let reason = match current.entry.completeness {
                Some(Completeness::Unverified) => "current_run_unverified",
                _ => "current_run_incomplete",
            };
            push_unique(suppressed_reasons, reason);
        }
        return;
    }

    evaluate_field_min_threshold(
        thresholds,
        severity,
        field_coverage,
        findings,
        suppressed_reasons,
    );
    evaluate_history_thresholds(
        thresholds,
        severity,
        current,
        all_history,
        comparable_history,
        any_history_excluded,
        field_coverage,
        findings,
        suppressed_reasons,
    );
}

fn evaluate_current_error_thresholds(
    thresholds: &QualityThresholds,
    severity: QualityFindingSeverity,
    current: &ScannedRun,
    findings: &mut Vec<QualityFinding>,
    suppressed_reasons: &mut Vec<String>,
) {
    let Some(errors) = current.entry.errors.as_ref() else {
        return;
    };
    for (code, observed, limit, label) in [
        (
            "blocked_rate_exceeded",
            errors.blocked_bps,
            thresholds.max_blocked_bps,
            "Blocked response",
        ),
        (
            "error_rate_exceeded",
            errors.failed_bps,
            thresholds.max_error_bps,
            "Page failure",
        ),
        (
            "unavailable_rate_exceeded",
            errors.unavailable_bps,
            thresholds.max_unavailable_bps,
            "Response unavailable",
        ),
    ] {
        let Some(max_bps) = limit else { continue };
        let Some(obs_bps) = observed else {
            push_unique(suppressed_reasons, "zero_denominator");
            continue;
        };
        if obs_bps > max_bps {
            findings.push(QualityFinding {
                code: code.to_owned(),
                severity,
                field: None,
                observed_bps: obs_bps,
                threshold_bps: max_bps,
                baseline_bps: None,
                message: format!("{label} share {obs_bps} bps exceeded threshold {max_bps} bps."),
            });
        }
    }
}

fn evaluate_field_min_threshold(
    thresholds: &QualityThresholds,
    severity: QualityFindingSeverity,
    field_coverage: &[FieldCoverage],
    findings: &mut Vec<QualityFinding>,
    suppressed_reasons: &mut Vec<String>,
) {
    let Some(min_bps) = thresholds.min_field_coverage_bps else {
        return;
    };
    if field_coverage.is_empty() {
        push_unique(suppressed_reasons, "zero_denominator");
        return;
    }
    for fc in field_coverage {
        let Some(cov) = fc.coverage_bps else {
            push_unique(suppressed_reasons, "zero_denominator");
            continue;
        };
        if cov < min_bps {
            findings.push(QualityFinding {
                code: "field_coverage_below_min".to_owned(),
                severity,
                field: Some(fc.field.clone()),
                observed_bps: cov,
                threshold_bps: min_bps,
                baseline_bps: fc.baseline_coverage_bps,
                message: format!(
                    "Field `{}` coverage {cov} bps fell below minimum {min_bps} bps.",
                    fc.field
                ),
            });
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "historical threshold evaluator compares current and baseline slices directly"
)]
fn evaluate_history_thresholds(
    thresholds: &QualityThresholds,
    severity: QualityFindingSeverity,
    current: &ScannedRun,
    all_history: &[ScannedRun],
    comparable_history: &[&ScannedRun],
    any_history_excluded: bool,
    field_coverage: &[FieldCoverage],
    findings: &mut Vec<QualityFinding>,
    suppressed_reasons: &mut Vec<String>,
) {
    if thresholds.max_field_drop_bps.is_none() && thresholds.max_volume_drop_bps.is_none() {
        return;
    }
    // Suppress historical conclusions whenever history is missing or any history
    // entry in the window is inaccessible/incomparable (#4849).
    if comparable_history.is_empty() || any_history_excluded {
        record_history_suppression(all_history, suppressed_reasons);
        return;
    }
    if let Some(max_drop) = thresholds.max_field_drop_bps {
        if field_coverage.is_empty() {
            push_unique(suppressed_reasons, "zero_denominator");
        } else {
            for fc in field_coverage {
                let (Some(cur), Some(base)) = (fc.coverage_bps, fc.baseline_coverage_bps) else {
                    push_unique(suppressed_reasons, "zero_denominator");
                    continue;
                };
                let drop = base.saturating_sub(cur);
                if drop > max_drop {
                    findings.push(QualityFinding {
                        code: "field_coverage_drop".to_owned(),
                        severity,
                        field: Some(fc.field.clone()),
                        observed_bps: drop,
                        threshold_bps: max_drop,
                        baseline_bps: Some(base),
                        message: format!(
                            "Field `{}` coverage dropped by {drop} bps (from {base} to {cur}), exceeding {max_drop} bps.",
                            fc.field
                        ),
                    });
                }
            }
        }
    }
    if let Some(max_vol_drop) = thresholds.max_volume_drop_bps {
        let count = u64::try_from(comparable_history.len()).unwrap_or(1);
        let base_sum: u64 = comparable_history
            .iter()
            .filter_map(|h| h.entry.records_total)
            .sum();
        let cur_total = current.entry.records_total.unwrap_or(0);
        if base_sum == 0 {
            push_unique(suppressed_reasons, "zero_denominator");
        } else {
            let scaled_cur = u128::from(cur_total).saturating_mul(u128::from(count));
            let base_u128 = u128::from(base_sum);
            let drop_bps = if scaled_cur >= base_u128 {
                0_u32
            } else {
                let diff = base_u128.saturating_sub(scaled_cur);
                let bps = diff.saturating_mul(u128::from(MAX_BASIS_POINTS)) / base_u128;
                u32::try_from(bps).unwrap_or(MAX_BASIS_POINTS)
            };
            if drop_bps > max_vol_drop {
                findings.push(QualityFinding {
                    code: "volume_drop".to_owned(),
                    severity,
                    field: None,
                    observed_bps: drop_bps,
                    threshold_bps: max_vol_drop,
                    baseline_bps: Some(MAX_BASIS_POINTS),
                    message: format!(
                        "Record volume dropped by {drop_bps} bps vs comparable history, exceeding {max_vol_drop} bps."
                    ),
                });
            }
        }
    }
}

fn record_history_suppression(all_history: &[ScannedRun], suppressed_reasons: &mut Vec<String>) {
    if all_history.is_empty() {
        push_unique(suppressed_reasons, "missing_history");
        return;
    }
    for h in all_history {
        if let Some(reason) = &h.entry.exclusion_reason {
            push_unique(suppressed_reasons, reason);
        }
    }
    if suppressed_reasons.is_empty() {
        push_unique(suppressed_reasons, "stale_or_incomparable_history");
    }
}

fn resolve_status(findings: &[QualityFinding], suppressed_reasons: &[String]) -> QualityStatus {
    if findings
        .iter()
        .any(|f| f.severity == QualityFindingSeverity::Reject)
    {
        QualityStatus::Rejected
    } else if !findings.is_empty() {
        QualityStatus::Warned
    } else if !suppressed_reasons.is_empty() {
        QualityStatus::Suppressed
    } else {
        QualityStatus::Passed
    }
}

fn push_unique(list: &mut Vec<String>, item: &str) {
    if !list.iter().any(|existing| existing == item) {
        list.push(item.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_returns_typed_call_cancelled_error() {
        let err = cancelled_error();
        assert_eq!(err.code(), Some(CALL_CANCELLED.name));
    }
}
