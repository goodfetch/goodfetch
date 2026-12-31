//! `crawl.start` admission, initialization, and handoff into the crawl
//! delivery loop (ADRs 0028, 0087, 0093 and 0102).
//!
//! Crate wiring lives in `contribution`, pre-start validation and startup
//! notices in `validate`, checkpoint and interrupted-Run resume in `resume`,
//! and the shared runtime / M5 partition handoff facade in `crate::runtime`.

mod contribution;
mod resume;
mod validate;

#[cfg(test)]
pub(crate) mod tests;
#[cfg(test)]
use crate::runtime::map_handoff_state_error;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use goodfetch_dataset::Datasets;
use goodfetch_engine::admission::Keys;
use goodfetch_engine::egress::Policy;
use goodfetch_engine::run::{StartLimits, checkpoint_interval, start_error};
use goodfetch_engine::run_state::run_row;
use goodfetch_engine::runs::{Initialize, Start, Started};
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_fetch_tier::FetchTiers;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::foxhound::continuous::CRAWL_CONTINUOUS;
use goodfetch_protocol::foxhound::crawl::{
    CRAWL_KEEP_ALIVE, CrawlStartParams, CrawlStarted, LabelDeclaration, Seed,
};
use goodfetch_protocol::foxhound::frontier::Enqueued;
use goodfetch_protocol::foxhound::hook::CrawlHookDeclaration;
use goodfetch_protocol::run::{Lifecycle, RunId, RunKind, RunStarted, StartInput, StartedAs};
use goodfetch_sink::Sinks;

pub use contribution::{contribution, contribution_with};

use contribution::DRIVING;
use resume::{ResumeFromStartArgs, ResumeTarget, resume_from_start, schema_unchanged};
use validate::{
    PreparedStartBudget, ResolvedLabelSettings, StartBudget, ValidatedCrawlConfig,
    notify_personal_data, prepare_recording_and_egress, prepare_start_budget,
    record_label_trap_links_off, validate_crawl_config, weakened_settings,
};

use crate::batch;
use crate::batch_ledger;
use crate::code_free::{self, CodeFree, CodeFreeCrawl};
use crate::crawl_run::CrawlRun;
use crate::delivery;
use crate::hooks;
use crate::invariants::Invariants;
use crate::labels;
use crate::partition::{
    MembershipWriter, PartitionRouter, PartitionStartOptions, StartResumeAttach,
};
use crate::run_state;
use crate::runtime::CrawlRuntime;
use crate::serving::Crawls;
use crate::tier_choice::TierChoices;
use crate::work_items::{self, CheckedSeed};

impl CrawlRuntime {
    /// Starts one Partition Run of a Partitioned crawl with its own
    /// [`PartitionStartOptions`] (`extra_limit_scopes`, `PartitionRouter`,
    /// membership persistence hook, and optional empty initial seeds).
    ///
    /// # Errors
    ///
    /// Any start refusal from `crawl.start`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it resolves may leave the Partition Run
    /// partially initialized or already started on the engine.
    pub async fn start_partition(
        &self,
        params: CrawlStartParams,
        initial_seeds: Vec<Seed>,
        options: PartitionStartOptions,
        context: CallContext,
    ) -> Result<RunStarted, CallError> {
        let future: std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<CrawlStarted, CallError>> + Send>,
        > = Box::pin(start_with_options(
            self.clone(),
            params,
            context,
            StartMode::Partition {
                initial_seeds,
                options,
            },
        ));
        future.await.map(|started| started.started)
    }
}

enum StartMode {
    Crawl,
    Read,
    Batch(batch::BatchStartInit),
    Partition {
        initial_seeds: Vec<Seed>,
        options: PartitionStartOptions,
    },
}

struct UnpackedPartitionOptions {
    extra_limit_scopes: Vec<goodfetch_protocol::run::LimitScope>,
    router: Option<Arc<dyn PartitionRouter>>,
    membership_writer: Option<MembershipWriter>,
    initial_held_domains: Vec<String>,
    start_resume_attach: Option<StartResumeAttach>,
}

impl UnpackedPartitionOptions {
    fn from_option(options: Option<PartitionStartOptions>) -> Self {
        match options {
            Some(opts) => Self {
                extra_limit_scopes: opts.extra_limit_scopes,
                router: Some(opts.router),
                membership_writer: opts.membership_writer,
                initial_held_domains: opts.initial_held_domains,
                start_resume_attach: opts.start_resume_attach,
            },
            None => Self {
                extra_limit_scopes: Vec::new(),
                router: None,
                membership_writer: None,
                initial_held_domains: Vec::new(),
                start_resume_attach: None,
            },
        }
    }
}

