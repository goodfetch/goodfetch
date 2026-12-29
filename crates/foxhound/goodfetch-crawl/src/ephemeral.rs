//! The ephemeral Run that serves a single handler or Hook call on a saved
//! document or a Response recording (ADR 0105). Its synthetic Lease keeps
//! staging, replay and cleanup scoped to that call even on cancellation.
//!
//! Size: both operations use the same synthetic work item from initial
//! validation through the last staged request and Run cleanup.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::SystemTime;

use bytes::Bytes;
use data_encoding::BASE64;
use goodfetch_dataset::Datasets;
use goodfetch_engine::lease::{LeaseCheck, LeaseEnded, PermitWait};
use goodfetch_engine::response_recording::{Replayed, recording_invalid_error};
use goodfetch_engine::run::{run_opening_layers, start_error};
use goodfetch_engine::runs::{EndedBy, Ending, RunParts, RunSendWindow, Start, Started};
use goodfetch_engine::settings::{Opening, RunSettings};
use goodfetch_engine::settings_error::settings_error;
use goodfetch_engine::{CallContext, CallError, EngineContext};
use goodfetch_fetch_tier::{
    AttemptBytes, BrowserChain, BrowserStop, Choosing, ContentTypes, FetchAdmission, FetchTiers,
    HandOver, LabelSettings, ReservedSend, RunTier, TierChoice, UntouchedDemand, UntouchedReaders,
};
use goodfetch_frontier::payload::Payload;
use goodfetch_frontier::{Scope, Url};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::effect::EffectAttempt;
use goodfetch_protocol::foxhound::crawl::{ATTEMPT_ENDED, CRAWL_CONTENT_TYPES, Seed};
use goodfetch_protocol::foxhound::fetch::{
    FETCH_ENCODING, FETCH_STRICT_HTTP, FETCH_TIER, FetchTier,
};
use goodfetch_protocol::foxhound::frontier::{
    Enqueued, EnqueuedLink, PAYLOAD_INVALID, PayloadInvalidDetails,
};
use goodfetch_protocol::foxhound::run_handler::{
    AttemptEndError, PriorEffectAnswer, SavedResponse, StagedEnqueue, StagedSeed,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::point_in_time::to_rfc3339;
use goodfetch_protocol::run::{CrawlRequestRef, RecordingMode, RunId, RunKind, Tags};
use goodfetch_protocol::settings::{
    RunOrigin, SETTING_INVALID, SettingInvalidDetails, SettingsLayer,
};
use goodfetch_sink::Sinks;
use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::crawl_run::CrawlRun;
use crate::delivery;
use crate::invariants::Invariants;
use crate::labels;
use crate::policy::crawl_domain_policy;
use crate::run_state::admission::{self, Enqueue, Link};
use crate::run_state::{Ask, LendPhase, Message, Question};
use crate::serving::{Crawls, Opened};
use crate::staging::Staging;
use crate::sync::{Ordering, StaticAtomicU64};

pub(crate) fn attempt_end_error(error: &CallError) -> AttemptEndError {
    AttemptEndError {
        code: error.code().to_owned(),
        message: error.message().to_owned(),
        retryable: error.retryable(),
        details: error.details().cloned().unwrap_or_default(),
    }
}

impl From<delivery::AttemptFailure> for AttemptEndError {
    fn from(failure: delivery::AttemptFailure) -> Self {
        Self {
            code: failure.code,
            message: failure.message,
            retryable: failure.retryable,
            details: failure.details,
        }
    }
}

/// Each operation has its own sequence for calls without a Client correlation ID.
pub(crate) struct RequestIds {
    prefix: &'static str,
    next: StaticAtomicU64,
}

impl RequestIds {
    pub(crate) const fn new(prefix: &'static str) -> Self {
        Self {
            prefix,
            next: StaticAtomicU64::new(1),
        }
    }

    pub(crate) fn resolve(&self, request_id: Option<&str>) -> Result<String, CallError> {
        match request_id {
            Some("") => Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                "`request_id` must not be empty",
            )),
            Some(id) => Ok(id.to_owned()),
            None => Ok(format!(
                "{}-{}",
                self.prefix,
                self.next.fetch_add(1, Ordering::Relaxed)
            )),
        }
    }
}

pub(crate) const SYNTHETIC_LEASE_EPOCH: u64 = 1;

