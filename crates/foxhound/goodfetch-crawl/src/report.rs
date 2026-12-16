//! What a crawl adds to its Run's report (ADR 0102), through the
//! composition's report part: `requests`, how its requests ended, from each
//! one's latest outcome, with the counts by skip reason, Error code and
//! Block cause, and those left pending; `records`, per Dataset, the Records
//! its succeeded requests committed, dropped and rejected; `learned_rules`,
//! the rules its Frontier learned, each with its evidence and every URL it
//! merged (ADR 0005); `sitemaps`, per sitemap seed, its sitemaps read,
//! those it could not read with their URL and why, and how many of their
//! entries were added and not added, by reason (ADRs 0093 and 0102); and,
//! for a crawl that finished with no seed reaching a handler, `nothingDone`'s
//! `no_seed_handled`, counting its seeds by why each never reached one; and
//! the Verdict `needs_review` when it ran with `fetch.block_classification`
//! switched off, a check its results rely on (ADR 0029). A Run of another
//! kind gets none of them.

use std::collections::BTreeMap;
use std::time::UNIX_EPOCH;

use goodfetch_engine::run::{run_error, through_owner};
use goodfetch_engine::run_state::run_row;
use goodfetch_engine::runs::{ReportPart, RunError};
use goodfetch_engine::{CallContext, CallError, Handler};
use goodfetch_protocol::foxhound::continuous::CRAWL_CONTINUOUS;
use goodfetch_protocol::foxhound::frontier::Enqueued;
use goodfetch_protocol::foxhound::outcomes::{
    CrawlRequestOutcome, DatasetRecords, Ending, OutcomeKind,
};
use goodfetch_protocol::foxhound::report::{
    CountOf, CrawlRunReport, RUN_NOT_CONTINUOUS, RUN_REPORT_SO_FAR, RequestCounts, RunReportSoFar,
};
use goodfetch_protocol::foxhound::settings::FETCH_BLOCK_CLASSIFICATION;
use goodfetch_protocol::foxhound::yield_check::REPORT_PART_FAILED;
use goodfetch_protocol::run::{
    AxisReason, Lifecycle, NothingDone, RunDetails, RunKind, RunParams, RunReport, SeedsKept,
};
use goodfetch_protocol::settings::SESSION_PAGE_CHECK;
use rusqlite::{Connection, OptionalExtension as _};

/// The handler of `run.report_so_far` (ADR 0139).
pub(crate) fn handler() -> Handler {
    Handler::new(&RUN_REPORT_SO_FAR, report_so_far)
}

async fn report_so_far(
    params: RunParams,
    context: CallContext,
) -> Result<RunReportSoFar, CallError> {
    if let Some(answer) =
        through_owner(&context, &RUN_REPORT_SO_FAR, &params.run_id, &params).await?
    {
        return Ok(answer);
    }
    let failed = |error: RunError| run_error(error, &context);
    let mut reader = context
        .runs()
        .reader(params.run_id.clone())
        .await
        .map_err(failed)?;
    let continuous = reader
        .read(
            |connection| match run_row::fixed_setting_bool(connection, CRAWL_CONTINUOUS.name) {
                Ok(flag) => Ok(Some(flag)),
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(error) => Err(error),
            },
        )
        .await
        .map_err(failed)?;
    match continuous {
        None => return Err(failed(RunError::NotFound(params.run_id))),
        Some(false) => {
            return Err(CallError::new(
                &RUN_NOT_CONTINUOUS,
                format!(
                    "The Run `{}` is not a Continuous crawl, so `run.report_so_far` does not apply to it; call `run.report` once it ends.",
                    params.run_id
                ),
                &RunDetails {
                    run_id: params.run_id,
                    path: None,
                },
            ));
        }
        Some(true) => {}
    }
    let report = context
        .runs()
        .report_snapshot(params.run_id)
        .await
        .map_err(failed)?;
    let encoded = serde_json::to_value(&report).map_err(|error| {
        CallError::protocol(
            goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
            format!("Run report did not encode: {error}"),
        )
    })?;
    let crawl: CrawlRunReport = serde_json::from_value(encoded).map_err(|error| {
        CallError::protocol(
            goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
            format!("Crawl report did not decode: {error}"),
        )
    })?;
    Ok(RunReportSoFar::from_crawl_report(crawl))
}

/// The crawl's part of its Run's report.
pub(crate) struct CrawlParts;

/// Applies the crawl's fact-only Verdict rule for weakened settings (ADR 0029):
/// switching off `fetch.block_classification` or `session.page_check` removes
/// a check the crawl's results rely on, whether or not the Run's end was
/// written.
fn apply_weakened_verdict(report: &mut RunReport) {
    if report
        .weakened
        .iter()
        .any(|setting| setting.key == FETCH_BLOCK_CLASSIFICATION.name)
    {
        report.needs_review(AxisReason {
            code: FETCH_BLOCK_CLASSIFICATION.name.to_owned(),
            message: format!(
                "`{}` was switched off: no document was read for a Challenge or a captcha, so a page a site blocked may be among the results.",
                FETCH_BLOCK_CLASSIFICATION.name
            ),
            count: None,
            call_id: None,
        });
    }
    if report
        .weakened
        .iter()
        .any(|setting| setting.key == SESSION_PAGE_CHECK.name)
    {
        report.needs_review(AxisReason {
            code: SESSION_PAGE_CHECK.name.to_owned(),
            message: format!(
                "`{}` was switched off: no Page check ran, so pages were delivered unchecked.",
                SESSION_PAGE_CHECK.name
            ),
            count: None,
            call_id: None,
        });
    }
}

