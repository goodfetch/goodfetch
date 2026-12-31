//! Foxhound crawl crate wiring: [`contribution`], [`contribution_with`],
//! run-state table registration, resumed-crawl driver hook, and entry-point
//! RPC handlers (`crawl.serve`, `crawl.read`, `batch.start`).

use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_engine::run::run_error;
use goodfetch_engine::runs::{Driving, EndedBy, ReopenRedeclared};
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::{CallContext, CallError, Contribution, Handler};
use goodfetch_fetch_tier::FetchTiers;
use goodfetch_protocol::foxhound::batch::{BATCH_START, BatchStartParams, BatchStarted};
use goodfetch_protocol::foxhound::crawl::{CRAWL_SERVE, CRAWL_START};
use goodfetch_protocol::foxhound::read::{CRAWL_READ, CrawlReadParams, CrawlReadResult};
use goodfetch_protocol::foxhound::settings::{
    FEATURE_SWITCHED_OFF, PROVENANCE_LOG, SWITCHED_OFF_FEATURES,
};
use goodfetch_protocol::run::{RUN_NOT_FOUND, RunDetails, RunId, RunKind, RunParams, RunReport};
use goodfetch_sink::Sinks;

use super::{StartMode, start_with_options};
use crate::batch;
use crate::batch_ledger;
use crate::code_free;
use crate::delivery;
use crate::direct_read;
use crate::enqueue;
use crate::hooks;
use crate::labels;
use crate::outcomes;
use crate::push;
use crate::retry;
use crate::runtime::CrawlRuntime;
use crate::seeding;
use crate::servable;
use crate::serving::Crawls;
use crate::tier_choice;
use crate::work_items;

/// What Foxhound's crawl adds to the engine: `crawl.start`, `crawl.serve`,
/// a handler's enqueue and push, the seeds added to a running crawl, the reads of
/// its outcomes, the re-admission of its failures, the work items', Records' and outcomes' tables of every
/// run file, the driver a resumed crawl starts again with, and the Audit
/// record of each per-page feature a Run switches off (ADR 0138). Its crawl
/// requests are fetched on the tiers of `tiers` (spec #579), the value
/// Foxhound's composition also hands Collie's pages, and which finds the
/// Run of a raw call naming a page they serve (ADR 0099). Its crawls
/// deliver their Records to the Sinks of `sinks` (ADR 0026), the value of
/// Foxhound's composition.
pub fn contribution(tiers: FetchTiers, sinks: Sinks) -> Contribution {
    contribution_with(&CrawlRuntime::new(tiers, sinks))
}

/// Same as [`contribution`], sharing `runtime` with sibling Foxhound crates
/// such as `goodfetch-partitioned-crawl` (ADR 0087).
pub fn contribution_with(runtime: &CrawlRuntime) -> Contribution {
    let crawls = runtime.crawls.clone();
    let tiers = runtime.tiers.clone();
    let starting = runtime.clone();
    let reading = runtime.clone();
    let batching = runtime.clone();
    let serving = crawls.clone();
    let [read_outcomes, read_failed_requests] = outcomes::handlers();
    let [add_seed, add_seeds] = seeding::handlers(&crawls);
    let [batch_append, batch_deliver, batch_snapshot, batch_retry] = batch::handlers(runtime);
    let [read_links, enqueue_links, enqueue_links_by_clicking] =
        enqueue::links::handlers(&crawls, &tiers);
    let [kept_response, kept_responses] = crate::kept_responses::handlers(&crawls, &tiers);
    let [run_export_static, static_export_save_as] = crate::static_export::handlers();
    // A per-page feature switched off is recorded once per Run (ADR 0138).
    let contribution = SWITCHED_OFF_FEATURES.into_iter().fold(
        Contribution::new("goodfetch-crawl"),
        |contribution, setting| {
            contribution.with_recorded_weakening(setting, &FEATURE_SWITCHED_OFF, setting.default)
        },
    );
    let contribution = contribution
        .with_handler(Handler::new(&CRAWL_START, move |params, context| {
            Box::pin(start_with_options(
                starting.clone(),
                params,
                context,
                StartMode::Crawl,
            ))
        }))
        .with_handler(Handler::new(&CRAWL_READ, move |params, context| {
            read_direct(reading.clone(), params, context)
        }))
        .with_handler(Handler::new(&BATCH_START, move |params, context| {
            start_batch(batching.clone(), params, context)
        }))
        .with_handler(batch_append)
        .with_handler(batch_deliver)
        .with_handler(batch_snapshot)
        .with_handler(batch_retry)
        .with_handler(crate::map::handler(&tiers))
        .with_handler(Handler::new(&CRAWL_SERVE, move |params, context| {
            serve(params, context, serving.clone())
        }))
        .with_handler(crate::run_handler::handler(crawls.clone(), tiers.clone()))
        .with_handler(crate::run_hook::handler(crawls.clone(), tiers.clone()))
        .with_handler(enqueue::handler(crawls.clone(), tiers.clone()))
        .with_handler(push::handler(crawls.clone()))
        .with_handler(read_links)
        .with_handler(enqueue_links)
        .with_handler(enqueue_links_by_clicking)
        .with_handler(kept_response)
        .with_handler(kept_responses)
        .with_handler(add_seed)
        .with_handler(add_seeds)
        .with_handler(read_outcomes)
        .with_handler(read_failed_requests)
        .with_handler(retry::handler(runtime.clone()))
        .with_handler(crate::dataset_list::handler())
        .with_handler(crate::report::handler())
        .with_handler(crate::quality_compare::handler())
        .with_handler(run_export_static)
        .with_handler(static_export_save_as);
    attach_tables_and_driver(contribution, runtime)
}

