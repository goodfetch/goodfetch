//! Single-handler test execution (`crawl.run_handler`, ADR 0105): runs one
//! Label's handler as the crawl wired it on a saved document or Response
//! recording in a Run of its own, with one attempt, no Frontier, no Hooks, no
//! commit, and no fetch (so neither robots.txt nor Politeness applies, while
//! ADR 0093's status rules and Label tier rules do), and returns how the
//! attempt ended together with every Record, enqueue, seed, Key-value store
//! write, Effect and Usage it staged, kept even when it ended early.
//!
//! Size: one concern, executing a single `crawl.run_handler` test attempt
//! end-to-end (validation, ephemeral Run setup, document serving, handler/ask
//! driving, staged output collection, and cleanup) in one cohesive module.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use bytes::Bytes;
use data_encoding::BASE64;
use goodfetch_dataset::Datasets;
use goodfetch_engine::client::{ClientRequestError, Sent};
use goodfetch_engine::lease::{LeaseCheck, LeaseEnded, PermitWait};
use goodfetch_engine::response_recording::{Replayed, recording_invalid_error};
use goodfetch_engine::run::{run_layer, settings_error, start_error};
use goodfetch_engine::runs::{EndedBy, Ending, RunParts, RunSendWindow, Start, Started};
use goodfetch_engine::settings::{Opening, RunSettings};
use goodfetch_engine::staging::StagedWrite;
use goodfetch_engine::{CallContext, CallError, EngineContext, Handler};
use goodfetch_fetch_tier::{
    AttemptBytes, BrowserChain, BrowserStop, Choosing, ContentTypes, FetchAdmission, FetchTiers,
    HandOver, HeldPlace, LabelSettings, PooledSession, ReservedSend, RunTier, Stop, TierChoice,
    UntouchedDemand, UntouchedReaders,
};
use goodfetch_frontier::payload::Payload;
use goodfetch_frontier::{Scope, Url};
use goodfetch_protocol::browser_cache::ARTIFACT_UNAVAILABLE_OFFLINE;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{CALL_CANCELLED, CLOSED};
use goodfetch_protocol::effect::EffectAttempt;
use goodfetch_protocol::egress::EGRESS_REFUSED;
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::crawl::{
    ATTEMPT_ENDED, CRAWL_CONTENT_TYPES, CRAWL_REQUEST_HANDLE, CrawlRequest,
    CrawlRequestHandleParams, CrawlRequestHandled, HANDLER_FAILED, LABEL_UNKNOWN,
    LabelUnknownDetails, RETRY_REQUESTED, Seed,
};
use goodfetch_protocol::foxhound::fetch::{FETCH_ENCODING, FETCH_TIER, FetchTier};
use goodfetch_protocol::foxhound::frontier::{
    Enqueued, EnqueuedLink, HttpMethod, PAYLOAD_INVALID, PayloadInvalidDetails,
};
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::foxhound::provenance::ResponseOrigin;
use goodfetch_protocol::foxhound::run_handler::{
    AttemptEffect, AttemptEnd, AttemptEndError, CRAWL_RUN_HANDLER, CrawlRunHandlerParams,
    CrawlRunHandlerResult, PriorEffectAnswer, SavedResponse, StagedEnqueue, StagedKeyValueWrite,
    StagedSeed,
};
use goodfetch_protocol::foxhound::session_pool::{ProxyTier, ServingSession};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::{
    BLOCKED, CHALLENGE_UNSOLVED, PageId, PageResponse, SITE_PREFERENCES_REFUSED, SessionId,
};
use goodfetch_protocol::point_in_time::to_rfc3339;
use goodfetch_protocol::run::{
    CrawlRequestRef, RECORDING_INVALID, RESPONSE_NOT_RECORDED, RecordingMode, RunId, RunKind,
    RunUsage, Tags,
};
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
use crate::policy::open_replay_bytes_or_path;
use crate::run_state::admission::{self, Enqueue, Link};
use crate::run_state::{Ask, LendPhase, Message, Question};
use crate::serving::{Crawls, Opened};
use crate::staging::Staging;

#[expect(
    clippy::disallowed_types,
    reason = "const static monotonic fallback request ID counter is outside loom"
)]
static NEXT_REQUEST_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
pub(crate) const SYNTHETIC_LEASE_EPOCH: u64 = 1;