fn note_component_failure(report: &mut RunReport, component: &str, error: &impl std::fmt::Display) {
    tracing::warn!(%error, run_id = %report.run_id, component, "a crawl report component could not be read; marking review required");
    report.needs_review(AxisReason {
        code: REPORT_PART_FAILED.to_owned(),
        message: format!(
            "Crawl report component `{component}` could not be read, so the Verdict requires review: {error}"
        ),
        count: None,
        call_id: None,
    });
}

enum YieldPolicyState {
    Declared(crate::yield_check::YieldPolicy),
    NoneDeclared,
    Unreadable,
}

fn read_fixed_settings(
    connection: &Connection,
    report: &mut RunReport,
) -> (bool, YieldPolicyState) {
    let fixed = connection
        .prepare_cached("SELECT fixed_settings FROM run")
        .and_then(|mut cached| cached.query_row([], |row| row.get::<_, String>(0)))
        .and_then(|raw| {
            serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&raw).map_err(
                |error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                },
            )
        });
    match fixed {
        Ok(fixed) => {
            let continuous = fixed
                .get(CRAWL_CONTINUOUS.name)
                .and_then(serde_json::Value::as_bool)
                == Some(true);
            let policy = match crate::yield_check::YieldPolicy::from_fixed_settings(&fixed) {
                Some(policy) => YieldPolicyState::Declared(policy),
                None => YieldPolicyState::NoneDeclared,
            };
            (continuous, policy)
        }
        Err(error) => {
            note_component_failure(report, "fixed_settings", &error);
            (false, YieldPolicyState::Unreadable)
        }
    }
}

fn fill_frontier_parts(connection: &Connection, continuous: bool, report: &mut RunReport) {
    match goodfetch_frontier::learned_rules_with_totals(connection, continuous) {
        Ok(rules) => {
            report.kind_parts.insert(
                "learned_rules".to_owned(),
                serde_json::to_value(rules).expect("invariant: learned rules encode"),
            );
        }
        Err(error) => note_component_failure(report, "learned_rules", &error),
    }
    match goodfetch_frontier::sitemap::reports(connection) {
        Ok(sitemaps) => {
            if !sitemaps.is_empty() {
                report.kind_parts.insert(
                    "sitemaps".to_owned(),
                    serde_json::to_value(sitemaps).expect("invariant: sitemap counts encode"),
                );
            }
        }
        Err(error) => note_component_failure(report, "sitemaps", &error),
    }
    match goodfetch_frontier::syndication::reports(connection) {
        Ok(sources) => {
            if !sources.is_empty() {
                report.kind_parts.insert(
                    "sources".to_owned(),
                    serde_json::to_value(sources).expect("invariant: source counts encode"),
                );
            }
        }
        Err(error) => note_component_failure(report, "sources", &error),
    }
    match goodfetch_frontier::revisit::at_min_floor(connection) {
        Ok(revisits_at_min) => {
            if !revisits_at_min.is_empty() {
                report.kind_parts.insert(
                    "revisits_at_min".to_owned(),
                    serde_json::to_value(revisits_at_min)
                        .expect("invariant: revisits_at_min encodes"),
                );
            }
        }
        Err(error) => note_component_failure(report, "revisits_at_min", &error),
    }
    if continuous {
        let now_ms = report
            .ended_at
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        match goodfetch_frontier::revisit::freshness(connection, now_ms) {
            Ok(freshness) => {
                report.kind_parts.insert(
                    "freshness".to_owned(),
                    serde_json::to_value(freshness).expect("invariant: freshness encodes"),
                );
            }
            Err(error) => note_component_failure(report, "freshness", &error),
        }
    }
}

fn fill_nothing_done(connection: &Connection, report: &mut RunReport) {
    match connection
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM work_items WHERE attempts > 0)")
        .and_then(|mut cached| cached.query_row([], |row| row.get::<_, bool>(0)))
    {
        Ok(handled) => {
            if report.nothing_done.is_none() && report.lifecycle == Lifecycle::Finished && !handled
            {
                match kept(connection) {
                    Ok(seeds) => {
                        report.nothing_done = Some(NothingDone::NoSeedHandled { seeds });
                    }
                    Err(error) => note_component_failure(report, "seeds_kept", &error),
                }
            }
        }
        Err(error) => note_component_failure(report, "work_items_handled", &error),
    }
}

