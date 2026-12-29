//! Single-Hook test execution (`crawl.run_hook`, ADRs 0104 and 0105): thin
//! adapter over shared Crawl preflight, canonical `HandOver` (carrying
//! `params.secret_headers` on browser page stages), and
//! `delivery::execute_single_hook`.

use std::collections::BTreeMap;

use goodfetch_engine::{CallContext, CallError, Handler};
use goodfetch_fetch_tier::FetchTiers;
use goodfetch_protocol::foxhound::crawl::{
    CrawlRequest, LABEL_UNKNOWN, LabelUnknownDetails, PushedRecord,
};
use goodfetch_protocol::foxhound::dataset::{DATASET_UNKNOWN, DatasetUnknownDetails};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::frontier::HttpMethod;
use goodfetch_protocol::foxhound::hook::{
    CrawlHookDeclaration, CrawlHookStage, HOOK_UNKNOWN, HookUnknownDetails, closest_hook_name,
};
use goodfetch_protocol::foxhound::provenance::ResponseOrigin;
use goodfetch_protocol::foxhound::run_hook::{
    CRAWL_RUN_HOOK, CrawlRunHookParams, CrawlRunHookResult,
};
use goodfetch_protocol::key_value_store::VALUE_INVALID;
use goodfetch_protocol::page::SessionId;

use crate::delivery::{self, SavedDocument, SingleHookArgs, SingleHookPageContext};
use crate::ephemeral::{
    EphemeralAskDrain, EphemeralHandOver, EphemeralRunArgs, EphemeralSetup, RequestIds,
    SYNTHETIC_LEASE_EPOCH, StartedEphemeral, build_ephemeral_hand_over, decode_saved_response,
    open_handler_replay, prepare_ephemeral_setup, start_ephemeral_run,
};
use crate::serving::Crawls;

static REQUEST_IDS: RequestIds = RequestIds::new("run-hook");

/// The handler of `crawl.run_hook`.
pub(crate) fn handler(crawls: Crawls, tiers: FetchTiers) -> Handler {
    Handler::new(&CRAWL_RUN_HOOK, move |params, context| {
        run_hook(params, context, crawls.clone(), tiers.clone())
    })
}

struct HookStageFlags {
    use_browser: bool,
    browser_before_nav: bool,
    needs_document: bool,
}

fn hook_stage_flags(stage: &CrawlHookStage, effective_tier: &FetchTier) -> HookStageFlags {
    let is_page_stage = matches!(
        stage,
        CrawlHookStage::BeforeNavigation
            | CrawlHookStage::AfterNavigation
            | CrawlHookStage::PageReady
    );
    let use_browser = is_page_stage && *effective_tier == FetchTier::Browser;
    let browser_before_nav = use_browser && *stage == CrawlHookStage::BeforeNavigation;
    let needs_document = matches!(
        stage,
        CrawlHookStage::AfterResponse | CrawlHookStage::AfterNavigation | CrawlHookStage::PageReady
    ) || (*stage == CrawlHookStage::BeforeNavigation && !use_browser);
    HookStageFlags {
        use_browser,
        browser_before_nav,
        needs_document,
    }
}

fn prepare_hook_document(
    params: &CrawlRunHookParams,
    parsed_url: &goodfetch_frontier::Url,
    flags: &HookStageFlags,
    base_replayed: goodfetch_engine::response_recording::Replayed,
) -> Result<
    (
        Option<SavedDocument>,
        goodfetch_engine::response_recording::Replayed,
    ),
    CallError,
> {
    if flags.needs_document {
        if let Some(saved) = &params.response {
            let (status, headers, body) = decode_saved_response(saved)?;
            let attached = if flags.use_browser {
                base_replayed.with_saved_document(parsed_url, status, headers.clone(), body.clone())
            } else {
                base_replayed
            };
            return Ok((
                Some(SavedDocument {
                    parsed_url: parsed_url.clone(),
                    status,
                    headers,
                    body,
                    origin: None,
                }),
                attached,
            ));
        }
        let method = params.method.as_ref().map_or("GET", HttpMethod::as_str);
        let (served, recorded_at) = if flags.use_browser {
            base_replayed.peek(method, parsed_url)?
        } else {
            base_replayed.lookup(method, parsed_url)?
        };
        let origin =
            recorded_at.map(|recorded_at| ResponseOrigin::ResponseRecording { recorded_at });
        return Ok((
            Some(SavedDocument {
                parsed_url: parsed_url.clone(),
                status: served.head.status,
                headers: served.head.headers.clone(),
                body: served.body.clone(),
                origin,
            }),
            base_replayed,
        ));
    }
    if flags.browser_before_nav
        && let Some(saved) = &params.response
    {
        let (status, headers, body) = decode_saved_response(saved)?;
        let overlay = base_replayed.with_saved_document(parsed_url, status, headers, body);
        return Ok((None, overlay));
    }
    Ok((None, base_replayed))
}