/// Resolves the fetch tier for a single-attempt test call (`crawl.run_handler`
/// or `crawl.run_hook`, ADR 0105): defaults to `http` or the Label's forced
/// `fetch.tier`, refusing a mismatched `requested` tier with `setting_invalid`
/// naming `fetch.tier`.
pub(crate) fn resolve_tier(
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

    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Foxhound),
            project: None,
            recipe: None,
            settings: run_layer(raw_settings, context)?,
            origin: Some(RunOrigin::Settings),
            registered: context.registered_settings().clone(),
            acting_for_model: context.surface().acts_for_model(),
            exposed: context.exposed(),
        })
        .await
        .map_err(|error| settings_error(&error, context))?;

    let work = context.runs().counted_work();
    let label_settings = LabelSettings::of(labels)?;
    FetchTiers::check(settings.resolved(), &label_settings, context)?;
    let dataset_list: Vec<_> = datasets_map.values().cloned().collect();
    let datasets = Datasets::declare(&dataset_list)?;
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
        labels::record(connection, &labels)?;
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

pub(crate) async fn start_ephemeral_run(
    args: EphemeralRunArgs<'_>,
) -> Result<StartedEphemeral, CallError> {
    let EphemeralRunArgs {
        context,
        crawls,
        settings,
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
        attached_replay,
        operation,
    } = args;
    let request_ref = CrawlRequestRef {
        id: request_id.to_owned(),
        url: url.to_owned(),
        label: label.to_owned(),
    };
    let egress = crawl_domain_policy(settings.resolved(), true)?;
    let initialize = build_ephemeral_initializer(EphemeralInitializerArgs {
        labels: labels.clone(),
        datasets: datasets.clone(),
        invariants: invariants.clone(),
        request_id: request_id.to_owned(),
        url: url.to_owned(),
        parsed_url: parsed_url.clone(),
        label: label.to_owned(),
        attempt_num,
        depth,
        effects: effects.clone(),
        now: context.engine().clock().wall(),
    });

    let started = context
        .runs()
        .start(Start {
            run_id: None,
            tags: Tags::default(),
            kind: RunKind::Crawl,
            needs: Product::Foxhound,
            inputs: BTreeMap::new(),
            ended_by: EndedBy::Driver,
            initialize: Some(initialize),
            policy_version: settings.resolved().policy_version().map(str::to_owned),
            weakened: Vec::new(),
            binding: None,
            clean_up_digest: None,
            checkpoint_interval: None,
            timeout: None,
            settings: Some(settings.clone()),
            detached: false,
        })
        .await
        .map_err(start_error)?;

    let parts: RunParts = match started {
        Started::New(parts) => parts,
        Started::Interrupted(_) | Started::Ended(_) => {
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!("{operation} unexpectedly opened a non-new Run"),
            ));
        }
    };
    let run_id = parts.identity.id().clone();
    let send_window = parts.send_window.clone();
    context
        .engine()
        .recordings()
        .attach(run_id.clone(), attached_replay);

    let run = CrawlRun::of(
        &parts,
        context,
        (Sinks::new(), settings.resolved()),
        None,
        &BTreeSet::new(),
    );
    let mut run_guard = EphemeralRunGuard::new(
        run_id.clone(),
        crawls.clone(),
        context.engine().clone(),
        send_window.clone(),
        Arc::clone(&run),
    );
    let opened = crawls
        .open(&run, egress, invariants.clone(), datasets.clone())
        .await;
    run_guard.mark_crawls_opened();
    opened.staging.open(request_ref, SYNTHETIC_LEASE_EPOCH);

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

/// The handler of `crawl.run_handler`.
pub(crate) fn handler(crawls: Crawls, tiers: FetchTiers) -> Handler {
    Handler::new(&CRAWL_RUN_HANDLER, move |params, context| {
        run_handler(params, context, crawls.clone(), tiers.clone())
    })
}