impl ReportPart for CrawlParts {
    fn fill(&self, connection: &Connection, report: &mut RunReport) -> rusqlite::Result<()> {
        if !run_row::is_of_kind(connection, RunKind::Crawl)? {
            return Ok(());
        }
        apply_weakened_verdict(report);
        match ended(connection) {
            Ok((requests, records)) => {
                report.kind_parts.insert(
                    "requests".to_owned(),
                    serde_json::to_value(requests).expect("invariant: request counts encode"),
                );
                report.kind_parts.insert(
                    "records".to_owned(),
                    serde_json::to_value(records).expect("invariant: Record counts encode"),
                );
            }
            Err(error) => note_component_failure(report, "requests_and_records", &error),
        }
        let (continuous, yield_policy) = read_fixed_settings(connection, report);
        fill_frontier_parts(connection, continuous, report);
        match yield_policy {
            YieldPolicyState::Declared(policy) => {
                crate::yield_check::apply_report(connection, &policy, report);
            }
            YieldPolicyState::NoneDeclared => {}
            YieldPolicyState::Unreadable => crate::yield_check::apply_without_state(report),
        }
        fill_nothing_done(connection, report);
        Ok(())
    }

    fn fill_without_state(&self, kind: RunKind, report: &mut RunReport) {
        if kind == RunKind::Crawl {
            apply_weakened_verdict(report);
            crate::yield_check::apply_without_state(report);
        }
    }
}

/// How many seeds each reason kept from a handler, in the order of the
/// reasons: the reason the Frontier did not add one, or how its request
/// ended before its handler ran.
fn kept(connection: &Connection) -> rusqlite::Result<Vec<SeedsKept>> {
    let mut kept: BTreeMap<String, u64> = BTreeMap::new();
    let mut latest = connection.prepare_cached(
        "SELECT outcome FROM outcomes WHERE work_item = ?1 ORDER BY position DESC LIMIT 1",
    )?;
    for answer in goodfetch_frontier::seeds::answers(connection)? {
        let reason = match answer {
            Enqueued::NotAdded { reason, .. } => Some(name_of(serde_json::to_value(reason))),
            Enqueued::Added { id, .. } => latest
                .query_row([id], |row| row.get::<_, String>(0))
                .optional()?
                .map(|outcome| serde_json::from_str::<CrawlRequestOutcome>(&outcome))
                .transpose()
                .map_err(undecoded)?
                .map(|outcome| ended_as(&outcome.ending)),
        };
        if let Some(reason) = reason {
            *kept.entry(reason).or_insert(0) += 1;
        }
    }
    Ok(kept
        .into_iter()
        .map(|(reason, count)| SeedsKept { reason, count })
        .collect())
}

/// A run-state value that could not be read as JSON.
fn undecoded(error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(error))
}

/// The wire name of a value encoded as a string.
fn name_of(encoded: serde_json::Result<serde_json::Value>) -> String {
    match encoded {
        Ok(serde_json::Value::String(name)) => name,
        _ => String::new(),
    }
}

/// What an ending is named by: its skip reason, Error code or Block cause,
/// `succeeded`, or the tag of an ending a newer engine wrote.
fn ended_as(ending: &Ending) -> String {
    match ending {
        Ending::Succeeded { .. } => "succeeded".to_owned(),
        Ending::Failed { error } => error.code.clone(),
        Ending::Skipped { reason, .. } => name_of(serde_json::to_value(reason)),
        Ending::Blocked { cause } => cause.as_str().to_owned(),
        Ending::Unchanged => "unchanged".to_owned(),
        Ending::Gone => "gone".to_owned(),
        unknown => unknown.kind().as_str().to_owned(),
    }
}

/// How the crawl's requests ended, by each ended one's latest outcome, as
/// the commits of its outcomes and re-admissions counted them, a request
/// pending again counted only pending, and its Records per Dataset: a few
/// rows, whatever the number of requests, so each progress read is cheap.
pub(crate) fn ended(
    connection: &Connection,
) -> rusqlite::Result<(RequestCounts, Vec<DatasetRecords>)> {
    const SUCCEEDED: &str = OutcomeKind::Succeeded.as_str();
    const FAILED: &str = OutcomeKind::Failed.as_str();
    const SKIPPED: &str = OutcomeKind::Skipped.as_str();
    const BLOCKED: &str = OutcomeKind::Blocked.as_str();
    const UNCHANGED: &str = OutcomeKind::Unchanged.as_str();
    const GONE: &str = OutcomeKind::Gone.as_str();
    let mut counts = RequestCounts {
        pending: crate::work_items::left(connection)?,
        ..RequestCounts::default()
    };
    let (requests, records) = crate::work_items::ended_counts(connection)?;
    for (kind, name, count) in requests {
        let (total, by) = match kind.as_str() {
            SUCCEEDED => (&mut counts.succeeded, None),
            FAILED => (&mut counts.failed, Some(&mut counts.by_error_code)),
            SKIPPED => (&mut counts.skipped, Some(&mut counts.by_skip_reason)),
            BLOCKED => (&mut counts.blocked, Some(&mut counts.by_block_cause)),
            UNCHANGED => (&mut counts.unchanged, None),
            GONE => (&mut counts.gone, None),
            _ => continue,
        };
        *total += count;
        if let Some(by) = by {
            by.push(CountOf { name, count });
        }
    }
    Ok((counts, records))
}