/// Resolves the fetch tier for a single-attempt test call (`crawl.run_handler`
/// or `crawl.run_hook`, ADR 0105): defaults to `http` or the Label's forced
/// `fetch.tier`, refusing a mismatched `requested` tier with `setting_invalid`
/// naming `fetch.tier`.
fn resolve_tier(
    label_settings: &LabelSettings,
    label: &str,
    run_tier: RunTier,
    requested: Option<&FetchTier>,
) -> Result<(FetchTier, TierChoice), CallError> {
    match label_settings.choose(label, run_tier) {
        Choosing::Forced(forced_choice) => {
            if let Some(requested) = requested
                && requested != &forced_choice.tier
            {
                if forced_choice
                    .forced
                    .as_ref()
                    .is_some_and(|forced| forced.strict_http)
                {
                    return Err(CallError::new(
                        &SETTING_INVALID,
                        format!(
                            "`fetch.strict_http` prohibits browser work, so `tier: {}` cannot be used.",
                            requested.as_str()
                        ),
                        &SettingInvalidDetails {
                            key: FETCH_STRICT_HTTP.name.to_owned(),
                            layer: Some(SettingsLayer::Run),
                            reason: format!(
                                "tier `{}` conflicts with `fetch.strict_http: true`",
                                requested.as_str()
                            ),
                            limit: None,
                            fix: Some(
                                "Omit `tier`, pass `tier: http`, or disable `fetch.strict_http`."
                                    .to_owned(),
                            ),
                        },
                    ));
                }
                return Err(CallError::new(
                    &SETTING_INVALID,
                    format!(
                        "Label `{label}` forces `fetch.tier` to `{}`, so `tier: {}` cannot be used.",
                        forced_choice.tier.as_str(),
                        requested.as_str()
                    ),
                    &SettingInvalidDetails {
                        key: FETCH_TIER.name.to_owned(),
                        layer: Some(SettingsLayer::Run),
                        reason: format!(
                            "tier `{}` conflicts with forced `fetch.tier` `{}`",
                            requested.as_str(),
                            forced_choice.tier.as_str()
                        ),
                        limit: None,
                        fix: Some(format!(
                            "Omit `tier` or pass `tier: {}` to match the Label's forced `fetch.tier`.",
                            forced_choice.tier.as_str()
                        )),
                    },
                ));
            }
            Ok((forced_choice.tier.clone(), forced_choice))
        }
        Choosing::Engine => {
            let tier = requested.cloned().unwrap_or(FetchTier::Http);
            let choice = TierChoice {
                tier: tier.clone(),
                forced: None,
            };
            Ok((tier, choice))
        }
    }
}

pub(crate) struct EphemeralSetup {
    pub(crate) parsed_url: Url,
    pub(crate) settings: RunSettings,
    pub(crate) label_settings: LabelSettings,
    pub(crate) datasets: Datasets,
    pub(crate) invariants: Invariants,
    pub(crate) effective_tier: FetchTier,
    pub(crate) choice: TierChoice,
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared validation and setup for crawl.run_handler and crawl.run_hook"
)]
pub(crate) async fn prepare_ephemeral_setup(
    context: &CallContext,
    url: &str,
    labels: &BTreeMap<String, goodfetch_protocol::foxhound::crawl::LabelDeclaration>,
    datasets_map: &BTreeMap<String, goodfetch_protocol::foxhound::dataset::DatasetDeclaration>,
    label: &str,
    label_decl: &goodfetch_protocol::foxhound::crawl::LabelDeclaration,
    payload: Option<&Value>,
    requested_tier: Option<&FetchTier>,
    raw_settings: &Map<String, Value>,
) -> Result<EphemeralSetup, CallError> {
    let parsed_url = Url::parse(url).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("`url` `{url}` is not a valid absolute URL: {error}"),
        )
    })?;
    if label_decl.payload.is_none() && payload.is_some() {
        return Err(CallError::new(
            &PAYLOAD_INVALID,
            format!("The Label `{label}` declares no Payload, so passing a payload is invalid."),
            &PayloadInvalidDetails {
                label: label.to_owned(),
                issues: Vec::new(),
                limit: None,
                size: None,
                max_size: None,
            },
        ));
    }

    let (connection_settings, run_settings) = run_opening_layers(raw_settings, context)?;
    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Foxhound),
            project: None,
            recipe: None,
            connection_settings,
            connection_acting_for_model: context.connection_acts_for_model(),
            settings: run_settings,
            origin: Some(RunOrigin::Settings),
            registered: context.registered_settings().clone(),
            acting_for_model: context.acts_for_model(),
            exposed: context.exposed(),
        })
        .await
        .map_err(|error| settings_error(&error, context))?;

    let work = context.runs().counted_work();
    let feed_staging = crate::feed_staging::FeedStagingConfig::of(labels, settings.resolved())?;
    let label_settings = LabelSettings::of(labels)?;
    let label_pools = goodfetch_session_pool::LabelPools::of(labels)?;
    let _ =
        labels::check_label_session_settings(&settings, &label_settings, &label_pools, context)?;
    if settings.resolved().is_strict_http() {
        crate::servable::check(settings.resolved(), &label_settings)?;
        crate::servable::check_strict_http_label_sources(settings.resolved(), &label_pools)?;
    }
    FetchTiers::check(settings.resolved(), &label_settings, context)?;
    let dataset_list: Vec<_> = datasets_map.values().cloned().collect();
    let datasets = Datasets::declare(&dataset_list)?;
    feed_staging.validate_datasets(&datasets)?;
    let fragments = labels::Fragments::of(settings.resolved(), &label_settings);
    let avoid_trap_links = labels::TrapLinksAvoidance::of(settings.resolved(), &label_settings);
    let invariants =
        Invariants::of_settings(settings.resolved(), labels, fragments, avoid_trap_links)?;

    let checked_payload = payload.map(|value| Payload::of(value.clone(), &work));
    invariants
        .payloads()
        .check(label, checked_payload.as_ref(), &work)?;

    let run_tier = FetchTiers::run_tier(settings.resolved());
    let (effective_tier, choice) = resolve_tier(&label_settings, label, run_tier, requested_tier)?;

    Ok(EphemeralSetup {
        parsed_url,
        settings,
        label_settings,
        datasets,
        invariants,
        effective_tier,
        choice,
    })
}