struct StartSetup {
    invariants: Invariants,
    datasets: Datasets,
    avoid_trap_links: labels::TrapLinksAvoidance,
    unpacked: UnpackedPartitionOptions,
    existing_seeds: Option<Vec<Enqueued>>,
    declarations: StartDeclarations,
    recording: goodfetch_engine::run::PreparedRecording,
    egress: Policy,
    param_seeds: Vec<Seed>,
    tags: goodfetch_protocol::run::Tags,
    detached: bool,
    extraction: Option<goodfetch_protocol::foxhound::crawl::CrawlExtraction>,
}

struct PartitionTarget {
    router: Option<Arc<dyn PartitionRouter>>,
    initial_held_domains: Vec<String>,
    start_resume_attach: Option<StartResumeAttach>,
}

struct StartDeclarations {
    opening: Datasets,
    declared: BTreeMap<String, LabelDeclaration>,
    serving: Invariants,
    crawl: Option<CodeFreeCrawl>,
    labels: labels::Declared,
    hooks: Vec<CrawlHookDeclaration>,
}

impl StartDeclarations {
    fn into_kept(self) -> (KeptDeclarations, Vec<CrawlHookDeclaration>) {
        (
            KeptDeclarations {
                datasets: self.opening,
                declared: self.declared,
                payloads: self.serving.payloads().clone(),
                crawl: self.crawl,
            },
            self.hooks,
        )
    }
}

struct KeptDeclarations {
    datasets: Datasets,
    declared: BTreeMap<String, LabelDeclaration>,
    payloads: goodfetch_frontier::payload::PayloadRules,
    crawl: Option<CodeFreeCrawl>,
}

impl KeptDeclarations {
    fn into_tuple(
        self,
    ) -> (
        Datasets,
        BTreeMap<String, LabelDeclaration>,
        goodfetch_frontier::payload::PayloadRules,
        Option<CodeFreeCrawl>,
    ) {
        (self.datasets, self.declared, self.payloads, self.crawl)
    }
}

/// A start's inputs: its `seeds`, and its `recording` when given (carrying
/// pinned `archive_sha256` and `restrictions_fingerprint` for `strict_replay`).
fn seed_inputs(
    seeds: &[Seed],
    recording_input: Option<&serde_json::Value>,
) -> BTreeMap<StartInput, serde_json::Value> {
    let mut inputs = BTreeMap::from([(
        StartInput::Seeds,
        serde_json::to_value(seeds).expect("invariant: seeds encode as JSON"),
    )]);
    if let Some(recording) = recording_input {
        inputs.insert(StartInput::Recording, recording.clone());
    }
    inputs
}

async fn build_start_setup(
    params: CrawlStartParams,
    prep: &mut PreparedStartBudget,
    sinks: Sinks,
    partition_options: Option<PartitionStartOptions>,
    context: &CallContext,
) -> Result<StartSetup, CallError> {
    let ValidatedCrawlConfig {
        invariants,
        avoid_trap_links,
        labels,
        datasets,
        label_names,
        label_resolved,
    } = validate_crawl_config(
        &params,
        &prep.budget.settings,
        prep.pages.take(),
        sinks,
        &prep.own_sinks,
        context,
    )
    .await?;
    let unpacked = UnpackedPartitionOptions::from_option(partition_options);
    let invariants = invariants.with_partition_router(unpacked.router.clone());
    let existing_seeds = schema_unchanged(
        context,
        prep.run_id.as_ref(),
        prep.checkpoint.as_deref(),
        &invariants,
        &datasets,
    )
    .await?;
    let (recording, egress) = prepare_recording_and_egress(
        &params,
        prep.checkpoint.as_deref().and_then(std::path::Path::to_str),
        prep.budget.settings.resolved(),
        ResolvedLabelSettings {
            names: &label_names,
            resolved: &label_resolved,
        },
        context,
    )
    .await?;
    let declarations = StartDeclarations {
        opening: datasets.clone(),
        declared: params.labels,
        serving: invariants.clone(),
        crawl: CodeFreeCrawl::of(params.extraction.clone(), params.declaration.clone()),
        labels,
        hooks: params.hooks,
    };
    Ok(StartSetup {
        invariants,
        datasets,
        avoid_trap_links,
        unpacked,
        existing_seeds,
        declarations,
        recording,
        egress,
        param_seeds: params.seeds.iter().cloned().collect(),
        tags: params.tags,
        detached: params.detached,
        extraction: params.extraction,
    })
}

