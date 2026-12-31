//! Pre-start settings, identity, timeout, strict-replay, egress, fetch-tier,
//! Sink validation, and startup audit notices for `crawl.start`.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use goodfetch_dataset::Datasets;
use goodfetch_engine::audit::Origin;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::egress::Policy;
use goodfetch_engine::run::{
    InProgram, StartLimits, check_detached_resolved, client_start_preflight, run_id,
    run_opening_layers,
};
use goodfetch_engine::settings::{Opening, Resolved, RunSettings};
use goodfetch_engine::settings_error::settings_error;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_fetch_tier::FetchTiers;
use goodfetch_protocol::audit::Actor;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::foxhound::crawl::CrawlStartParams;
use goodfetch_protocol::foxhound::frontier::CRAWL_TRAP_LINKS_AVOID;
use goodfetch_protocol::foxhound::hook::CrawlHookDeclaration;
use goodfetch_protocol::foxhound::settings::FEATURE_SWITCHED_OFF;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::warning::PERSONAL_DATA_NOTICE as PERSONAL_DATA_WARNING;
use goodfetch_protocol::run::{RunId, RunWarning};
use goodfetch_protocol::settings::{RunOrigin, SettingsLayer, TIMEOUT_RUN, WeakenedSetting};
use goodfetch_protocol::site_preferences::{
    PERSONAL_DATA_KEYWORD, PERSONAL_DATA_NOTICE as PERSONAL_DATA_AUDIT, SITE_PREFERENCES_PURPOSE,
};
use goodfetch_sink::Sinks;

use crate::code_free;
use crate::crawl_run::CrawlRun;
use crate::delivery;
use crate::direct_read;
use crate::invariants::Invariants;
use crate::labels;
use crate::policy::crawl_domain_policy;
use crate::preflight::{self, PreflightMode, ValidatedPreflight};

pub(super) struct StartBudget {
    pub(super) settings: RunSettings,
    pub(super) limits: StartLimits,
    pub(super) timeout: Option<Duration>,
}

pub(super) struct PreparedStartBudget {
    pub(super) run_id: Option<RunId>,
    pub(super) checkpoint: Option<PathBuf>,
    pub(super) pages: Option<Datasets>,
    pub(super) own_sinks: BTreeSet<String>,
    pub(super) budget: StartBudget,
}

pub(super) struct ValidatedCrawlConfig {
    pub(super) invariants: Invariants,
    pub(super) avoid_trap_links: labels::TrapLinksAvoidance,
    pub(super) labels: labels::Declared,
    pub(super) datasets: Datasets,
    pub(super) label_names: Vec<String>,
    pub(super) label_resolved: Vec<Resolved>,
}

pub(super) struct ResolvedLabelSettings<'a> {
    pub(super) names: &'a [String],
    pub(super) resolved: &'a [Resolved],
}

enum GivenTimeout {
    Inherit,
    Explicit(Option<Duration>),
}

/// What gives the crawl `params` start a handler in the program, if
/// anything does: its program's crawl handler when it has neither
/// `extraction` nor `declaration`, else its Hooks in code (ADRs 0102 and
/// 0104).
fn in_program(params: &CrawlStartParams) -> Option<InProgram> {
    if params.extraction.is_none() && params.declaration.is_none() {
        return Some(InProgram {
            key: "extraction",
            fix: "Give the crawl an `extraction` or a `declaration`, so the engine handles each request itself, or start it without `detached`.",
        });
    }
    (!params.hooks.is_empty()).then_some(InProgram {
        key: "hooks",
        fix: "Start the crawl without its Hooks in code, `hooks`, or without `detached`.",
    })
}

pub(super) async fn prepare_start_budget(
    params: &mut CrawlStartParams,
    pages_pool: &code_free::Pages,
    work: &goodfetch_counted_work::CountedWork,
    require_records: bool,
    context: &CallContext,
) -> Result<PreparedStartBudget, CallError> {
    let (run_id, checkpoint) = parse_start_identity(params)?;
    client_start_preflight(&params.tags, params.detached, in_program(params))?;
    let given_timeout = parse_given_timeout(params)?;
    let limits =
        StartLimits::checked(std::mem::take(&mut params.limits), run_id.as_ref(), context).await?;
    let pages = code_free::declare(params, pages_pool, work, context).await?;
    let own_sinks = crate::redeclare::run_own_sinks(&params.settings);
    let budget = open_start_budget(params, given_timeout, limits, context).await?;
    if require_records {
        direct_read::require_records_enabled(budget.settings.resolved())?;
    }
    Ok(PreparedStartBudget {
        run_id,
        checkpoint,
        pages,
        own_sinks,
        budget,
    })
}