pub(crate) struct StartedEphemeral {
    pub(crate) run_id: RunId,
    pub(crate) send_window: RunSendWindow,
    pub(crate) run: Arc<CrawlRun>,
    pub(crate) run_guard: EphemeralRunGuard,
    pub(crate) opened: Opened,
}

struct EphemeralInitializerArgs {
    labels: BTreeMap<String, goodfetch_protocol::foxhound::crawl::LabelDeclaration>,
    datasets: Datasets,
    invariants: Invariants,
    request_id: String,
    url: String,
    parsed_url: Url,
    label: String,
    attempt_num: u32,
    depth: u32,
    effects: BTreeMap<String, PriorEffectAnswer>,
    now: SystemTime,
}

fn build_ephemeral_initializer(
    args: EphemeralInitializerArgs,
    sealed_labels: BTreeMap<String, goodfetch_engine::run_key::Sealed>,
) -> goodfetch_engine::runs::Initialize {
    let EphemeralInitializerArgs {
        labels,
        datasets,
        invariants,
        request_id,
        url,
        parsed_url,
        label,
        attempt_num,
        depth,
        effects,
        now,
    } = args;
    Box::new(move |connection| {
        invariants.record(connection)?;
        Scope::widen(connection, &parsed_url)?;
        labels::record_with_sealed(connection, &labels, &sealed_labels)?;
        datasets.record(connection)?;
        seed_synthetic_work_item(
            connection,
            &request_id,
            &url,
            &label,
            depth,
            attempt_num,
            SYNTHETIC_LEASE_EPOCH,
        )?;
        if !effects.is_empty() {
            seed_prior_effects(connection, &request_id, &url, &label, &effects, now)?;
        }
        Ok(())
    })
}

pub(crate) struct EphemeralRunArgs<'a> {
    pub(crate) context: &'a CallContext,
    pub(crate) crawls: &'a Crawls,
    pub(crate) settings: &'a RunSettings,
    pub(crate) labels: &'a BTreeMap<String, goodfetch_protocol::foxhound::crawl::LabelDeclaration>,
    pub(crate) datasets: &'a Datasets,
    pub(crate) invariants: &'a Invariants,
    pub(crate) request_id: &'a str,
    pub(crate) url: &'a str,
    pub(crate) parsed_url: &'a Url,
    pub(crate) label: &'a str,
    pub(crate) attempt_num: u32,
    pub(crate) depth: u32,
    pub(crate) effects: &'a BTreeMap<String, PriorEffectAnswer>,
    pub(crate) attached_replay: Replayed,
    pub(crate) operation: &'a str,
}

fn ephemeral_start_initializers(
    init_args: EphemeralInitializerArgs,
) -> (
    Option<goodfetch_engine::runs::Initialize>,
    Option<goodfetch_engine::runs::InitializeSealed>,
) {
    if labels::has_sensitive(&init_args.labels) {
        (
            None,
            Some(
                Box::new(move |sealer: &goodfetch_engine::runs::InitialSeal<'_>| {
                    let ciphertexts = labels::seal_map_initial(sealer, &init_args.labels)?;
                    Ok(build_ephemeral_initializer(init_args, ciphertexts))
                }) as goodfetch_engine::runs::InitializeSealed,
            ),
        )
    } else {
        (
            Some(build_ephemeral_initializer(init_args, BTreeMap::new())),
            None,
        )
    }
}