async fn start_with_options(
    runtime: CrawlRuntime,
    mut params: CrawlStartParams,
    context: CallContext,
    mode: StartMode,
) -> Result<CrawlStarted, CallError> {
    let work = context.runs().counted_work();
    let mut prep = prepare_start_budget(
        &mut params,
        &runtime.pages,
        &work,
        matches!(mode, StartMode::Read),
        &context,
    )
    .await?;
    let (override_seeds, partition_options, batch_start) = match mode {
        StartMode::Crawl | StartMode::Read => (None, None, None),
        StartMode::Batch(init) => (None, None, Some(init)),
        StartMode::Partition {
            initial_seeds,
            options,
        } => (Some(initial_seeds), Some(options), None),
    };
    let setup = build_start_setup(
        params,
        &mut prep,
        runtime.sinks,
        partition_options,
        &context,
    )
    .await?;
    if let Some(checkpoint) = prep.checkpoint {
        let run_id = prep
            .run_id
            .expect("invariant: checkpoint requires run_id, checked above");
        return Box::pin(resume::start_from_checkpoint(
            &context,
            checkpoint,
            run_id,
            setup,
            prep.budget,
            prep.own_sinks,
            runtime,
        ))
        .await;
    }
    let (scope_seeds, seeds) = match override_seeds {
        Some(initial_seeds) => (setup.param_seeds, initial_seeds),
        None => (Vec::new(), setup.param_seeds),
    };
    let inputs = seed_inputs(&seeds, setup.recording.recording_input());
    let admitted = match batch_start {
        Some(_) => Vec::new(),
        None => admitted_seeds(
            setup.existing_seeds.is_some(),
            setup.extraction.as_ref(),
            &setup.invariants,
            seeds,
            &work,
        )?,
    };
    open_and_finish_start(OpenAndFinishStartArgs {
        run_id: prep.run_id,
        tags: setup.tags,
        inputs,
        detached: setup.detached,
        invariants: setup.invariants,
        datasets: setup.datasets,
        avoid_trap_links: setup.avoid_trap_links,
        admitted,
        scope_seeds,
        unpacked: setup.unpacked,
        recording: setup.recording,
        context,
        runtime,
        own_sinks: prep.own_sinks,
        budget: prep.budget,
        egress: setup.egress,
        declarations: setup.declarations,
        existing_seeds: setup.existing_seeds,
        batch_start,
    })
    .await
}

fn admitted_seeds(
    has_existing: bool,
    extraction: Option<&goodfetch_protocol::foxhound::crawl::CrawlExtraction>,
    invariants: &Invariants,
    seeds: Vec<Seed>,
    work: &goodfetch_counted_work::CountedWork,
) -> Result<Vec<CheckedSeed>, CallError> {
    if has_existing {
        return Ok(Vec::new());
    }
    Ok(code_free::admitted(
        extraction,
        work_items::check_seeds(invariants, seeds, work)?,
    ))
}

struct OpenAndFinishStartArgs {
    run_id: Option<RunId>,
    tags: goodfetch_protocol::run::Tags,
    inputs: BTreeMap<StartInput, serde_json::Value>,
    detached: bool,
    invariants: Invariants,
    datasets: Datasets,
    avoid_trap_links: labels::TrapLinksAvoidance,
    admitted: Vec<CheckedSeed>,
    scope_seeds: Vec<Seed>,
    unpacked: UnpackedPartitionOptions,
    recording: goodfetch_engine::run::PreparedRecording,
    context: CallContext,
    runtime: CrawlRuntime,
    own_sinks: BTreeSet<String>,
    budget: StartBudget,
    egress: Policy,
    declarations: StartDeclarations,
    existing_seeds: Option<Vec<Enqueued>>,
    batch_start: Option<batch::BatchStartInit>,
}