/// Validates settings, Labels, Datasets, Fetch tiers and Sinks before opening
/// a crawl Run, delegating shared Crawl preflight to [`preflight::validate`].
pub(super) async fn validate_crawl_config(
    params: &CrawlStartParams,
    settings: &RunSettings,
    pages: Option<Datasets>,
    sinks: Sinks,
    own_sinks: &BTreeSet<String>,
    context: &CallContext,
) -> Result<ValidatedCrawlConfig, CallError> {
    delivery::check_websub_listener(settings.resolved())?;
    let ValidatedPreflight {
        label_settings: _,
        label_names,
        label_resolved,
        avoid_trap_links,
        labels,
        datasets,
        invariants,
    } = preflight::validate(
        settings,
        &params.labels,
        &params.datasets,
        PreflightMode::CrawlStart {
            hooks: &params.hooks,
            pages,
        },
        context,
    )?;
    if params.detached {
        check_detached_resolved(settings.resolved(), &label_resolved, context)?;
    }
    crate::yield_check::validate(settings.resolved(), &params.labels, &datasets)?;
    check_fetch_tiers(settings.resolved(), context).await?;
    let registered_sinks: BTreeSet<String> = context
        .runs()
        .sdk_handlers()
        .await
        .and_then(|handlers| {
            handlers
                .declared()
                .get(goodfetch_protocol::foxhound::sink::SINK_KIND.as_str())
                .cloned()
        })
        .unwrap_or_default();
    sinks.check(
        settings.resolved(),
        datasets.declarations(),
        own_sinks,
        &registered_sinks,
    )?;
    Ok(ValidatedCrawlConfig {
        invariants,
        avoid_trap_links,
        labels,
        datasets,
        label_names,
        label_resolved,
    })
}

pub(super) async fn prepare_recording_and_egress(
    params: &CrawlStartParams,
    checkpoint: Option<&str>,
    resolved: &Resolved,
    labels: ResolvedLabelSettings<'_>,
    context: &CallContext,
) -> Result<(goodfetch_engine::run::PreparedRecording, Policy), CallError> {
    let recording = goodfetch_engine::run::prepare_recording_with_strict_check(
        params.recording.as_ref(),
        params.recording_bytes.as_deref(),
        resolved,
        checkpoint,
        context,
        |rec| check_crawl_strict_replay(rec, &params.hooks, checkpoint, labels, context),
    )
    .await?;
    let egress = crawl_domain_policy(resolved, recording.is_replaying())?;
    Ok((recording, egress))
}

async fn open_start_budget(
    params: &mut CrawlStartParams,
    given_timeout: GivenTimeout,
    limits: StartLimits,
    context: &CallContext,
) -> Result<StartBudget, CallError> {
    let settings = opened_settings(params, context).await?;
    let timeout = match given_timeout {
        GivenTimeout::Explicit(timeout) => timeout,
        GivenTimeout::Inherit => settings.resolved().get(&TIMEOUT_RUN),
    };
    Ok(StartBudget {
        settings,
        limits,
        timeout,
    })
}

fn parse_start_identity(
    params: &mut CrawlStartParams,
) -> Result<(Option<RunId>, Option<PathBuf>), CallError> {
    let run_id = run_id(params.run_id.as_deref())?;
    let checkpoint = params.checkpoint.take().map(PathBuf::from);
    if checkpoint.is_some() && run_id.is_none() {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "`checkpoint` requires `run_id` to name the Run it resumes.",
        ));
    }
    Ok((run_id, checkpoint))
}