pub(crate) async fn start_ephemeral_run(
    args: EphemeralRunArgs<'_>,
) -> Result<StartedEphemeral, CallError> {
    let request_ref = CrawlRequestRef {
        id: args.request_id.to_owned(),
        url: args.url.to_owned(),
        label: args.label.to_owned(),
    };
    let egress = crawl_domain_policy(args.settings.resolved(), true)?;
    let (initialize, initialize_sealed) = ephemeral_start_initializers(EphemeralInitializerArgs {
        labels: args.labels.clone(),
        datasets: args.datasets.clone(),
        invariants: args.invariants.clone(),
        request_id: args.request_id.to_owned(),
        url: args.url.to_owned(),
        parsed_url: args.parsed_url.clone(),
        label: args.label.to_owned(),
        attempt_num: args.attempt_num,
        depth: args.depth,
        effects: args.effects.clone(),
        now: args.context.engine().clock().wall(),
    });

    let started = args
        .context
        .runs()
        .start(Start {
            run_id: None,
            tags: Tags::default(),
            kind: RunKind::Crawl,
            needs: Product::Foxhound,
            inputs: BTreeMap::new(),
            ended_by: EndedBy::Driver,
            initialize,
            initialize_sealed,
            policy_version: args.settings.resolved().policy_version().map(str::to_owned),
            weakened: Vec::new(),
            binding: None,
            clean_up_digest: None,
            checkpoint_interval: None,
            timeout: None,
            settings: Some(args.settings.clone()),
            detached: false,
        })
        .await
        .map_err(start_error)?;

    let parts: RunParts = match started {
        Started::New(parts) => parts,
        Started::Interrupted(_) | Started::Ended(_) => {
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!("{} unexpectedly opened a non-new Run", args.operation),
            ));
        }
    };
    let run_id = parts.identity.id().clone();
    let send_window = parts.send_window.clone();
    args.context
        .engine()
        .recordings()
        .attach(run_id.clone(), args.attached_replay);

    let run = CrawlRun::of(
        &parts,
        args.context,
        (Sinks::new(), args.settings.resolved()),
        None,
        &BTreeSet::new(),
    );
    let mut run_guard = EphemeralRunGuard::new(
        run_id.clone(),
        args.crawls.clone(),
        args.context.engine().clone(),
        send_window.clone(),
        Arc::clone(&run),
    );
    let opened = args
        .crawls
        .open(&run, egress, args.invariants.clone(), args.datasets.clone())
        .await;
    run_guard.mark_crawls_opened();
    opened.staging.open_with_url(
        request_ref,
        Some(goodfetch_frontier::ParsedUrl::from_url(
            args.parsed_url.clone(),
        )),
        SYNTHETIC_LEASE_EPOCH,
    );

    Ok(StartedEphemeral {
        run_id,
        send_window,
        run,
        run_guard,
        opened,
    })
}

pub(crate) struct EphemeralHandOver {
    /// Only the isolated handler or Hook holds its lease alive.
    pub(crate) scope: Arc<()>,
    pub(crate) http_tier: goodfetch_fetch_tier::HttpTier,
    pub(crate) hand_over: Arc<HandOver>,
    pub(crate) handle_statuses: BTreeSet<u16>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared HTTP tier and HandOver builder for crawl.run_handler and crawl.run_hook"
)]
pub(crate) async fn build_ephemeral_hand_over(
    run: &Arc<CrawlRun>,
    context: &CallContext,
    tiers: &FetchTiers,
    opened: &Opened,
    settings: &RunSettings,
    label_settings: &LabelSettings,
    label: &str,
    request_id: &str,
    parsed_url: &Url,
    operation: &str,
) -> Result<EphemeralHandOver, CallError> {
    let run_id = run.identity().id().clone();
    let http_tier = run
        .build_http_tier(tiers, context, settings.resolved(), None)
        .await
        .map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("{operation} failed to build HTTP tier: {error:?}"),
            )
        })?;
    let of_run = delivery::run_hand_over(
        run,
        settings.resolved(),
        Some(&http_tier),
        &opened.egress,
        Arc::new(opened.asking.clone()),
    )
    .await;
    let run_encoding = settings.resolved().get::<Option<&str>>(&FETCH_ENCODING);
    let run_content_types =
        ContentTypes::of(settings.resolved().value(&CRAWL_CONTENT_TYPES)).unwrap_or_default();
    let handle_statuses = label_settings.handle_statuses(label, &of_run.following.handled);
    let second_copies = run
        .admission(settings.resolved())
        .await
        .map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("{operation} failed to build admission: {error}"),
            )
        })?
        .ok_or_else(|| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("{operation}: Run closed before admission opened"),
            )
        })?
        .second_copies();
    let scope = Arc::new(());
    let lease_check = Arc::new(StaticLeaseCheck {
        scope: Arc::downgrade(&scope),
        request_id: request_id.to_owned(),
        lease_epoch: SYNTHETIC_LEASE_EPOCH,
        run_id,
    });
    let work = run.identity().metrics().counted_work();
    let hand_over = Arc::new(HandOver {
        of_run: Arc::clone(&of_run),
        crawl_request: request_id.to_owned(),
        lease_epoch: SYNTHETIC_LEASE_EPOCH,
        domain_key: parsed_url.host_str().unwrap_or_default().to_owned(),
        second_copies,
        lease: lease_check,
        fetch_admission: FetchAdmission::default(),
        reserved_send: ReservedSend::default(),
        page_check: label_settings.page_check(label).cloned(),
        extractor: label_settings.extractor(label),
        encoding: label_settings.encoding(label, run_encoding),
        content_types: label_settings.content_types(label, &run_content_types),
        handle_statuses: handle_statuses.clone(),
        untouched: Arc::new(UntouchedReaders::of(UntouchedDemand::default(), work)),
        capture: None,
        kept_config: None,
        kept_responses: None,
        site_files: None,
        conditional_revisit: None,
        label_settings: label_settings.session_values(label),
        secret_headers: BTreeMap::new(),
        browser_stop: BrowserStop::default(),
        browser_chain: BrowserChain::default(),
        attempt_bytes: AttemptBytes::default(),
        navigation_cancelled: None,
        warc: None,
    });
    Ok(EphemeralHandOver {
        scope,
        http_tier,
        hand_over,
        handle_statuses,
    })
}