#[expect(
    clippy::too_many_lines,
    reason = "single-attempt test handler orchestrator keeping validation, ephemeral Run setup, execution, and guaranteed cleanup together"
)]
async fn run_handler(
    params: CrawlRunHandlerParams,
    context: CallContext,
    crawls: Crawls,
    tiers: FetchTiers,
) -> Result<CrawlRunHandlerResult, CallError> {
    let label_decl = params.labels.get(&params.label).ok_or_else(|| {
        CallError::new(
            &LABEL_UNKNOWN,
            format!("The crawl declares no Label `{}`.", params.label),
            &LabelUnknownDetails {
                label: params.label.clone(),
                declared: params.labels.keys().cloned().collect(),
            },
        )
    })?;

    let request_id = match params.request_id.as_deref() {
        Some("") => {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                "`request_id` must not be empty",
            ));
        }
        Some(id) => id.to_owned(),
        None => format!(
            "run-handler-{}",
            NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
        ),
    };

    let EphemeralSetup {
        parsed_url,
        settings,
        label_settings,
        datasets,
        invariants,
        effective_tier,
        choice,
    } = prepare_ephemeral_setup(
        &context,
        &params.url,
        &params.labels,
        &params.datasets,
        &params.label,
        label_decl,
        params.payload.as_ref(),
        params.tier.as_ref(),
        &params.settings,
    )
    .await?;

    // Open the Response recording (or an empty replay recording so no
    // secondary request reaches the network).
    let base_replayed = open_handler_replay(
        params.recording.as_ref(),
        params.recording_bytes.as_deref(),
        settings.resolved(),
        &context,
    )
    .await?;

    // Resolve the document: inline `SavedResponse` or looked up from the
    // recording (throwing `response_not_recorded` if absent). For browser tier
    // with no inline `response`, peek without marking entry #0 answered so
    // Chromium's navigation consumes entry #0 first (ADR 0105).
    let (doc_status, doc_headers, doc_body, doc_origin, browser_replayed) = if let Some(saved) =
        &params.response
    {
        let (status, headers, body) = decode_saved_response(saved)?;
        let overlay =
            base_replayed.with_saved_document(&parsed_url, status, headers.clone(), body.clone());
        (status, headers, body, None, overlay)
    } else if effective_tier == FetchTier::Browser {
        let (served, recorded_at) = base_replayed.peek("GET", &parsed_url)?;
        let origin =
            recorded_at.map(|recorded_at| ResponseOrigin::ResponseRecording { recorded_at });
        (
            served.head.status,
            served.head.headers.clone(),
            served.body.clone(),
            origin,
            base_replayed.clone(),
        )
    } else {
        let (served, recorded_at) = base_replayed.lookup("GET", &parsed_url)?;
        let origin =
            recorded_at.map(|recorded_at| ResponseOrigin::ResponseRecording { recorded_at });
        (
            served.head.status,
            served.head.headers.clone(),
            served.body.clone(),
            origin,
            base_replayed.clone(),
        )
    };

    let attempt_num = params.attempt.unwrap_or(1).max(1);
    let depth = params.depth.unwrap_or(0);
    let attached_replay = if effective_tier == FetchTier::Browser {
        browser_replayed
    } else {
        base_replayed
    };
    let StartedEphemeral {
        run_id,
        send_window,
        run,
        run_guard,
        mut opened,
    } = start_ephemeral_run(EphemeralRunArgs {
        context: &context,
        crawls: &crawls,
        settings: &settings,
        labels: &params.labels,
        datasets: &datasets,
        invariants: &invariants,
        request_id: &request_id,
        url: &params.url,
        parsed_url: &parsed_url,
        label: &params.label,
        attempt_num,
        depth,
        effects: &params.effects,
        attached_replay,
        operation: "crawl.run_handler",
    })
    .await?;
    send_window.record_effects().await;

    let attempt_outcome = execute_attempt(AttemptExecution {
        run: &run,
        send_window: &send_window,
        context: &context,
        tiers: &tiers,
        opened: &mut opened,
        settings: &settings,
        label_settings: &label_settings,
        params: &params,
        request_id: &request_id,
        parsed_url,
        effective_tier,
        choice,
        doc_status,
        doc_headers,
        doc_body,
        doc_origin,
        attempt_num,
        depth,
    })
    .await;

    // Close crawl registration and end the ephemeral Run cleanly (never
    // committing staged records/enqueues/KV writes to Datasets or Frontier).
    run_guard.close().await;

    let mut result = attempt_outcome?;
    if let Ok(report) = context.runs().report(run_id).await {
        result.usage = report.usage;
    }
    Ok(result)
}