/// Validates a per-call `timeout` argument before any Run opens; `0` is refused
/// as `setting_invalid` naming `timeout.run` (ADR 0080).
fn parse_given_timeout(params: &CrawlStartParams) -> Result<GivenTimeout, CallError> {
    match params.timeout {
        None => Ok(GivenTimeout::Inherit),
        Some(None) => Ok(GivenTimeout::Explicit(None)),
        Some(Some(millis)) => {
            let own = Deadline::argument(&TIMEOUT_RUN, millis)?;
            Ok(GivenTimeout::Explicit(Some(own.duration())))
        }
    }
}

/// The crawl's settings, opened as a Foxhound Run's from the start's
/// `project` and `settings` layers.
async fn opened_settings(
    params: &mut CrawlStartParams,
    context: &CallContext,
) -> Result<RunSettings, CallError> {
    let (connection_settings, settings) = run_opening_layers(&params.settings, context)?;
    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Foxhound),
            project: params.project.take(),
            recipe: None,
            connection_settings,
            connection_acting_for_model: context.connection_acts_for_model(),
            settings,
            origin: Some(RunOrigin::Settings),
            registered: context.registered_settings().clone(),
            acting_for_model: context.acts_for_model(),
            exposed: context.exposed(),
        })
        .await
        .map_err(|error| settings_error(&error, context))?;
    goodfetch_engine::run::check_run_session_source(settings.resolved(), context)?;
    Ok(settings)
}

/// Foxhound-specific `strict_replay` check: refuses crawl Hooks in code
/// (`incompatible_callback`) and validates per-Label resolved settings,
/// returning their canonical sorted SHA-256 restriction fingerprint (#4868).
async fn check_crawl_strict_replay(
    recording: &goodfetch_protocol::run::Recording,
    crawl_hooks: &[CrawlHookDeclaration],
    checkpoint: Option<&str>,
    labels: ResolvedLabelSettings<'_>,
    context: &CallContext,
) -> Result<Option<String>, CallError> {
    if let Some(first_hook) = crawl_hooks.first() {
        return Err(CallError::new(
            &goodfetch_protocol::response_cache::REPLAY_NOT_ALLOWED,
            format!(
                "Strict replay refuses crawl Hook in code `{}` (stage `{}`) because SDK handlers run outside strict-replay confinement.",
                first_hook.name,
                first_hook.stage.as_str()
            ),
            &goodfetch_protocol::response_cache::ReplayNotAllowedDetails {
                reason: Some("incompatible_callback".to_owned()),
                setting: None,
                service: Some("callback".to_owned()),
                layer: None,
                fix: Some(
                    "Remove crawl Hooks in code (`hooks`) before starting or resuming a `strict_replay` Run."
                        .to_owned(),
                ),
            },
        ));
    }
    let mut label_fps: Vec<(&str, String)> = Vec::with_capacity(labels.resolved.len());
    for (label_name, resolved) in labels.names.iter().zip(labels.resolved) {
        let fp = goodfetch_engine::run::validate_strict_replay_for_context(
            resolved,
            recording.allow_remote_transfer,
            checkpoint,
            context,
        )
        .await?;
        label_fps.push((label_name.as_str(), fp));
    }
    Ok((!label_fps.is_empty()).then(|| {
        use sha2::Digest as _;
        let payload = serde_json::json!(label_fps).to_string();
        data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(payload.as_bytes()))
    }))
}

/// Validates any proved capabilities required by `fetch.backend_capabilities`
/// after [`preflight::validate`] checked `fetch.*` settings (ADRs 0020 and
/// 0033; issue 1124).
async fn check_fetch_tiers(settings: &Resolved, context: &CallContext) -> Result<(), CallError> {
    FetchTiers::check_backend_capabilities(
        settings,
        context.engine().home(),
        &context.engine().owner().blocking_threads(),
    )
    .await
}

/// Weakened settings of a crawl: the Run's own, plus `crawl.trap_links.avoid`
/// when a declared Label switches it off while the Run leaves it on.
pub(super) fn weakened_settings(
    resolved: &Resolved,
    avoid_trap_links: &labels::TrapLinksAvoidance,
) -> Vec<WeakenedSetting> {
    let mut weakened = resolved.weakened();
    if avoid_trap_links.any_label_off()
        && !weakened
            .iter()
            .any(|setting| setting.key == CRAWL_TRAP_LINKS_AVOID.name)
    {
        weakened.push(WeakenedSetting {
            key: CRAWL_TRAP_LINKS_AVOID.name.to_owned(),
            value: serde_json::Value::Bool(false),
            layer: SettingsLayer::Run,
            origin: Some(RunOrigin::Settings),
            preset: None,
        });
    }
    weakened
}

