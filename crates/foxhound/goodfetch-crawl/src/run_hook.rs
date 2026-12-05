//! Single-Hook test execution (`crawl.run_hook`, ADRs 0104 and 0105): runs one
//! of a crawl's Hooks in code by name in an ephemeral Run, building its stage
//! context from the input (request fields, `tier`, `previous_error`,
//! `response`, `recording`, and `dataset` with `record` for the Record stage),
//! and returning how the Hook ended (`answered` with its change, `skipped`,
//! `retry_requested`, `dropped`, `rejected`, `blocked`, or `failed`). An
//! unknown Hook name fails with `hook_unknown` naming the closest.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use goodfetch_dataset::Datasets;
use goodfetch_engine::client::ClientRequestError;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::{CallContext, CallError, Handler};
use goodfetch_fetch_tier::{FetchTiers, HeldPlace, LabelSettings, PooledSession, TierChoice};
use goodfetch_frontier::Url;
use goodfetch_protocol::foxhound::crawl::{
    CrawlRequest, LABEL_UNKNOWN, LabelUnknownDetails, PushedRecord,
};
use goodfetch_protocol::foxhound::dataset::{DATASET_UNKNOWN, DatasetUnknownDetails};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::hook::{
    CRAWL_HOOK_HANDLE, CrawlHookDeclaration, CrawlHookEnding, CrawlHookHandleParams,
    CrawlHookHandled, CrawlHookStage, HOOK_UNKNOWN, HookUnknownDetails, closest_hook_name,
};
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::foxhound::provenance::ResponseOrigin;
use goodfetch_protocol::foxhound::run_handler::AttemptEndError;
use goodfetch_protocol::foxhound::run_hook::{
    CRAWL_RUN_HOOK, CrawlRunHookParams, CrawlRunHookResult, HookEnd,
};
use goodfetch_protocol::hook::HOOK_FAILED;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::key_value_store::VALUE_INVALID;
use goodfetch_protocol::page::{PageId, PageResponse, SessionId};
use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_HOOK};
use serde_json::Map;

use crate::crawl_run::CrawlRun;
use crate::delivery::{
    AttemptFailure, hook_raised_failure, invalid_hook_change_failure, unexpected_ending_failure,
    validate_before_request_headers,
};
use crate::run_handler::{
    EphemeralHandOver, EphemeralSetup, PageGuard, SYNTHETIC_LEASE_EPOCH, StartedEphemeral,
    build_ephemeral_hand_over, decode_saved_response, open_handler_replay, prepare_ephemeral_setup,
    start_ephemeral_run,
};
use crate::serving::{Crawls, Opened};

#[expect(
    clippy::disallowed_types,
    reason = "const static monotonic fallback request ID counter is outside loom"
)]
static NEXT_HOOK_REQUEST_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

type DocParts = (u16, Vec<(String, String)>, Bytes, Option<ResponseOrigin>);

/// The handler of `crawl.run_hook`.
pub(crate) fn handler(crawls: Crawls, tiers: FetchTiers) -> Handler {
    Handler::new(&CRAWL_RUN_HOOK, move |params, context| {
        run_hook(params, context, crawls.clone(), tiers.clone())
    })
}