/// Cancel-safe cleanup guard for an ephemeral `crawl.run_handler` Run: on
/// normal exit [`Self::close`] awaits cleanup inline; if dropped on `$/cancel`
/// or disconnect, [`Drop`] detaches the recording synchronously and spawns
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
    pub(crate) fn new(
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

    pub(crate) fn mark_crawls_opened(&mut self) {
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
/// a `crawl.run_handler` attempt.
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

struct AttemptExecution<'a> {
    run: &'a Arc<CrawlRun>,
    send_window: &'a RunSendWindow,
    context: &'a CallContext,
    tiers: &'a FetchTiers,
    opened: &'a mut Opened,
    settings: &'a RunSettings,
    label_settings: &'a LabelSettings,
    params: &'a CrawlRunHandlerParams,
    request_id: &'a str,
    parsed_url: Url,
    effective_tier: FetchTier,
    choice: TierChoice,
    doc_status: u16,
    doc_headers: Vec<(String, String)>,
    doc_body: Bytes,
    doc_origin: Option<ResponseOrigin>,
    attempt_num: u32,
    depth: u32,
}

#[expect(
    clippy::too_many_lines,
    reason = "internal attempt runner keeping run_handler document serving, dispatch, and staged collection in one place"
)]
async fn execute_attempt(args: AttemptExecution<'_>) -> Result<CrawlRunHandlerResult, CallError> {
    let AttemptExecution {
        run,
        send_window,
        context,
        tiers,
        opened,
        settings,
        label_settings,
        params,
        request_id,
        parsed_url,
        effective_tier,
        choice,
        doc_status,
        doc_headers,
        doc_body,
        doc_origin,
        attempt_num,
        depth,
    } = args;
    let run_id = run.identity().id().clone();
    let label = params.label.as_str();
    let session_id = SessionId("run-handler-session".to_owned());
    let session = ServingSession {
        id: session_id.clone(),
        proxy_tier: ProxyTier::None,
        revalidate: false,
    };
    let crawl_request = CrawlRequest {
        id: request_id.to_owned(),
        url: params.url.clone(),
        label: params.label.clone(),
        payload: params.payload.clone(),
        depth,
        method: HttpMethod::default(),
        headers: BTreeMap::new(),
        body: None,
    };

    let EphemeralHandOver {
        scope,
        http_tier,
        hand_over,
        handle_statuses,
    } = build_ephemeral_hand_over(
        run,
        context,
        tiers,
        opened,
        settings,
        label_settings,
        label,
        request_id,
        &parsed_url,
        "crawl.run_handler",
    )
    .await?;
    let _attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));

    let (page_id, response, initial_escalated, is_browser) = if effective_tier == FetchTier::Browser
    {
        let pooled = PooledSession {
            id: session_id.clone(),
            source: None,
            source_origin: None,
            address_ordinal: None,
            proxy_kind: None,
            place: HeldPlace::default(),
            local_cdp: None,
        };
        let (page_id, navigated) = match tiers
            .browser(&hand_over, &pooled, &crawl_request, context)
            .await
        {
            Ok(opened) => opened,
            Err(error) => {
                let _ = tiers.retire_browser(&run_id, &session_id, context).await;
                let ended = classify_browser_open_error(hand_over.browser_stop.take(), error)?;
                return Ok(CrawlRunHandlerResult {
                    ended,
                    tier: effective_tier,
                    records: BTreeMap::new(),
                    enqueued: Vec::new(),
                    seeds: Vec::new(),
                    key_value_writes: Vec::new(),
                    effects: Vec::new(),
                    usage: RunUsage::default(),
                });
            }
        };
        (page_id, navigated.response, None, true)
    } else {
        let page_id = match run
            .serve_saved(
                tiers,
                &http_tier,
                &choice,
                &hand_over,
                parsed_url,
                doc_status,
                doc_headers,
                doc_body,
                doc_origin,
            )
            .await
        {
            Ok(page_id) => page_id,
            Err(stop) => {
                let ended = stop_to_attempt_end(stop);
                return Ok(CrawlRunHandlerResult {
                    ended,
                    tier: effective_tier,
                    records: BTreeMap::new(),
                    enqueued: Vec::new(),
                    seeds: Vec::new(),
                    key_value_writes: Vec::new(),
                    effects: Vec::new(),
                    usage: RunUsage::default(),
                });
            }
        };
        let facts = tiers.facts(&page_id);
        let initial_escalated = facts.as_ref().and_then(|f| f.escalated);
        let response = facts.and_then(|f| f.response);
        (page_id, response, initial_escalated, false)
    };

    opened.staging.set_active_page(
        request_id,
        SYNTHETIC_LEASE_EPOCH,
        page_id.clone(),
        effective_tier.clone(),
        params.label.clone(),
        false,
    );
    let page_guard = PageGuard {
        tiers: tiers.clone(),
        staging: opened.staging.clone(),
        request_id: request_id.to_owned(),
        lease_epoch: SYNTHETIC_LEASE_EPOCH,
        run_id: run_id.clone(),
        session_id: session_id.clone(),
        page_id: page_id.clone(),
        is_browser,
        context: context.clone(),
        disarmed: false,
    };

    let mut enqueued_log: Vec<StagedEnqueue> = Vec::new();
    let mut seeds_log: Vec<StagedSeed> = Vec::new();

    // Apply ADR 0093 pre-escalation, block classification & status rules
    // BEFORE calling the handler.
    let early_end = check_document_before_handler(
        run,
        tiers,
        &page_id,
        response.as_ref(),
        initial_escalated,
        &handle_statuses,
        is_browser,
    )
    .await;

    let ended_result: Result<AttemptEnd, CallError> = if let Some(early) = early_end {
        Ok(early)
    } else {
        let handle_params = CrawlRequestHandleParams {
            run_id: run_id.clone(),
            crawl_request,
            attempt: attempt_num,
            lease_epoch: SYNTHETIC_LEASE_EPOCH,
            session,
            tier: effective_tier.clone(),
            page_id: page_id.clone(),
            response,
        };
        match context
            .client()
            .send_noted::<CrawlRequestHandled>(&CRAWL_REQUEST_HANDLE, &handle_params, |_| {})
            .await
        {
            Ok(sent) => {
                let answer = drive_handler_and_asks(
                    run,
                    opened,
                    request_id,
                    &page_guard.session_id,
                    sent,
                    &mut enqueued_log,
                    &mut seeds_log,
                )
                .await;
                let facts = if is_browser {
                    None
                } else {
                    tiers.facts(&page_id)
                };
                let escalated = facts.and_then(|f| f.escalated);
                Ok(classify_handler_answer(answer, escalated))
            }
            Err(error) => Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!("crawl.run_handler failed to send crawl_request.handle: {error}"),
            )),
        }
    };

    // Always close the page/browser session even if `send_noted` failed.
    drop(scope);
    page_guard.close().await;
    let ended = ended_result?;

    // Collect everything the attempt staged, EVEN WHEN IT ENDED EARLY.
    let staged = opened.staging.take(request_id, SYNTHETIC_LEASE_EPOCH);
    let mut records: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for pushed in staged.pushed_records() {
        let value = serde_json::to_value(&pushed.data).unwrap_or(Value::Null);
        records
            .entry(pushed.dataset.clone())
            .or_default()
            .push(value);
    }
    let key_value_writes = staged
        .staged_writes()
        .iter()
        .map(convert_staged_write)
        .collect();
    let effects = send_window
        .take_recorded_effects()
        .await
        .into_iter()
        .map(|observed| AttemptEffect {
            key: observed.key,
            state: observed.state.as_str().to_owned(),
            sent: observed.sent,
            output: observed.output,
            reason: observed.reason,
        })
        .collect();

    Ok(CrawlRunHandlerResult {
        ended,
        tier: effective_tier,
        records,
        enqueued: enqueued_log,
        seeds: seeds_log,
        key_value_writes,
        effects,
        usage: RunUsage::default(),
    })
}