async fn open_and_finish_start(args: OpenAndFinishStartArgs) -> Result<CrawlStarted, CallError> {
    let keys = args.context.runs().keys(args.budget.settings.resolved());
    let new_answers: Arc<OnceLock<Vec<Enqueued>>> = Arc::default();
    let init = initialize(InitializeArgs {
        invariants: args.invariants,
        declared: args.declarations.declared.clone(),
        datasets: args.datasets,
        recording: args.declarations.crawl.clone(),
        hooks: args.declarations.hooks.clone(),
        keys,
        seeding: args.egress.clone(),
        admitted: args.admitted,
        scope_seeds: args.scope_seeds,
        membership_writer: args.unpacked.membership_writer,
        kept_answers: Arc::clone(&new_answers),
        batch_start: args.batch_start,
    });
    let started = open_crawl_run(OpenCrawlRunArgs {
        context: &args.context,
        run_id: args.run_id,
        tags: args.tags,
        inputs: args.inputs,
        detached: args.detached,
        timeout: args.budget.timeout,
        settings: &args.budget.settings,
        avoid_trap_links: &args.avoid_trap_links,
        init,
        extra_limit_scopes: args.unpacked.extra_limit_scopes,
    })
    .await?;
    Box::pin(finish_started(FinishStartedArgs {
        started,
        detached: args.detached,
        recording: args.recording,
        partition: PartitionTarget {
            router: args.unpacked.router,
            initial_held_domains: args.unpacked.initial_held_domains,
            start_resume_attach: args.unpacked.start_resume_attach,
        },
        context: args.context,
        runtime: args.runtime,
        own_sinks: args.own_sinks,
        budget: args.budget,
        egress: args.egress,
        declarations: args.declarations,
        new_answers,
        existing_seeds: args.existing_seeds,
    }))
    .await
}

struct OpenCrawlRunArgs<'a> {
    context: &'a CallContext,
    run_id: Option<RunId>,
    tags: goodfetch_protocol::run::Tags,
    inputs: BTreeMap<StartInput, serde_json::Value>,
    detached: bool,
    timeout: Option<Duration>,
    settings: &'a RunSettings,
    avoid_trap_links: &'a labels::TrapLinksAvoidance,
    init: Initialize,
    extra_limit_scopes: Vec<goodfetch_protocol::run::LimitScope>,
}

async fn open_crawl_run(args: OpenCrawlRunArgs<'_>) -> Result<Started, CallError> {
    let OpenCrawlRunArgs {
        context,
        run_id,
        tags,
        inputs,
        detached,
        timeout,
        settings,
        avoid_trap_links,
        init,
        extra_limit_scopes,
    } = args;
    let weakened = weakened_settings(settings.resolved(), avoid_trap_links);
    context
        .runs()
        .start_with_scopes(
            Start {
                run_id,
                tags,
                kind: RunKind::Crawl,
                needs: Product::Foxhound,
                inputs,
                ended_by: DRIVING.ended_by,
                initialize: Some(init),
                policy_version: settings.resolved().policy_version().map(str::to_owned),
                weakened,
                binding: None,
                clean_up_digest: None,
                checkpoint_interval: checkpoint_interval(settings.resolved()),
                timeout,
                settings: Some(settings.clone()),
                detached,
            },
            extra_limit_scopes,
        )
        .await
        .map_err(start_error)
}

struct FinishStartedArgs {
    started: Started,
    detached: bool,
    recording: goodfetch_engine::run::PreparedRecording,
    partition: PartitionTarget,
    context: CallContext,
    runtime: CrawlRuntime,
    own_sinks: BTreeSet<String>,
    budget: StartBudget,
    egress: Policy,
    declarations: StartDeclarations,
    new_answers: Arc<OnceLock<Vec<Enqueued>>>,
    existing_seeds: Option<Vec<Enqueued>>,
}