#[expect(
    clippy::too_many_lines,
    reason = "single-Hook test orchestrator keeping validation, ephemeral Run setup, stage execution, and guaranteed cleanup together"
)]
async fn run_hook(
    params: CrawlRunHookParams,
    context: CallContext,
    crawls: Crawls,
    tiers: FetchTiers,
) -> Result<CrawlRunHookResult, CallError> {
    let hook_decl = find_hook(&params)?;
    let label_decl = validate_label(&params, &hook_decl)?;
    let request_id = resolve_request_id(params.request_id.as_deref())?;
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

    let pushed_record = validate_record_stage(&params, &hook_decl)?;
    let base_replayed = open_handler_replay(
        params.recording.as_ref(),
        params.recording_bytes.as_deref(),
        settings.resolved(),
        &context,
    )
    .await?;

    let needs_document = matches!(
        hook_decl.stage,
        CrawlHookStage::AfterResponse
            | CrawlHookStage::BeforeNavigation
            | CrawlHookStage::AfterNavigation
            | CrawlHookStage::PageReady
    );
    let is_page_stage = matches!(
        hook_decl.stage,
        CrawlHookStage::BeforeNavigation
            | CrawlHookStage::AfterNavigation
            | CrawlHookStage::PageReady
    );
    let use_browser = is_page_stage && effective_tier == FetchTier::Browser;

    let (doc_parts, attached_replay) = if needs_document {
        if let Some(saved) = &params.response {
            let (status, headers, body) = decode_saved_response(saved)?;
            let overlay = base_replayed.with_saved_document(
                &parsed_url,
                status,
                headers.clone(),
                body.clone(),
            );
            (
                Some((status, headers, body, None)),
                if use_browser { overlay } else { base_replayed },
            )
        } else {
            let (served, recorded_at) = if use_browser {
                base_replayed.peek("GET", &parsed_url)?
            } else {
                base_replayed.lookup("GET", &parsed_url)?
            };
            let origin =
                recorded_at.map(|recorded_at| ResponseOrigin::ResponseRecording { recorded_at });
            (
                Some((
                    served.head.status,
                    served.head.headers.clone(),
                    served.body.clone(),
                    origin,
                )),
                base_replayed,
            )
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
    } = start_ephemeral_run(
        &context,
        &crawls,
        &settings,
        &params.labels,
        &datasets,
        &invariants,
        &request_id,
        &params.url,
        &parsed_url,
        &params.label,
        (attempt_num, depth),
        &empty_effects,
        attached_replay,
        "crawl.run_hook",
    )
    .await?;

    let hook_deadline = hook_deadline_for(&params.label, &params.labels, settings.resolved());
    let outcome = execute_hook(
        &run,
        &context,
        &tiers,
        &mut opened,
        &settings,
        &label_settings,
        &datasets,
        &hook_decl,
        &params,
        &request_id,
        parsed_url,
        (effective_tier.clone(), choice),
        doc_parts,
        pushed_record,
        (attempt_num, depth),
        hook_deadline,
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

fn resolve_request_id(request_id: Option<&str>) -> Result<String, CallError> {
    match request_id {
        Some("") => Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "`request_id` must not be empty",
        )),
        Some(id) => Ok(id.to_owned()),
        None => Ok(format!(
            "run-hook-{}",
            NEXT_HOOK_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
        )),
    }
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

fn hook_deadline_for(
    label: &str,
    labels: &BTreeMap<String, goodfetch_protocol::foxhound::crawl::LabelDeclaration>,
    resolved: &goodfetch_engine::settings::Resolved,
) -> Option<Deadline> {
    if let Some(millis) = labels
        .get(label)
        .and_then(|decl| decl.settings.get(TIMEOUT_HOOK.name))
        .and_then(serde_json::Value::as_u64)
    {
        return Some(Deadline::given(&TIMEOUT_HOOK, millis, SettingsLayer::Run));
    }
    Deadline::of(resolved, &TIMEOUT_HOOK)
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "single-Hook executor keeping stage document setup, crawl_hook.handle dispatch, and answer validation together"
)]
async fn execute_hook(
    run: &Arc<CrawlRun>,
    context: &CallContext,
    tiers: &FetchTiers,
    opened: &mut Opened,
    settings: &RunSettings,
    label_settings: &LabelSettings,
    datasets: &Datasets,
    hook_decl: &CrawlHookDeclaration,
    params: &CrawlRunHookParams,
    request_id: &str,
    parsed_url: Url,
    (effective_tier, choice): (FetchTier, TierChoice),
    doc_parts: Option<DocParts>,
    pushed_record: Option<PushedRecord>,
    (attempt_num, depth): (u32, u32),
    hook_deadline: Option<Deadline>,
) -> Result<HookEnd, CallError> {
    let run_id = run.identity().id().clone();
    let label = params.label.as_str();
    let session_id = SessionId("run-hook-session".to_owned());
    let crawl_request = CrawlRequest {
        id: request_id.to_owned(),
        url: params.url.clone(),
        label: params.label.clone(),
        payload: params.payload.clone(),
        depth,
        method: params.method.clone().unwrap_or_default(),
        headers: params.headers.clone(),
        body: params.body.clone(),
    };

    let is_page_stage = matches!(
        hook_decl.stage,
        CrawlHookStage::BeforeNavigation
            | CrawlHookStage::AfterNavigation
            | CrawlHookStage::PageReady
    );
    let use_browser = is_page_stage && effective_tier == FetchTier::Browser;

    let mut page_guard: Option<PageGuard> = None;
    let mut response_for_hook: Option<PageResponse> = None;
    let mut page_id_for_hook: Option<PageId> = None;
    let _attempt_pages_hold;

    if let Some((doc_status, doc_headers, doc_body, doc_origin)) = doc_parts {
        let EphemeralHandOver {
            http_tier,
            hand_over,
            handle_statuses: _,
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
            "crawl.run_hook",
        )
        .await?;
        _attempt_pages_hold = Some(tiers.attempt_pages(Arc::clone(&hand_over)));

        let (page_id, response, is_browser) = if use_browser {
            let pooled = PooledSession {
                id: session_id.clone(),
                source: None,
                address_ordinal: None,
                proxy_kind: None,
                place: HeldPlace::default(),
                local_cdp: None,
            };
            let (page_id, navigated) = match tiers
                .browser(&hand_over, &pooled, &crawl_request, context)
                .await
            {
                Ok(opened_page) => opened_page,
                Err(error) => {
                    let _ = tiers.retire_browser(&run_id, &session_id, context).await;
                    return Err(error);
                }
            };
            (page_id, navigated.response, true)
        } else {
            let page_id = run
                .serve_saved(
                    tiers,
                    &http_tier,
                    &choice,
                    &hand_over,
                    parsed_url.clone(),
                    doc_status,
                    doc_headers,
                    doc_body,
                    doc_origin,
                )
                .await
                .map_err(|stop| {
                    CallError::protocol(
                        ProtocolFailure::InternalError,
                        format!("crawl.run_hook failed to serve saved document: {stop:?}"),
                    )
                })?;
            let response = tiers.facts(&page_id).and_then(|facts| facts.response);
            (page_id, response, false)
        };

        opened.staging.set_active_page(
            request_id,
            SYNTHETIC_LEASE_EPOCH,
            page_id.clone(),
            effective_tier.clone(),
            params.label.clone(),
            false,
        );
        if hook_decl.stage == CrawlHookStage::AfterResponse {
            response_for_hook = response;
        }
        page_id_for_hook = Some(page_id.clone());
        page_guard = Some(PageGuard {
            tiers: tiers.clone(),
            staging: opened.staging.clone(),
            request_id: request_id.to_owned(),
            lease_epoch: SYNTHETIC_LEASE_EPOCH,
            run_id: run_id.clone(),
            session_id,
            page_id,
            is_browser,
            context: context.clone(),
            disarmed: false,
        });
    }

    let handle_params = CrawlHookHandleParams {
        run_id: run_id.clone(),
        hook: hook_decl.name.clone(),
        stage: hook_decl.stage.clone(),
        crawl_request: crawl_request.clone(),
        attempt: attempt_num,
        lease_epoch: SYNTHETIC_LEASE_EPOCH,
        record: pushed_record.clone(),
        secret_headers: params.secret_headers.clone(),
        tier: Some(effective_tier),
        previous_error: if hook_decl.stage == CrawlHookStage::BeforeRequest {
            params.previous_error.clone()
        } else {
            None
        },
        response: response_for_hook,
        page_id: page_id_for_hook,
    };

    let clock = run.identity().clock();
    let call_result = match context
        .client()
        .send::<CrawlHookHandled>(&CRAWL_HOOK_HANDLE, &handle_params)
        .await
    {
        Ok(mut sent) => {
            let outcome = if let Some(deadline) = hook_deadline {
                deadline
                    .within(&clock, hook_decl.stage.waited_for(), sent.answer())
                    .await
            } else {
                Ok(sent.answer().await)
            };
            match outcome {
                Ok(answer) => Ok(classify_hook_answer(
                    run,
                    opened,
                    datasets,
                    hook_decl,
                    &crawl_request,
                    &params.secret_headers,
                    pushed_record.as_ref(),
                    answer,
                )
                .await),
                Err(exceeded) => {
                    sent.cancel().await;
                    Ok(HookEnd::Failed {
                        error: AttemptEndError {
                            code: exceeded.code().to_owned(),
                            message: exceeded.message().to_owned(),
                            retryable: exceeded.retryable(),
                            details: exceeded.details().cloned().unwrap_or_default(),
                        },
                    })
                }
            }
        }
        Err(error) => Err(CallError::protocol(
            ProtocolFailure::InternalError,
            format!("crawl.run_hook failed to send crawl_hook.handle: {error}"),
        )),
    };

    if let Some(guard) = page_guard {
        guard.close().await;
    }

    call_result
}

#[expect(
    clippy::too_many_arguments,
    reason = "single classifier mapping crawl_hook.handle response into HookEnd with canonical validation"
)]
async fn classify_hook_answer(
    run: &Arc<CrawlRun>,
    opened: &Opened,
    datasets: &Datasets,
    hook_decl: &CrawlHookDeclaration,
    crawl_request: &CrawlRequest,
    initial_secret_headers: &BTreeMap<String, goodfetch_protocol::page::request::SecretHeader>,
    pushed_record: Option<&PushedRecord>,
    answer: Result<CrawlHookHandled, ClientRequestError>,
) -> HookEnd {
    let label = crawl_request.label.as_str();
    let handled = match answer {
        Ok(handled) => handled,
        Err(ClientRequestError::Failed {
            code,
            retryable,
            message,
            details,
        }) => {
            let failure = hook_raised_failure(
                &hook_decl.stage,
                (&hook_decl.name, label),
                (code, retryable),
                &message,
                &details,
            );
            return failure_to_hook_end(failure);
        }
        Err(ClientRequestError::Malformed(message)) => {
            let failure = hook_raised_failure(
                &hook_decl.stage,
                (&hook_decl.name, label),
                (HOOK_FAILED.name.to_owned(), true),
                &message,
                &Map::new(),
            );
            return failure_to_hook_end(failure);
        }
        Err(other) => {
            let failure = hook_raised_failure(
                &hook_decl.stage,
                (&hook_decl.name, label),
                (HOOK_FAILED.name.to_owned(), false),
                &other.to_string(),
                &Map::new(),
            );
            return failure_to_hook_end(failure);
        }
    };

    if let Some(ending) = handled.ending {
        return classify_hook_ending(hook_decl, label, ending);
    }

    classify_hook_change(
        run,
        opened,
        datasets,
        hook_decl,
        crawl_request,
        initial_secret_headers,
        pushed_record,
        handled,
    )
    .await
}