/// Extracts a [`BlockCause`] from `BLOCKED` (`cause`) or `CHALLENGE_UNSOLVED`
/// (`block_cause`) error details, defaulting to [`BlockCause::Challenge`] when
/// the cause field is absent or unrecognized.
fn blocked_cause(code: &str, details: Option<&Map<String, Value>>) -> Option<BlockCause> {
    let field = if code == BLOCKED.name {
        "cause"
    } else if code == CHALLENGE_UNSOLVED.name {
        "block_cause"
    } else {
        return None;
    };
    let cause = details
        .and_then(|map| map.get(field))
        .and_then(|value| serde_json::from_value::<BlockCause>(value.clone()).ok())
        .unwrap_or(BlockCause::Challenge);
    Some(cause)
}

/// Classifies a `tiers.browser(...)` error into an `AttemptEnd`, propagating
/// only setup/unrunnable/cancellation errors as RPC errors (ADR 0105).
fn classify_browser_open_error(
    browser_stop: Option<Stop>,
    error: CallError,
) -> Result<AttemptEnd, CallError> {
    if let Some(stop) = browser_stop {
        return Ok(stop_to_attempt_end(stop));
    }
    let code = error.code();
    if let Some(cause) = blocked_cause(code, error.details()) {
        return Ok(AttemptEnd::Blocked { cause });
    }
    if code == EGRESS_REFUSED.name {
        return Ok(AttemptEnd::Skipped {
            reason: SkipReason::DomainPolicy,
            message: Some(error.message().to_owned()),
        });
    }
    if code == SITE_PREFERENCES_REFUSED.name {
        let reason = error
            .details()
            .and_then(|details| details.get("by"))
            .and_then(Value::as_str)
            .map_or(SkipReason::UseSignals, |by| match by {
                "robots_txt" => SkipReason::RobotsTxt,
                _ => SkipReason::UseSignals,
            });
        return Ok(AttemptEnd::Skipped {
            reason,
            message: Some(error.message().to_owned()),
        });
    }
    if error.details().is_none()
        || code == RESPONSE_NOT_RECORDED.name
        || code == ARTIFACT_UNAVAILABLE_OFFLINE.name
        || code == RECORDING_INVALID.name
        || code == CALL_CANCELLED.name
        || code == CLOSED.name
    {
        return Err(error);
    }
    Ok(AttemptEnd::Failed {
        error: AttemptEndError {
            code: code.to_owned(),
            message: error.message().to_owned(),
            retryable: error.retryable(),
            details: error.details().cloned().unwrap_or_default(),
        },
    })
}