/// Cancel-safe cleanup guard for an ephemeral Run. On normal exit
/// [`Self::close`] awaits cleanup inline; if dropped on `$/cancel` or
/// disconnect, [`Drop`] detaches the recording synchronously and spawns
/// crawl/Run/effect cleanup on the engine's tracked `TaskOwner` so nothing
/// leaks.
pub(crate) struct EphemeralRunGuard {
    run_id: RunId,
    crawls: Crawls,
    engine: EngineContext,
    send_window: RunSendWindow,
    run: Option<Arc<CrawlRun>>,
    crawls_opened: bool,
    disarmed: bool,
}

impl EphemeralRunGuard {
    fn new(
        run_id: RunId,
        crawls: Crawls,
        engine: EngineContext,
        send_window: RunSendWindow,
        run: Arc<CrawlRun>,
    ) -> Self {
        Self {
            run_id,
            crawls,
            engine,
            send_window,
            run: Some(run),
            crawls_opened: false,
            disarmed: false,
        }
    }

    fn mark_crawls_opened(&mut self) {
        self.crawls_opened = true;
    }

    pub(crate) async fn close(mut self) {
        self.disarmed = true;
        if self.crawls_opened {
            self.crawls.close(&self.run_id).await;
        }
        let _ = self.engine.recordings().take_report_of(&self.run_id);
        self.send_window.clear_recorded_effects().await;
        if let Some(run) = self.run.take() {
            run.end(Ending::Finished(Vec::new())).await;
        }
    }
}

impl Drop for EphemeralRunGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        let _ = self.engine.recordings().take_report_of(&self.run_id);
        let run_id = self.run_id.clone();
        let crawls = self.crawls.clone();
        let crawls_opened = self.crawls_opened;
        let send_window = self.send_window.clone();
        let run = self.run.take();
        self.engine.task_starter().spawn(async move {
            if crawls_opened {
                crawls.close(&run_id).await;
            }
            send_window.clear_recorded_effects().await;
            if let Some(run) = run {
                run.end(Ending::Finished(Vec::new())).await;
            }
        });
    }
}

/// Cancel-safe and error-safe guard for the opened served or browser page of
/// a single handler or Hook call.
pub(crate) struct PageGuard {
    pub(crate) tiers: FetchTiers,
    pub(crate) staging: Staging,
    pub(crate) request_id: String,
    pub(crate) lease_epoch: u64,
    pub(crate) run_id: RunId,
    pub(crate) session_id: SessionId,
    pub(crate) page_id: PageId,
    pub(crate) is_browser: bool,
    pub(crate) context: CallContext,
    pub(crate) disarmed: bool,
}

impl PageGuard {
    pub(crate) async fn close(mut self) {
        self.disarmed = true;
        self.staging
            .clear_active_page(&self.request_id, self.lease_epoch);
        if self.is_browser {
            let _ = self
                .tiers
                .retire_browser(&self.run_id, &self.session_id, &self.context)
                .await;
        } else {
            let _ = self.tiers.close(&self.page_id);
        }
    }
}

impl Drop for PageGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        self.staging
            .clear_active_page(&self.request_id, self.lease_epoch);
        if self.is_browser {
            let tiers = self.tiers.clone();
            let run_id = self.run_id.clone();
            let session_id = self.session_id.clone();
            let context = self.context.clone();
            self.context.engine().task_starter().spawn(async move {
                let _ = tiers.retire_browser(&run_id, &session_id, &context).await;
            });
        } else {
            let _ = self.tiers.close(&self.page_id);
        }
    }
}

/// Polls `future` to completion while draining `opened.asked` through
/// [`handle_ask`] so `ctx.run.addSeed`/`addSeeds` and `Ask::Hop` during replay
/// or browser navigation never deadlock.
pub(crate) async fn drive_with_asks<T>(
    run: &Arc<CrawlRun>,
    opened: &mut Opened,
    request_id: &str,
    session_id: &SessionId,
    future: impl std::future::Future<Output = T>,
    enqueued_log: &mut Vec<StagedEnqueue>,
    seeds_log: &mut Vec<StagedSeed>,
) -> T {
    let mut fut = std::pin::pin!(future);
    loop {
        tokio::select! {
            biased;
            output = &mut fut => return output,
            maybe_msg = opened.asked.next() => {
                let Some(msg) = maybe_msg else {
                    return fut.await;
                };
                handle_ask(run, opened, request_id, session_id, msg, enqueued_log, seeds_log).await;
            }
        }
    }
}

/// Convenience wrapper around [`drive_with_asks`] for callers that discard the
/// staged enqueue and seed logs.
pub(crate) async fn drive_ignoring_asks<T>(
    run: &Arc<CrawlRun>,
    opened: &mut Opened,
    request_id: &str,
    session_id: &SessionId,
    future: impl std::future::Future<Output = T>,
) -> T {
    let mut enqueued_log = Vec::new();
    let mut seeds_log = Vec::new();
    drive_with_asks(
        run,
        opened,
        request_id,
        session_id,
        future,
        &mut enqueued_log,
        &mut seeds_log,
    )
    .await
}

