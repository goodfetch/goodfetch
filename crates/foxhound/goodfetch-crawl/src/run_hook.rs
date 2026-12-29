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

async fn run_hook(
    params: CrawlRunHookParams,
    context: CallContext,
    crawls: Crawls,
    tiers: FetchTiers,
) -> Result<CrawlRunHookResult, CallError> {
    let hook_decl = find_hook(&params)?;
    let label_decl = validate_label(&params, &hook_decl)?;
    let request_id = REQUEST_IDS.resolve(params.request_id.as_deref())?;
    let EphemeralSetup {
        parsed_url,
        settings,
        label_settings,
        declared_labels,
        datasets,
        invariants,
        effective_tier,
        choice,
    } = prepare_ephemeral_setup(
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
        settings.resolved(),
        &context,
    )
    .await?;

    let is_page_stage = matches!(
        hook_decl.stage,
        CrawlHookStage::BeforeNavigation
            | CrawlHookStage::AfterNavigation
            | CrawlHookStage::PageReady
    );
    let use_browser = is_page_stage && effective_tier == FetchTier::Browser;
    let browser_before_nav = use_browser && hook_decl.stage == CrawlHookStage::BeforeNavigation;
    let needs_document = matches!(
        hook_decl.stage,
        CrawlHookStage::AfterResponse | CrawlHookStage::AfterNavigation | CrawlHookStage::PageReady
    ) || (hook_decl.stage == CrawlHookStage::BeforeNavigation && !use_browser);

    let (document, attached_replay) = if needs_document {
        if let Some(saved) = &params.response {
            let (status, headers, body) = decode_saved_response(saved)?;
            let overlay = base_replayed.with_saved_document(
                &parsed_url,
                status,
                headers.clone(),
                body.clone(),
            );
            (
                Some(SavedDocument {
                    parsed_url: parsed_url.clone(),
                    status,
                    headers,
                    body,
                    origin: None,
                }),
                if use_browser { overlay } else { base_replayed },
            )
        } else {
            let method = params.method.as_ref().map_or("GET", HttpMethod::as_str);
            let (served, recorded_at) = if use_browser {
                base_replayed.peek(method, &parsed_url)?
            } else {
                base_replayed.lookup(method, &parsed_url)?
            };
            let origin =
                recorded_at.map(|recorded_at| ResponseOrigin::ResponseRecording { recorded_at });
            (
                Some(SavedDocument {
                    parsed_url: parsed_url.clone(),
                    status: served.head.status,
                    headers: served.head.headers.clone(),
                    body: served.body.clone(),
                    origin,
                }),
                base_replayed,
            )
        }
    } else if browser_before_nav {
        if let Some(saved) = &params.response {
            let (status, headers, body) = decode_saved_response(saved)?;
            let overlay = base_replayed.with_saved_document(&parsed_url, status, headers, body);
            (None, overlay)
        } else {
            (None, base_replayed)
        }
    } else {
        (None, base_replayed)
    };

    let attempt_num = params.attempt.unwrap_or(1).max(1);
    let depth = params.depth.unwrap_or(0);
    let empty_effects = BTreeMap::new();
    let StartedEphemeral {
        run_id,
        send_window: _,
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
        effects: &empty_effects,
        attached_replay,
        operation: "crawl.run_hook",
    })
    .await?;

    let page_context = if document.is_some() || browser_before_nav {
        let hand_over_secrets = if use_browser {
            params.secret_headers.clone()
        } else {
            BTreeMap::new()
        };
        let EphemeralHandOver {
            scope,
            http_tier,
            hand_over,
            handle_statuses: _,
        } = build_ephemeral_hand_over(
            &run,
            &context,
            &tiers,
            &opened,
            &settings,
            &declared_labels,
            params.label.as_str(),
            &request_id,
            &parsed_url,
            hand_over_secrets,
            "crawl.run_hook",
        )
        .await?;
        Some(SingleHookPageContext {
            http_tier,
            hand_over,
            scope,
            document,
        })
    } else {
        None
    };

    let session_id = SessionId("run-hook-session".to_owned());
    let crawl_request = CrawlRequest {
        id: request_id.clone(),
        url: params.url.clone(),
        label: params.label.clone(),
        payload: params.payload.clone(),
        depth,
        method: params.method.clone().unwrap_or_default(),
        headers: params.headers.clone(),
        body: params.body.clone(),
    };

    let staging = opened.staging.clone();
    let egress = std::sync::Arc::clone(&opened.egress);
    let invariants_ref = opened.invariants.clone();
    let mut ignored_enqueued = Vec::new();
    let mut ignored_seeds = Vec::new();
    let mut asks = EphemeralAskDrain {
        run: &run,
        opened: &mut opened,
        request_id: &request_id,
        session_id: &session_id,
        enqueued: &mut ignored_enqueued,
        seeds: &mut ignored_seeds,
    };

    let outcome = delivery::execute_single_hook(
        SingleHookArgs {
            run: &run,
            context: &context,
            tiers: &tiers,
            staging: &staging,
            egress: &egress,
            invariants: &invariants_ref,
            resolved: settings.resolved(),
            label_settings: &label_settings,
            datasets: &datasets,
            hook_decl: &hook_decl,
            crawl_request,
            session_id: session_id.clone(),
            effective_tier: effective_tier.clone(),
            choice,
            secret_headers: &params.secret_headers,
            previous_error: params.previous_error,
            pushed_record,
            attempt_num,
            lease_epoch: SYNTHETIC_LEASE_EPOCH,
            page_context,
        },
        &mut asks,
    )
    .await;

    run_guard.close().await;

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
        tier: effective_tier,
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