fn stop_to_attempt_end(stop: Stop) -> AttemptEnd {
    match stop {
        Stop::Failed(failure) => {
            let error = failure.into_error();
            AttemptEnd::Failed {
                error: AttemptEndError {
                    code: error.code().to_owned(),
                    message: error.message().to_owned(),
                    retryable: error.retryable(),
                    details: error.details().cloned().unwrap_or_default(),
                },
            }
        }
        Stop::Skipped(skip) => AttemptEnd::Skipped {
            reason: skip.reason,
            message: None,
        },
        Stop::RobotsTxtUnreachable { message, .. } => AttemptEnd::Skipped {
            reason: SkipReason::RobotsTxt,
            message: Some(message),
        },
        Stop::NotModified { .. } => AttemptEnd::Returned,
    }
}

async fn check_document_before_handler(
    run: &Arc<CrawlRun>,
    tiers: &FetchTiers,
    page_id: &PageId,
    response: Option<&PageResponse>,
    initial_escalated: Option<&'static str>,
    handle_statuses: &BTreeSet<u16>,
    is_browser: bool,
) -> Option<AttemptEnd> {
    if let Some(call) = initial_escalated {
        return Some(AttemptEnd::Escalated {
            call: short_call_name(call),
        });
    }
    if let Some((block, _error)) = tiers.block(page_id).await {
        return Some(AttemptEnd::Blocked {
            cause: BlockCause::from(block.cause),
        });
    }
    if let Some(response) = response {
        if is_browser && !handle_statuses.contains(&response.status) && response.status == 429 {
            return Some(AttemptEnd::Blocked {
                cause: BlockCause::RateLimit,
            });
        }
        let wall = run.identity().clock().wall();
        if let Some(failure) = delivery::status_failure(response, false, handle_statuses, wall) {
            return Some(AttemptEnd::Failed {
                error: AttemptEndError {
                    code: failure.code,
                    message: failure.message,
                    retryable: failure.retryable,
                    details: failure.details,
                },
            });
        }
    }
    None
}