#[expect(
    clippy::too_many_lines,
    reason = "single dispatch match handling every Crawl Ask variant during an ephemeral Run"
)]
pub(crate) async fn handle_ask(
    run: &Arc<CrawlRun>,
    opened: &Opened,
    request_id: &str,
    session_id: &SessionId,
    message: Message,
    enqueued_log: &mut Vec<StagedEnqueue>,
    seeds_log: &mut Vec<StagedSeed>,
) {
    let ask = match message {
        Message::Question(Question::Stored(ask)) => ask,
        Message::Question(Question::Lend { request, phase }) => {
            // ADR 0105 has a single attempt and no reusable pool or commit.
            // Only its active browser Page can authorize either handoff.
            if let Some(caller) = request.upgrade()
                && caller.attempt.work_item == request_id
                && caller.attempt.lease_epoch == SYNTHETIC_LEASE_EPOCH
                && caller.session.as_ref().is_none_or(|s| s == session_id)
                && caller.lease.check().is_ok()
                && opened
                    .staging
                    .active_page(request_id, SYNTHETIC_LEASE_EPOCH)
                    .is_some_and(|active| active.tier == FetchTier::Browser)
            {
                match phase {
                    LendPhase::Reserve(ready) => {
                        let _ = ready.send(());
                    }
                    LendPhase::Bound(answer) => {
                        let _ = answer.send(Ok(()));
                    }
                }
            }
            return;
        }
        Message::ReleaseLeadPermit { answer, .. } => {
            let _ = answer.send(());
            return;
        }
        Message::Question(Question::Escalated { .. })
        | Message::Permit(_)
        | Message::Partition(_) => return,
    };
    let state = run.state();
    let work = run.identity().metrics().counted_work().clone();
    let egress = Arc::clone(&opened.egress);
    let invariants = opened.invariants.clone();
    let staging = opened.staging.clone();

    match *ask {
        Ask::Enqueue { enqueue, answer } => {
            let label = enqueue.request.label.clone();
            let payload_val = enqueue.payload.as_ref().map(|p| p.value().clone());
            let method_str = enqueue.request.method.as_str().to_owned();
            let Enqueue {
                request,
                payload,
                document,
                from,
            } = enqueue;
            let res = state
                .write(move |conn| {
                    staging.admit(
                        conn,
                        &request.crawl_request_id,
                        request.lease_epoch,
                        |conn, positions| {
                            admission::enqueue(
                                conn,
                                positions,
                                admission::AdmissionContext {
                                    egress: &egress,
                                    invariants: &invariants,
                                    work: &work,
                                },
                                admission::EnqueueInput {
                                    params: &request,
                                    payload: payload.as_ref(),
                                    document: document.as_ref(),
                                    known_from: from.as_ref(),
                                },
                            )
                        },
                    )
                })
                .await
                .map_err(crate::run_state::StateError::from);
            if let Ok(Some(Ok(ref enqueued))) = res {
                enqueued_log.push(StagedEnqueue {
                    answer: enqueued_to_link(enqueued),
                    label: Some(label),
                    payload: payload_val,
                    method: Some(method_str),
                });
            }
            let _ = answer.send(Box::pin(std::future::ready(res)));
        }
        Ask::Links { links, answer } => {
            let label = links.request.label.clone();
            let per_payloads: Vec<Option<Value>> = links
                .links
                .iter()
                .map(|link| match link {
                    Link::Keyed { payload, .. } => payload.as_ref().map(|p| p.value().clone()),
                    Link::NoHref | Link::Trap { .. } | Link::Skipped { .. } => None,
                })
                .collect();
            let res = state
                .write(move |conn| {
                    let req_id = links.request.crawl_request_id.clone();
                    let epoch = links.request.lease_epoch;
                    staging.admit(conn, &req_id, epoch, |conn, positions| {
                        admission::links(conn, positions, &links)
                    })
                })
                .await
                .map_err(crate::run_state::StateError::from);
            let mapped = res.map(|opt| opt.map(|inner| inner.map(|admitted| admitted.links)));
            if let Ok(Some(Ok(ref linked))) = mapped {
                for (idx, link) in linked.links.iter().enumerate() {
                    let payload = per_payloads.get(idx).cloned().flatten();
                    enqueued_log.push(StagedEnqueue {
                        answer: link.clone(),
                        label: Some(label.clone()),
                        payload,
                        method: None,
                    });
                }
            }
            let _ = answer.send(Box::pin(std::future::ready(mapped)));
        }
        Ask::StagedSeed {
            seed,
            attempt,
            answer,
        } => {
            let (label, payload) = seed_meta(&seed);
            let res = state
                .write(move |conn| {
                    staging.admit(
                        conn,
                        &attempt.crawl_request_id,
                        attempt.lease_epoch,
                        |conn, positions| {
                            admission::seed(
                                conn,
                                positions,
                                admission::AdmissionContext {
                                    egress: &egress,
                                    invariants: &invariants,
                                    work: &work,
                                },
                                &seed,
                                Some(&attempt),
                            )
                        },
                    )
                })
                .await
                .map_err(crate::run_state::StateError::from)
                .map(Some);
            if let Ok(Some(Some(Ok(ref enqueued)))) = res {
                seeds_log.push(StagedSeed {
                    answer: enqueued.clone(),
                    label,
                    payload,
                });
            }
            let _ = answer.send(Box::pin(std::future::ready(res)));
        }
        Ask::StagedSeeds {
            seeds,
            attempt,
            answer,
        } => {
            let metas: Vec<(Option<String>, Option<Value>)> = seeds.iter().map(seed_meta).collect();
            let res = state
                .write(move |conn| {
                    staging.admit(
                        conn,
                        &attempt.crawl_request_id,
                        attempt.lease_epoch,
                        |conn, positions| {
                            admission::seeds(
                                conn,
                                positions,
                                admission::AdmissionContext {
                                    egress: &egress,
                                    invariants: &invariants,
                                    work: &work,
                                },
                                seeds,
                            )
                            .map(Some)
                        },
                    )
                })
                .await
                .map_err(crate::run_state::StateError::from)
                .map(Some);
            if let Ok(Some(Some(Ok(ref list)))) = res {
                for (enqueued, (label, payload)) in list.iter().zip(metas) {
                    seeds_log.push(StagedSeed {
                        answer: enqueued.clone(),
                        label,
                        payload,
                    });
                }
            }
            let _ = answer.send(Box::pin(std::future::ready(res)));
        }
        Ask::Seed { seed, answer } => {
            let (label, payload) = seed_meta(&seed);
            let req_id = request_id.to_owned();
            let res = state
                .write(move |conn| {
                    staging.admit(conn, &req_id, SYNTHETIC_LEASE_EPOCH, |conn, positions| {
                        admission::seed(
                            conn,
                            positions,
                            admission::AdmissionContext {
                                egress: &egress,
                                invariants: &invariants,
                                work: &work,
                            },
                            &seed,
                            None,
                        )
                    })
                })
                .await
                .map_err(crate::run_state::StateError::from);
            if let Ok(Some(Ok(ref enqueued))) = res {
                seeds_log.push(StagedSeed {
                    answer: enqueued.clone(),
                    label,
                    payload,
                });
            }
            let _ = answer.send(res);
        }
        Ask::Seeds { seeds, answer } => {
            let metas: Vec<(Option<String>, Option<Value>)> = seeds.iter().map(seed_meta).collect();
            let req_id = request_id.to_owned();
            let res = state
                .write(move |conn| {
                    staging.admit(conn, &req_id, SYNTHETIC_LEASE_EPOCH, |conn, positions| {
                        admission::seeds(
                            conn,
                            positions,
                            admission::AdmissionContext {
                                egress: &egress,
                                invariants: &invariants,
                                work: &work,
                            },
                            seeds,
                        )
                        .map(Some)
                    })
                })
                .await
                .map_err(crate::run_state::StateError::from);
            if let Ok(Some(Ok(ref list))) = res {
                for (enqueued, (label, payload)) in list.iter().zip(metas) {
                    seeds_log.push(StagedSeed {
                        answer: enqueued.clone(),
                        label,
                        payload,
                    });
                }
            }
            let _ = answer.send(res);
        }
        Ask::Readmit { answer, .. } => {
            let _ = answer.send(Ok(None));
        }
        Ask::BatchAppend { answer, .. } => {
            let _ = answer.send(Ok(None));
        }
        Ask::BatchRetry { answer, .. } => {
            let _ = answer.send(Ok(None));
        }
        Ask::Hop { answer, .. } => {
            let _ = answer.send(Box::pin(std::future::ready(Ok(
                goodfetch_frontier::Hop::Follow,
            ))));
        }
    }
}