fn classify_hook_ending(
    hook_decl: &CrawlHookDeclaration,
    label: &str,
    ending: CrawlHookEnding,
) -> HookEnd {
    match (&hook_decl.stage, ending) {
        (CrawlHookStage::BeforeRequest, CrawlHookEnding::Skip { message }) => HookEnd::Skipped {
            reason: SkipReason::Hook,
            message: Some(message),
        },
        (CrawlHookStage::AfterResponse, CrawlHookEnding::Block { cause, message }) => {
            HookEnd::Blocked { cause, message }
        }
        (CrawlHookStage::AfterResponse, CrawlHookEnding::Retry { message }) => {
            HookEnd::RetryRequested {
                message: Some(message),
            }
        }
        (CrawlHookStage::BeforeRecordCommit, CrawlHookEnding::Drop { reason }) => {
            HookEnd::Dropped { reason }
        }
        (CrawlHookStage::BeforeRecordCommit, CrawlHookEnding::Reject { reason }) => {
            HookEnd::Rejected { reason }
        }
        (_, other) => failure_to_hook_end(unexpected_ending_failure(hook_decl, label, &other)),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "stage-specific validator mapping CrawlHookHandled into HookEnd"
)]
async fn classify_hook_change(
    run: &Arc<CrawlRun>,
    opened: &Opened,
    datasets: &Datasets,
    hook_decl: &CrawlHookDeclaration,
    crawl_request: &CrawlRequest,
    initial_secret_headers: &BTreeMap<String, goodfetch_protocol::page::request::SecretHeader>,
    pushed_record: Option<&PushedRecord>,
    handled: CrawlHookHandled,
) -> HookEnd {
    let label = crawl_request.label.as_str();
    match hook_decl.stage {
        CrawlHookStage::BeforeRequest => {
            if let Some(raw_url) = handled.url.as_deref()
                && let Some(early) =
                    check_rewritten_url(run, opened, hook_decl, label, raw_url).await
            {
                return early;
            }
            let mut plain = crawl_request.headers.clone();
            let mut secret = initial_secret_headers.clone();
            if let Err(failure) = validate_before_request_headers(
                hook_decl,
                label,
                handled.clone(),
                &mut plain,
                &mut secret,
            ) {
                return failure_to_hook_end(*failure);
            }
            HookEnd::Answered {
                url: handled.url,
                headers: handled.headers,
                secret_headers: handled.secret_headers,
                body: None,
                record: None,
            }
        }
        CrawlHookStage::AfterResponse => HookEnd::Answered {
            url: None,
            headers: None,
            secret_headers: None,
            body: handled.body,
            record: None,
        },
        CrawlHookStage::BeforeRecordCommit => {
            if let Some(replacement) = handled.record
                && let Some(pushed) = pushed_record
            {
                let work = run.identity().metrics().counted_work();
                match datasets.check_hook_record(
                    &pushed.dataset,
                    replacement,
                    &hook_decl.name,
                    work,
                ) {
                    Ok(valid) => HookEnd::Answered {
                        url: None,
                        headers: None,
                        secret_headers: None,
                        body: None,
                        record: Some(valid.value()),
                    },
                    Err(rejection) => HookEnd::Rejected {
                        reason: rejection.reason().to_owned(),
                    },
                }
            } else {
                HookEnd::Answered {
                    url: None,
                    headers: None,
                    secret_headers: None,
                    body: None,
                    record: None,
                }
            }
        }
        _ => HookEnd::Answered {
            url: None,
            headers: None,
            secret_headers: None,
            body: None,
            record: None,
        },
    }
}