struct HookExecution<'a> {
    started: &'a mut StartedEphemeral,
    context: &'a CallContext,
    tiers: &'a FetchTiers,
    setup: &'a EphemeralSetup,
    params: &'a CrawlRunHookParams,
    hook_decl: &'a CrawlHookDeclaration,
    request_id: &'a str,
    attempt_num: u32,
    depth: u32,
    flags: &'a HookStageFlags,
    document: Option<SavedDocument>,
    pushed_record: Option<PushedRecord>,
}

async fn execute_hook_attempt(
    args: HookExecution<'_>,
) -> Result<goodfetch_protocol::foxhound::run_hook::HookEnd, CallError> {
    let run = &args.started.run;
    let opened = &mut args.started.opened;
    let page_context = if args.document.is_some() || args.flags.browser_before_nav {
        let hand_over_secrets = if args.flags.use_browser {
            args.params.secret_headers.clone()
        } else {
            BTreeMap::new()
        };
        let EphemeralHandOver {
            scope,
            http_tier,
            hand_over,
        } = build_ephemeral_hand_over(
            run,
            args.context,
            args.tiers,
            opened,
            &args.setup.settings,
            &args.setup.declared_labels,
            args.params.label.as_str(),
            args.request_id,
            &args.setup.parsed_url,
            hand_over_secrets,
            "crawl.run_hook",
        )
        .await?;
        Some(SingleHookPageContext {
            http_tier,
            hand_over,
            scope,
            document: args.document,
        })
    } else {
        None
    };

    let session_id = SessionId("run-hook-session".to_owned());
    let crawl_request = CrawlRequest {
        id: args.request_id.to_owned(),
        url: args.params.url.clone(),
        label: args.params.label.clone(),
        payload: args.params.payload.clone(),
        depth: args.depth,
        method: args.params.method.clone().unwrap_or_default(),
        headers: args.params.headers.clone(),
        body: args.params.body.clone(),
    };
    let staging = opened.staging.clone();
    let egress = std::sync::Arc::clone(&opened.egress);
    let invariants_ref = opened.invariants.clone();
    let mut ignored_enqueued = Vec::new();
    let mut ignored_seeds = Vec::new();
    let mut asks = EphemeralAskDrain {
        run,
        opened,
        request_id: args.request_id,
        session_id: &session_id,
        enqueued: &mut ignored_enqueued,
        seeds: &mut ignored_seeds,
    };

    delivery::execute_single_hook(
        SingleHookArgs {
            run,
            context: args.context,
            tiers: args.tiers,
            staging: &staging,
            egress: &egress,
            invariants: &invariants_ref,
            resolved: args.setup.settings.resolved(),
            label_settings: &args.setup.label_settings,
            datasets: &args.setup.datasets,
            hook_decl: args.hook_decl,
            crawl_request,
            session_id: session_id.clone(),
            effective_tier: args.setup.effective_tier.clone(),
            choice: args.setup.choice.clone(),
            secret_headers: &args.params.secret_headers,
            previous_error: args.params.previous_error.clone(),
            pushed_record: args.pushed_record,
            attempt_num: args.attempt_num,
            lease_epoch: SYNTHETIC_LEASE_EPOCH,
            page_context,
        },
        &mut asks,
    )
    .await
}

async fn run_hook(
    params: CrawlRunHookParams,
    context: CallContext,
    crawls: Crawls,
    tiers: FetchTiers,
) -> Result<CrawlRunHookResult, CallError> {
    let hook_decl = find_hook(&params)?;
    let label_decl = validate_label(&params, &hook_decl)?;
    let request_id = REQUEST_IDS.resolve(params.request_id.as_deref())?;
    let setup = prepare_ephemeral_setup(
        &context,
        &params.url,
        &params.labels,
        &params.datasets,
        Some(&params.hooks),
        &params.label,
        label_decl,
        params.payload.as_ref(),
        params.tier.as_ref(),
        &params.settings,
    )
    .await?;

    let pushed_record = validate_record_stage(&params, &hook_decl)?;
    let base_replayed = open_handler_replay(
        params.recording.as_ref(),
        params.recording_bytes.as_deref(),
        setup.settings.resolved(),
        &context,
    )
    .await?;
    let flags = hook_stage_flags(&hook_decl.stage, &setup.effective_tier);
    let (document, attached_replay) =
        prepare_hook_document(&params, &setup.parsed_url, &flags, base_replayed)?;

    let attempt_num = params.attempt.unwrap_or(1).max(1);
    let depth = params.depth.unwrap_or(0);
    let empty_effects = BTreeMap::new();
    let mut started = start_ephemeral_run(EphemeralRunArgs {
        context: &context,
        crawls: &crawls,
        settings: &setup.settings,
        labels: &params.labels,
        datasets: &setup.datasets,
        invariants: &setup.invariants,
        request_id: &request_id,
        url: &params.url,
        parsed_url: &setup.parsed_url,
        label: &params.label,
        attempt_num,
        depth,
        effects: &empty_effects,
        attached_replay,
        operation: "crawl.run_hook",
    })
    .await?;

    let outcome = execute_hook_attempt(HookExecution {
        started: &mut started,
        context: &context,
        tiers: &tiers,
        setup: &setup,
        params: &params,
        hook_decl: &hook_decl,
        request_id: &request_id,
        attempt_num,
        depth,
        flags: &flags,
        document,
        pushed_record,
    })
    .await;

    let run_id = started.run_id.clone();
    started.run_guard.close().await;

    let ended = outcome?;
    let usage = context
        .runs()
        .report(run_id)
        .await
        .map(|report| report.usage)
        .unwrap_or_default();
    Ok(CrawlRunHookResult {
        ended,
        stage: hook_decl.stage,
        tier: setup.effective_tier,
        usage,
    })
}