async fn finish_started(args: FinishStartedArgs) -> Result<CrawlStarted, CallError> {
    let FinishStartedArgs {
        started,
        detached,
        recording,
        partition,
        context,
        runtime,
        own_sinks,
        budget,
        egress,
        declarations,
        new_answers,
        existing_seeds,
    } = args;
    match started {
        Started::New(run) => {
            recording.attach(&context, run.identity.id(), true, Some(run.state.clone()));
            let CrawlRuntime {
                crawls,
                tiers,
                sinks,
                feed_row_source,
                ..
            } = runtime;
            Box::pin(start_new(StartNewArgs {
                run,
                context: &context,
                limits: budget.limits,
                settings: budget.settings,
                new_answers,
                sinks,
                own_sinks,
                crawls,
                egress,
                serving: declarations.serving,
                opening: declarations.opening,
                partition,
                tiers,
                labels: declarations.labels,
                crawl: declarations.crawl,
                hooks: declarations.hooks,
                feed_row_source,
            }))
            .await
        }
        // An interrupted Run resumes under the declarations this start
        // checked (ADR 0102), its driver recording them.
        Started::Interrupted(run_id) => {
            let (kept, hooks) = declarations.into_kept();
            resume_from_start(ResumeFromStartArgs {
                target: ResumeTarget {
                    context: &context,
                    run_id,
                    checkpoint: None,
                    recorded: None,
                    detached,
                },
                recording,
                budget,
                own_sinks,
                runtime: &runtime,
                kept,
                hooks,
                seeds: existing_seeds.unwrap_or_default(),
                start_resume_attach: partition.start_resume_attach,
            })
            .await
        }
        Started::Ended(ended) => {
            let (kept, hooks) = declarations.into_kept();
            runtime
                .redeclared
                .keep(
                    &ended.run_id,
                    kept.into_tuple(),
                    hooks,
                    own_sinks,
                    &runtime.crawls,
                )
                .await;
            budget.limits.give(&ended, &context).await?;
            Ok(CrawlStarted {
                started: ended,
                seeds: existing_seeds.unwrap_or_default(),
                partitions: Vec::new(),
            })
        }
    }
}

struct StartNewArgs<'a> {
    run: goodfetch_engine::runs::RunParts,
    context: &'a CallContext,
    limits: StartLimits,
    settings: RunSettings,
    new_answers: Arc<OnceLock<Vec<Enqueued>>>,
    sinks: Sinks,
    own_sinks: BTreeSet<String>,
    crawls: Crawls,
    egress: Policy,
    serving: Invariants,
    opening: Datasets,
    partition: PartitionTarget,
    tiers: FetchTiers,
    labels: labels::Declared,
    crawl: Option<CodeFreeCrawl>,
    hooks: Vec<CrawlHookDeclaration>,
    feed_row_source: crate::feed_staging::FeedRowSource,
}

/// Starts delivery for a newly created crawl Run after applying its Limits.
async fn start_new(args: StartNewArgs<'_>) -> Result<CrawlStarted, CallError> {
    let StartNewArgs {
        run,
        context,
        limits,
        settings,
        new_answers,
        sinks,
        own_sinks,
        crawls,
        egress,
        serving,
        opening,
        partition:
            PartitionTarget {
                router: partition_router,
                initial_held_domains,
                start_resume_attach: _,
            },
        tiers,
        labels,
        crawl,
        hooks,
        feed_row_source,
    } = args;
    if let Some(router) = partition_router {
        crawls.register_router(run.identity.id().clone(), router);
    }
    // A Sink below the Run's `crawl.min_sink_guarantee` refuses it
    // before it does any work (ADR 0026).
    let declared_datasets: BTreeSet<String> = opening
        .declarations()
        .iter()
        .map(|declaration| declaration.name.clone())
        .collect();
    let run = CrawlRun::started(
        &run,
        context,
        (sinks, settings.resolved()),
        Some(&declared_datasets),
        &own_sinks,
    )
    .await?;
    notify_personal_data(&run, &opening, settings.resolved(), context).await;
    record_label_trap_links_off(&run, &labels, settings.resolved(), context).await;
    let started = RunStarted {
        run_id: run.identity().id().clone(),
        started_as: StartedAs::New,
        lifecycle: Lifecycle::Running,
        needs: Product::Foxhound,
    };
    // Its Limits hold it before its driver sends a request; a
    // crawl they cannot hold ends `failed` rather than run unheld.
    if let Err(error) = limits.give(&started, context).await {
        run.end(delivery::failed(run.identity(), &error)).await;
        return Err(error);
    }
    let seeds = new_answers.get().cloned().unwrap_or_default();
    mark_initial_idle(&run, &settings, &seeds);
    let code_free = CodeFree::of(crawl, &crawls, &tiers, run.identity());
    // Each stage's chain is built once, as the Run opens (ADR 0104, ADR 0140).
    let hooks = Arc::new(hooks::Hooks::of(
        hooks,
        settings.resolved(),
        labels.hook_timeouts(),
        run.identity().metrics().counted_work(),
    ));
    // Compile the Run's untouched-page and served-call selectors once, as the
    // Run opens, before any page or replay begins (ADRs 0138 and 0140).
    let untouched = delivery::Untouched::of(&run, &labels, code_free.as_ref());
    let yield_policy = crate::yield_check::YieldPolicy::from_resolved(Some(settings.resolved()));
    let arrivals = crawls
        .open_with_held(&run, egress, serving, opening, initial_held_domains)
        .await;
    run.identity().spawn(delivery::drive(
        delivery::Launch {
            run: Arc::clone(&run),
            context: context.clone(),
            settings,
            crawls,
            tiers,
            feed_row_source,
        },
        delivery::OpenedCrawl {
            arrivals,
            labels,
            choices: TierChoices::default(),
            code_free,
            hooks,
            untouched,
            yield_policy,
        },
    ));
    Ok(CrawlStarted {
        started,
        seeds,
        partitions: Vec::new(),
    })
}