/// Shows ADR 0016's advisory personal-data notice once for a new crawl whose
/// declared Datasets mark one or more fields with `"x-goodfetch-personal":
/// true`, and records one `personal_data_notice` Audit log entry. Never blocks
/// or delays the Run.
pub(super) async fn notify_personal_data(
    run: &CrawlRun,
    datasets: &Datasets,
    resolved: &Resolved,
    context: &CallContext,
) {
    let per_dataset = datasets.personal_fields();
    if per_dataset.is_empty() {
        return;
    }
    let fields: Vec<String> = per_dataset
        .iter()
        .flat_map(|(_, fields)| fields.iter().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let purpose: &str = resolved.get(&SITE_PREFERENCES_PURPOSE);
    let joined = fields.join(", ");
    let notice = format!(
        "The Run's schema marks personal-data field(s) {joined} (`\"{PERSONAL_DATA_KEYWORD}\": true`; Purpose: `{purpose}`): review your data-protection obligations (including the CNIL measures for AI training when Purpose is `ai-train`). The Run is not blocked (ADR 0016)."
    );
    tracing::warn!(
        run_id = %run.identity().id(),
        fields = %joined,
        purpose = %purpose,
        "{notice}"
    );
    let warning = RunWarning {
        code: PERSONAL_DATA_WARNING.to_owned(),
        message: notice,
        sessions: Vec::new(),
        folder: None,
        path: None,
        details: None,
    };
    if let Err(error) = run.warnings().warn_once(warning).await {
        tracing::warn!(
            %error,
            run_id = %run.identity().id(),
            "the personal-data notice warning was not kept"
        );
    }
    let datasets_json: Vec<serde_json::Value> = per_dataset
        .into_iter()
        .map(|(dataset, fields)| serde_json::json!({ "dataset": dataset, "fields": fields }))
        .collect();
    let origin = Origin {
        actor: Actor::Engine,
        surface: Some(context.surface()),
        layer: None,
        run_id: Some(run.identity().id().clone()),
    };
    if let Err(error) = context
        .engine()
        .audit()
        .record(
            &origin,
            &PERSONAL_DATA_AUDIT,
            serde_json::json!({
                "fields": fields,
                "datasets": datasets_json,
                "purpose": purpose,
            }),
            run.identity().clock().timestamp(),
        )
        .await
    {
        tracing::error!(
            %error,
            run_id = %run.identity().id(),
            "the personal-data notice was not recorded in the Audit log"
        );
    }
}

/// Records `feature_switched_off` in the Audit log once for a new crawl when
/// a declared Label switches `crawl.trap_links.avoid` off while the Run
/// itself leaves it on (when the Run switches it off, the engine's recorded
/// weakening writes the entry).
pub(super) async fn record_label_trap_links_off(
    run: &CrawlRun,
    labels: &labels::Declared,
    resolved: &Resolved,
    context: &CallContext,
) {
    let avoidance = labels.trap_links_avoidance(resolved);
    if !resolved.get::<bool>(&CRAWL_TRAP_LINKS_AVOID) || !avoidance.any_label_off() {
        return;
    }
    let origin = Origin {
        actor: Actor::Engine,
        surface: Some(context.surface()),
        layer: Some(SettingsLayer::Run),
        run_id: Some(run.identity().id().clone()),
    };
    if let Err(error) = context
        .engine()
        .audit()
        .record(
            &origin,
            &FEATURE_SWITCHED_OFF,
            serde_json::json!({
                "setting": CRAWL_TRAP_LINKS_AVOID.name,
                "value": false,
                "default": (CRAWL_TRAP_LINKS_AVOID.default)(),
            }),
            run.identity().clock().timestamp(),
        )
        .await
    {
        tracing::error!(
            %error,
            run_id = %run.identity().id(),
            "the Label-level trap-links switch-off was not recorded in the Audit log"
        );
    }
}