async fn drive_handler_and_asks(
    run: &Arc<CrawlRun>,
    opened: &mut Opened,
    request_id: &str,
    session_id: &SessionId,
    mut sent: Sent<CrawlRequestHandled>,
    enqueued_log: &mut Vec<StagedEnqueue>,
    seeds_log: &mut Vec<StagedSeed>,
) -> Result<CrawlRequestHandled, ClientRequestError> {
    let mut answer_fut = std::pin::pin!(sent.answer());
    loop {
        tokio::select! {
            biased;
            answer = &mut answer_fut => {
                return answer;
            }
            maybe_msg = opened.asked.next() => {
                let Some(msg) = maybe_msg else {
                    return answer_fut.await;
                };
                handle_ask(run, opened, request_id, session_id, msg, enqueued_log, seeds_log).await;
            }
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "single dispatch match handling every Crawl Ask variant during an ephemeral run_handler attempt"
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
                && &caller.session == session_id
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
                                (&egress, &invariants),
                                (&request, payload.as_ref()),
                                document.as_ref(),
                                &work,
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
                                (&egress, &invariants, &work),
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
                            admission::seeds(conn, positions, (&egress, &invariants, &work), seeds)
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
                        admission::seed(conn, positions, (&egress, &invariants, &work), &seed, None)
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
                        admission::seeds(conn, positions, (&egress, &invariants, &work), seeds)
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
        Ask::Hop { answer, .. } => {
            let _ = answer.send(Box::pin(std::future::ready(Ok(
                goodfetch_frontier::Hop::Follow,
            ))));
        }
    }
}

fn classify_handler_answer(
    answer: Result<CrawlRequestHandled, ClientRequestError>,
    escalated: Option<&'static str>,
) -> AttemptEnd {
    match answer {
        Ok(CrawlRequestHandled { skipped: None, .. }) => {
            if let Some(call) = escalated {
                AttemptEnd::Escalated {
                    call: short_call_name(call),
                }
            } else {
                AttemptEnd::Returned
            }
        }
        Ok(CrawlRequestHandled {
            skipped: Some(skip),
            ..
        }) => AttemptEnd::Skipped {
            reason: SkipReason::Handler,
            message: Some(skip.message),
        },
        Err(ClientRequestError::Failed {
            code,
            retryable,
            message,
            details,
        }) => {
            if let Some(call) = escalated {
                return AttemptEnd::Escalated {
                    call: short_call_name(call),
                };
            }
            if code == RETRY_REQUESTED.name {
                let handler_message = details
                    .get("message")
                    .and_then(Value::as_str)
                    .map_or(message, str::to_owned);
                return AttemptEnd::RetryRequested {
                    message: Some(handler_message),
                };
            }
            if let Some(cause) = blocked_cause(&code, Some(&details)) {
                return AttemptEnd::Blocked { cause };
            }
            if code == SITE_PREFERENCES_REFUSED.name {
                let reason = details.get("by").and_then(Value::as_str).map_or(
                    SkipReason::UseSignals,
                    |by| match by {
                        "robots_txt" => SkipReason::RobotsTxt,
                        _ => SkipReason::UseSignals,
                    },
                );
                return AttemptEnd::Skipped {
                    reason,
                    message: Some(message),
                };
            }
            AttemptEnd::Failed {
                error: AttemptEndError {
                    code,
                    message,
                    retryable,
                    details,
                },
            }
        }
        Err(ClientRequestError::Malformed(message)) => AttemptEnd::Failed {
            error: AttemptEndError {
                code: HANDLER_FAILED.name.to_owned(),
                message,
                retryable: false,
                details: Map::new(),
            },
        },
        Err(other) => AttemptEnd::Failed {
            error: AttemptEndError {
                code: HANDLER_FAILED.name.to_owned(),
                message: other.to_string(),
                retryable: false,
                details: Map::new(),
            },
        },
    }
}

/// Renders an internal operation name like `"page.screenshot"` as `"screenshot"`
/// (ADR 0079 / ADR 0105).
fn short_call_name(operation: &str) -> String {
    operation
        .split_once('.')
        .map_or_else(|| operation.to_owned(), |(_, member)| member.to_owned())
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

fn convert_staged_write(write: &StagedWrite) -> StagedKeyValueWrite {
    match write {
        StagedWrite::Set { key, value } => StagedKeyValueWrite::Set {
            key: key.clone(),
            value: value.clone(),
        },
        StagedWrite::SetBytes {
            key,
            bytes,
            content_type,
        } => StagedKeyValueWrite::SetBytes {
            key: key.clone(),
            content_type: content_type.clone(),
            content_base64: BASE64.encode(bytes),
        },
        StagedWrite::Delete { key } => StagedKeyValueWrite::Delete { key: key.clone() },
    }
}

pub(crate) type DecodedSavedResponse = (u16, Vec<(String, String)>, Bytes);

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
    if let Some(rec) = recording
        && rec.mode != RecordingMode::Replay
    {
        return Err(recording_invalid_error(
            &rec.path,
            "crawl.run_handler only replays Response recordings; use mode `replay`",
        ));
    }
    if recording_bytes.is_some() || recording.is_some() {
        let display = recording.map_or("", |r| r.path.as_str());
        return open_replay_bytes_or_path(display, recording_bytes, settings, context).await;
    }
    Ok(context.engine().empty_replay())
}

pub(crate) fn seed_synthetic_work_item(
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
pub(crate) struct StaticLeaseCheck {
    scope: std::sync::Weak<()>,
    pub(crate) request_id: String,
    pub(crate) lease_epoch: u64,
    pub(crate) run_id: goodfetch_protocol::run::RunId,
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

#[cfg(test)]
mod tests {
    use goodfetch_protocol::jsonrpc::ProtocolFailure;
    use goodfetch_protocol::page::NAVIGATION_FAILED;
    use serde_json::json;

    use super::*;

    #[test]
    fn classify_browser_open_error_maps_attempt_outcomes_and_propagates_setup_errors() {
        // BLOCKED with explicit cause maps to AttemptEnd::Blocked.
        let blocked = CallError::new(&BLOCKED, "rate limited", &json!({ "cause": "rate_limit" }));
        assert_eq!(
            classify_browser_open_error(None, blocked).expect("attempt end"),
            AttemptEnd::Blocked {
                cause: BlockCause::RateLimit
            }
        );

        // BLOCKED without cause defaults to BlockCause::Challenge.
        let blocked_default = CallError::new(&BLOCKED, "challenge", &json!({}));
        assert_eq!(
            classify_browser_open_error(None, blocked_default).expect("attempt end"),
            AttemptEnd::Blocked {
                cause: BlockCause::Challenge
            }
        );

        // EGRESS_REFUSED maps to Skipped(DomainPolicy).
        let egress = CallError::new(&EGRESS_REFUSED, "blocked host", &json!({ "host": "x" }));
        assert_eq!(
            classify_browser_open_error(None, egress).expect("attempt end"),
            AttemptEnd::Skipped {
                reason: SkipReason::DomainPolicy,
                message: Some("blocked host".to_owned()),
            }
        );

        // SITE_PREFERENCES_REFUSED distinguishes robots_txt vs use_signals.
        let robots = CallError::new(
            &SITE_PREFERENCES_REFUSED,
            "robots disallowed",
            &json!({ "by": "robots_txt" }),
        );
        assert_eq!(
            classify_browser_open_error(None, robots).expect("attempt end"),
            AttemptEnd::Skipped {
                reason: SkipReason::RobotsTxt,
                message: Some("robots disallowed".to_owned()),
            }
        );
        let signals = CallError::new(
            &SITE_PREFERENCES_REFUSED,
            "ai-train disallowed",
            &json!({ "by": "content_signal" }),
        );
        assert_eq!(
            classify_browser_open_error(None, signals).expect("attempt end"),
            AttemptEnd::Skipped {
                reason: SkipReason::UseSignals,
                message: Some("ai-train disallowed".to_owned()),
            }
        );

        // Setup/replay/cancellation errors stay RPC errors.
        for code in [
            &RESPONSE_NOT_RECORDED,
            &ARTIFACT_UNAVAILABLE_OFFLINE,
            &RECORDING_INVALID,
            &CALL_CANCELLED,
            &CLOSED,
        ] {
            let err = CallError::new(code, "setup error", &json!({ "path": "a.warc" }));
            let returned = classify_browser_open_error(None, err)
                .expect_err("setup error must propagate as RPC error");
            assert_eq!(returned.code(), code.name);
        }

        // An error without details stays an RPC error.
        let bare = CallError::protocol(ProtocolFailure::InvalidParams, "bare");
        assert!(classify_browser_open_error(None, bare).is_err());

        // An attempt-level error with details maps to AttemptEnd::Failed.
        let nav = CallError::new(
            &NAVIGATION_FAILED,
            "tls handshake failed",
            &json!({ "url": "https://example.test/" }),
        );
        match classify_browser_open_error(None, nav).expect("attempt end") {
            AttemptEnd::Failed { error } => {
                assert_eq!(error.code, NAVIGATION_FAILED.name);
                assert_eq!(error.message, "tls handshake failed");
            }
            other => panic!("expected Failed, got {other:?}"),
        }

        // A recorded browser_stop takes precedence over the error.
        let stop = Stop::NotModified {
            headers: Vec::new(),
        };
        assert_eq!(
            classify_browser_open_error(
                Some(stop),
                CallError::protocol(ProtocolFailure::InvalidParams, "ignored"),
            )
            .expect("attempt end"),
            AttemptEnd::Returned
        );
    }

    #[test]
    fn classify_browser_open_error_maps_challenge_unsolved_to_blocked() {
        let challenge_captcha = CallError::new(
            &CHALLENGE_UNSOLVED,
            "captcha unsolved",
            &json!({ "block_cause": "captcha" }),
        );
        assert_eq!(
            classify_browser_open_error(None, challenge_captcha).expect("attempt end"),
            AttemptEnd::Blocked {
                cause: BlockCause::Captcha
            }
        );

        let challenge_default =
            CallError::new(&CHALLENGE_UNSOLVED, "challenge unsolved", &json!({}));
        assert_eq!(
            classify_browser_open_error(None, challenge_default).expect("attempt end"),
            AttemptEnd::Blocked {
                cause: BlockCause::Challenge
            }
        );
    }
}