/// Marks a newly started keep-alive crawl `idle: true` before its delivery task
/// runs when every initial seed was refused, so an immediate `run.progress()`
/// read sees `idle: true`.
fn mark_initial_idle(run: &CrawlRun, settings: &RunSettings, seeds: &[Enqueued]) {
    if (settings.resolved().get::<bool>(&CRAWL_KEEP_ALIVE)
        || settings.resolved().get::<bool>(&CRAWL_CONTINUOUS))
        && seeds
            .iter()
            .all(|answer| !matches!(answer, Enqueued::Added { .. }))
    {
        crate::progress::show_idle(run, true, None);
    }
}

struct InitializeArgs {
    invariants: Invariants,
    declared: BTreeMap<String, LabelDeclaration>,
    datasets: Datasets,
    recording: Option<CodeFreeCrawl>,
    hooks: Vec<CrawlHookDeclaration>,
    keys: Option<Keys>,
    seeding: Policy,
    admitted: Vec<CheckedSeed>,
    scope_seeds: Vec<Seed>,
    membership_writer: Option<MembershipWriter>,
    kept_answers: Arc<OnceLock<Vec<Enqueued>>>,
    batch_start: Option<batch::BatchStartInit>,
}

/// A new crawl's first rows: its `invariants`, declared Labels, Datasets,
/// code-free extraction or declaration and Hooks in code, then its
/// `admitted` seeds, keyed with `keys` when its gates key work items and
/// under the `seeding` egress policy.
fn initialize(args: InitializeArgs) -> Initialize {
    let InitializeArgs {
        invariants,
        declared,
        datasets,
        recording,
        hooks,
        keys,
        seeding,
        admitted,
        scope_seeds,
        membership_writer,
        kept_answers,
        batch_start,
    } = args;
    Box::new(move |connection| {
        invariants.record(connection)?;
        labels::record(connection, &declared)?;
        datasets.record(connection)?;
        code_free::record(connection, recording.as_ref())?;
        hooks::record(connection, &hooks)?;
        if let Some(writer) = membership_writer {
            writer(connection)?;
        }
        let mut positions = match keys {
            Some(keys) => work_items::Positions::keying(connection, keys)?,
            None => work_items::Positions::of(connection)?,
        };
        if let Some(batch_init) = batch_start {
            batch_ledger::init_meta(connection, &batch_init.meta)?;
            let admitted_batch = batch_ledger::admit_inputs(
                connection,
                &mut positions,
                &invariants,
                &seeding,
                &batch_init.work,
                &batch_init.inputs,
                &batch_init.default_label,
            )?;
            let run_epoch = run_row::epoch(connection)?;
            goodfetch_frontier::seeds::answered(connection, &[])?;
            let _ = kept_answers.set(Vec::new());
            let _ = batch_init.result.set(batch::BatchStartResult {
                run_epoch,
                admitted: admitted_batch,
            });
            return Ok(());
        }
        let answers = run_state::admission::admit_seeds(
            connection,
            &mut positions,
            &seeding,
            &invariants,
            &admitted,
        )?;
        for seed in &scope_seeds {
            let url = match seed {
                Seed::Request(request) => request.url.as_str(),
                Seed::Sitemap(sitemap) => sitemap.sitemap.as_str(),
                Seed::Syndication(syndication) => syndication.syndication.as_str(),
            };
            invariants
                .frontier()
                .widen_initial_seed(connection, &seeding, url)?;
        }
        goodfetch_frontier::seeds::answered(connection, &answers)?;
        let _ = kept_answers.set(answers);
        Ok(())
    })
}