fn attach_tables_and_driver(contribution: Contribution, runtime: &CrawlRuntime) -> Contribution {
    let crawls = runtime.crawls.clone();
    let tiers = runtime.tiers.clone();
    let driver_runtime = runtime.clone();
    contribution
        .with_run_state_tables(work_items::TABLES)
        .with_run_state_tables(batch_ledger::TABLES)
        .with_run_state_tables(crate::warc::TABLES)
        .with_run_state_tables(labels::TABLES)
        .with_run_state_tables(code_free::TABLES)
        .with_run_state_tables(hooks::TABLES)
        .with_run_state_tables(tier_choice::TABLES)
        .with_report_part(Arc::new(crate::report::CrawlParts))
        .with_report_part(Arc::new(crate::completeness::StoppedParts))
        .with_progress_part(Arc::new(crate::progress::CrawlProgress))
        .with_run_of_call(Arc::new(tiers))
        .with_run_of_call(Arc::new(goodfetch_dataset::ExportRunOfCall))
        .with_attempt_staging(Arc::new(crawls))
        .with_sampled_folder(
            goodfetch_engine::StorageHolds::from_shared_type(
                &goodfetch_protocol::foxhound::warc::WARC_SAMPLED_FOLDER,
            ),
            Arc::new(|settings| {
                settings
                    .get::<Option<&str>>(&goodfetch_protocol::foxhound::warc::WARC_FOLDER)
                    .filter(|path| !path.is_empty())
                    .map(std::path::PathBuf::from)
            }),
        )
        .with_driver(
            RunKind::Crawl,
            Arc::new(move |run, context, settings| {
                driver_runtime.drive_resumed_crawl_future(run, context, settings, None)
            }),
            DRIVING,
        )
}

/// How a crawl goes, which the engine learns with its driver (ADR 0099):
/// its driver ends it once its work is done, its claims defer their charges
/// (ADR 0138's note of #1926), so its start declares their bound (#2117),
/// `provenance.log` says whether it keeps a Provenance log, and its delivery
/// opens and serves its admission, which holds a Politeness of the Run's own
/// (#2171), and a reopen no start declared its Hooks in code again for is
/// refused when it has any (ADR 0104's note of #2912).
pub(super) const DRIVING: Driving = Driving {
    ended_by: EndedBy::Driver,
    defers_charges: true,
    provenance_log: Some(&PROVENANCE_LOG),
    admits: true,
    reopen_check: Some(reopen_check),
};

/// Validates a crawl reopen (`run.resume` or `run.retry_failed`) against
/// the listener, persisted Hooks (when not redeclared), and `fetch.strict_http` / tier /
/// servable / Label browser-source rules before reopening the Run (ADR 0104's
/// note of #2912; Spec #4754 / #4850).
fn reopen_check(
    connection: &rusqlite::Connection,
    run_id: &RunId,
    settings: Option<&Resolved>,
    redeclared: ReopenRedeclared,
) -> rusqlite::Result<Result<(), CallError>> {
    if !redeclared.hooks
        && let Err(error) = hooks::undeclared(connection, run_id)?
    {
        return Ok(Err(error));
    }
    if let Some(settings) = settings {
        if let Err(error) = delivery::check_websub_listener(settings) {
            return Ok(Err(error));
        }
        let declared = if redeclared.labels {
            BTreeMap::new()
        } else {
            labels::read(connection)?
        };
        if let Err(error) = servable::check_reopen_settings(settings, &declared, None) {
            return Ok(Err(error));
        }
    }
    Ok(Ok(()))
}

/// Joins the calling Connection's handler to the live crawl the params
/// name, until the Run ends, whose report it answers, or the call ends.
async fn serve(
    params: RunParams,
    context: CallContext,
    crawls: Crawls,
) -> Result<RunReport, CallError> {
    let Some(_stays) = crawls.join(&params.run_id, context.clone()).await else {
        return Err(CallError::new(
            &RUN_NOT_FOUND,
            format!(
                "This engine runs no crawl `{}` to serve: it ended, or another engine runs it.",
                params.run_id
            ),
            &RunDetails {
                run_id: params.run_id,
                path: None,
            },
        ));
    };
    context
        .runs()
        .ended(params.run_id)
        .await
        .map_err(|error| run_error(error, &context))
}

async fn read_direct(
    runtime: CrawlRuntime,
    params: CrawlReadParams,
    context: CallContext,
) -> Result<CrawlReadResult, CallError> {
    let (start_params, prepared) = direct_read::prepare(params);
    let started = Box::pin(start_with_options(
        runtime,
        start_params,
        context.clone(),
        StartMode::Read,
    ))
    .await?;
    direct_read::finish(prepared, started, &context).await
}

async fn start_batch(
    runtime: CrawlRuntime,
    params: BatchStartParams,
    context: CallContext,
) -> Result<BatchStarted, CallError> {
    let (start_params, batch_init) = batch::prepare_start(params, &context)?;
    let result_cell = Arc::clone(&batch_init.result);
    let started = Box::pin(start_with_options(
        runtime,
        start_params,
        context.clone(),
        StartMode::Batch(batch_init),
    ))
    .await?;
    batch::finish_start(started, result_cell, &context).await
}