fn find_hook(params: &CrawlRunHookParams) -> Result<CrawlHookDeclaration, CallError> {
    params
        .hooks
        .iter()
        .find(|declared| declared.name == params.hook)
        .cloned()
        .ok_or_else(|| {
            let closest = closest_hook_name(
                &params.hook,
                params.hooks.iter().map(|declared| declared.name.as_str()),
            )
            .map(str::to_owned);
            let message = match closest.as_deref() {
                Some(suggestion) => format!(
                    "The crawl holds no Hook named `{}`; did you mean `{suggestion}`?",
                    params.hook
                ),
                None => format!(
                    "The crawl holds no Hook named `{}` (the crawl declares no Hooks).",
                    params.hook
                ),
            };
            CallError::new(
                &HOOK_UNKNOWN,
                message,
                &HookUnknownDetails {
                    hook: params.hook.clone(),
                    closest,
                },
            )
        })
}

fn validate_label<'a>(
    params: &'a CrawlRunHookParams,
    hook_decl: &CrawlHookDeclaration,
) -> Result<&'a goodfetch_protocol::foxhound::crawl::LabelDeclaration, CallError> {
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
    if let Some(scoped) = &hook_decl.labels
        && !scoped.iter().any(|name| name == &params.label)
    {
        return Err(CallError::new(
            &VALUE_INVALID,
            format!(
                "Hook `{}` is scoped to Labels {:?}, not `{}`.",
                hook_decl.name, scoped, params.label
            ),
            &serde_json::json!({
                "field": "label",
                "hook": &hook_decl.name,
                "label": &params.label,
            }),
        ));
    }
    Ok(label_decl)
}

fn validate_record_stage(
    params: &CrawlRunHookParams,
    hook_decl: &CrawlHookDeclaration,
) -> Result<Option<PushedRecord>, CallError> {
    if hook_decl.stage != CrawlHookStage::BeforeRecordCommit {
        return Ok(None);
    }
    let dataset_name = params.dataset.as_deref().ok_or_else(|| {
        CallError::new(
            &VALUE_INVALID,
            format!(
                "Hook `{}` runs at `before_record_commit` and requires `dataset`.",
                hook_decl.name
            ),
            &serde_json::json!({ "field": "dataset", "hook": &hook_decl.name }),
        )
    })?;
    if !params.datasets.contains_key(dataset_name) {
        return Err(CallError::new(
            &DATASET_UNKNOWN,
            format!("The crawl declares no Dataset `{dataset_name}`."),
            &DatasetUnknownDetails {
                dataset: dataset_name.to_owned(),
                declared: params.datasets.keys().cloned().collect(),
            },
        ));
    }
    if let Some(scoped) = &hook_decl.datasets
        && !scoped.iter().any(|name| name == dataset_name)
    {
        return Err(CallError::new(
            &VALUE_INVALID,
            format!(
                "Hook `{}` is scoped to Datasets {:?}, not `{dataset_name}`.",
                hook_decl.name, scoped
            ),
            &serde_json::json!({
                "field": "dataset",
                "hook": &hook_decl.name,
                "dataset": dataset_name,
            }),
        ));
    }
    let record_data = params.record.clone().ok_or_else(|| {
        CallError::new(
            &VALUE_INVALID,
            format!(
                "Hook `{}` runs at `before_record_commit` and requires `record`.",
                hook_decl.name
            ),
            &serde_json::json!({ "field": "record", "hook": &hook_decl.name }),
        )
    })?;
    Ok(Some(PushedRecord {
        dataset: dataset_name.to_owned(),
        data: record_data,
    }))
}