async fn check_rewritten_url(
    run: &Arc<CrawlRun>,
    opened: &Opened,
    hook_decl: &CrawlHookDeclaration,
    label: &str,
    raw: &str,
) -> Option<HookEnd> {
    let Ok(parsed) = Url::parse(raw) else {
        return Some(failure_to_hook_end(invalid_hook_change_failure(
            hook_decl,
            label,
            &format!("The rewritten URL `{raw}` is not a valid absolute URL."),
        )));
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return Some(failure_to_hook_end(invalid_hook_change_failure(
            hook_decl,
            label,
            &format!(
                "The rewritten URL `{raw}` uses scheme `{}`, which a crawl cannot fetch.",
                parsed.scheme()
            ),
        )));
    }
    let frontier = opened.invariants.shared_frontier();
    let egress = Arc::clone(&opened.egress);
    let check_url = parsed.clone();
    let refused = run
        .state()
        .read(move |conn| frontier.admit_rewrite(conn, &egress, &check_url))
        .await
        .unwrap_or(Some(SkipReason::DomainPolicy));
    refused.map(|reason| HookEnd::Skipped {
        reason,
        message: None,
    })
}

fn failure_to_hook_end(failure: AttemptFailure) -> HookEnd {
    HookEnd::Failed {
        error: AttemptEndError {
            code: failure.code,
            message: failure.message,
            retryable: failure.retryable,
            details: failure.details,
        },
    }
}