fn enqueued_to_link(enqueued: &Enqueued) -> EnqueuedLink {
    match enqueued {
        Enqueued::Added { id, url } => EnqueuedLink::Added {
            id: id.clone(),
            url: url.clone(),
        },
        Enqueued::NotAdded { reason, url } => EnqueuedLink::NotAdded {
            reason: reason.clone(),
            url: url.clone(),
        },
    }
}

fn seed_meta(seed: &Seed) -> (Option<String>, Option<Value>) {
    match seed {
        Seed::Request(req) => (Some(req.label.clone()), req.payload.clone()),
        Seed::Sitemap(_) | Seed::Syndication(_) => (None, None),
    }
}

type DecodedSavedResponse = (u16, Vec<(String, String)>, Bytes);

pub(crate) fn decode_saved_response(
    saved: &SavedResponse,
) -> Result<DecodedSavedResponse, CallError> {
    let body = if let Some(b64) = &saved.body_base64 {
        let decoded = BASE64.decode(b64.as_bytes()).map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("`response.body_base64` is not valid Base64: {error}"),
            )
        })?;
        Bytes::from(decoded)
    } else if let Some(text) = &saved.body {
        Bytes::from(text.as_bytes().to_vec())
    } else {
        Bytes::new()
    };
    let mut headers: Vec<(String, String)> = saved
        .headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
        .collect();
    if let Some(ct) = &saved.content_type
        && !headers.iter().any(|(k, _)| k == "content-type")
    {
        headers.push(("content-type".to_owned(), ct.clone()));
    }
    Ok((saved.status, headers, body))
}

pub(crate) async fn open_handler_replay(
    recording: Option<&goodfetch_protocol::run::Recording>,
    recording_bytes: Option<&str>,
    settings: &goodfetch_engine::settings::Resolved,
    context: &CallContext,
) -> Result<Replayed, CallError> {
    if let Some(rec) = recording {
        if !matches!(
            rec.mode,
            RecordingMode::Replay | RecordingMode::StrictReplay
        ) {
            return Err(recording_invalid_error(
                &rec.path,
                "crawl.run_handler only replays Response recordings; use mode `replay` or `strict_replay`",
            ));
        }
        let prepared = goodfetch_engine::run::prepare_recording(
            Some(rec),
            recording_bytes,
            settings,
            None,
            context,
        )
        .await?;
        return Ok(prepared
            .into_replayed()
            .expect("invariant: replay and strict_replay prepare a Replayed archive"));
    }
    if recording_bytes.is_some() {
        return goodfetch_engine::run::open_replay_bytes_or_path(
            "",
            recording_bytes,
            settings,
            context,
        )
        .await;
    }
    Ok(context.engine().empty_replay())
}

fn seed_synthetic_work_item(
    connection: &Connection,
    id: &str,
    url: &str,
    label: &str,
    depth: u32,
    attempt: u32,
    lease_epoch: u64,
) -> rusqlite::Result<()> {
    let mut stmt = connection.prepare_cached(
        "INSERT INTO work_items \
         (id, position, url, method, label, depth, status, attempts, retried_from, lease_epoch, priority) \
         VALUES (?1, 1, ?2, 'GET', ?3, ?4, 'leased', ?5, 0, ?6, 0)",
    )?;
    stmt.execute((
        id,
        url,
        label,
        i64::from(depth),
        i64::from(attempt),
        i64::try_from(lease_epoch).unwrap_or(1),
    ))?;
    Ok(())
}

fn format_point_in_time(time: SystemTime) -> String {
    to_rfc3339(time).unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

fn seed_prior_effects(
    connection: &Connection,
    namespace: &str,
    url: &str,
    label: &str,
    effects: &BTreeMap<String, PriorEffectAnswer>,
    now: SystemTime,
) -> rusqlite::Result<()> {
    let now_str = format_point_in_time(now);
    for (key, answer) in effects {
        match answer {
            PriorEffectAnswer::Journal { output } => {
                let output_json =
                    serde_json::to_string(output).unwrap_or_else(|_| "null".to_owned());
                let mut stmt = connection.prepare_cached(
                    "INSERT INTO effect_journal \
                     (namespace, request_url, request_label, key, repeatable, state, output, performed_at) \
                     VALUES (?1, ?2, ?3, ?4, 0, 'done', ?5, ?6)",
                )?;
                stmt.execute((namespace, url, label, key, output_json, &now_str))?;
            }
            PriorEffectAnswer::Reconciled => {
                let mut stmt = connection.prepare_cached(
                    "INSERT INTO effect_journal \
                     (namespace, request_url, request_label, key, repeatable, state, reconciled_by, reconciled_at) \
                     VALUES (?1, ?2, ?3, ?4, 0, 'reconciled', 'test-engine', ?5)",
                )?;
                stmt.execute((namespace, url, label, key, &now_str))?;
            }
            PriorEffectAnswer::Uncertain { reason } => {
                let mut stmt = connection.prepare_cached(
                    "INSERT INTO effect_journal \
                     (namespace, request_url, request_label, key, repeatable, state, reason, since) \
                     VALUES (?1, ?2, ?3, ?4, 0, 'uncertain', ?5, ?6)",
                )?;
                stmt.execute((namespace, url, label, key, reason, &now_str))?;
            }
        }
    }
    Ok(())
}

#[derive(Debug)]
struct StaticLeaseCheck {
    scope: std::sync::Weak<()>,
    request_id: String,
    lease_epoch: u64,
    run_id: goodfetch_protocol::run::RunId,
}

impl LeaseCheck for StaticLeaseCheck {
    fn check(&self) -> Result<(), LeaseEnded> {
        self.scope.upgrade().map(|_| ()).ok_or(LeaseEnded::Released)
    }

    fn withheld(&self, _ended: LeaseEnded, _method: &str) -> CallError {
        CallError::new(
            &ATTEMPT_ENDED,
            format!(
                "Attempt {} of crawl request `{}` of `{}` already ended.",
                self.lease_epoch, self.request_id, self.run_id
            ),
            &serde_json::json!({
                "crawl_request_id": &self.request_id,
                "reason": "ended",
            }),
        )
    }

    fn permit_wait(&self, _url: &str) -> PermitWait {
        PermitWait::none()
    }

    fn admission_wait(&self, _kind: goodfetch_protocol::governor::WorkKind) -> PermitWait {
        PermitWait::none()
    }

    fn enclosing(&self) -> Option<goodfetch_engine::deadline::Enclosing> {
        None
    }

    fn effect_attempt(&self) -> Option<EffectAttempt> {
        Some(EffectAttempt {
            crawl_request_id: self.request_id.clone(),
            lease_epoch: self.lease_epoch,
        })
    }
}
