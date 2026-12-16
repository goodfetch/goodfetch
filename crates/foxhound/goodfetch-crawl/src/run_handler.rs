//! Single-handler test execution (`crawl.run_handler`, ADR 0105): runs one
//! Label's handler as the crawl wired it on a saved document or Response
//! recording in a Run of its own, with one attempt, no Frontier, no Hooks, no
//! commit, and no fetch (so neither robots.txt nor Politeness applies, while
//! ADR 0093's status rules and Label tier rules do), and returns how the
//! attempt ended together with every Record, enqueue, seed, Key-value store
//! write, Effect and Usage it staged, kept even when it ended early.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use bytes::Bytes;
use data_encoding::BASE64;
use goodfetch_engine::client::{ClientRequestError, Sent};
use goodfetch_engine::runs::RunSendWindow;
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::staging::StagedWrite;
use goodfetch_engine::{CallContext, CallError, Handler};
use goodfetch_fetch_tier::{FetchTiers, HeldPlace, LabelSettings, PooledSession, Stop, TierChoice};
use goodfetch_frontier::Url;
use goodfetch_protocol::browser_cache::ARTIFACT_UNAVAILABLE_OFFLINE;
use goodfetch_protocol::connection::{CALL_CANCELLED, CLOSED};
use goodfetch_protocol::egress::EGRESS_REFUSED;
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::crawl::{
    CRAWL_REQUEST_HANDLE, CrawlRequest, CrawlRequestHandleParams, CrawlRequestHandled,
    HANDLER_FAILED, LABEL_UNKNOWN, LabelUnknownDetails, RETRY_REQUESTED,
};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::frontier::HttpMethod;
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::foxhound::provenance::ResponseOrigin;
use goodfetch_protocol::foxhound::run_handler::{
    AttemptEffect, AttemptEnd, AttemptEndError, CRAWL_RUN_HANDLER, CrawlRunHandlerParams,
    CrawlRunHandlerResult, StagedEnqueue, StagedKeyValueWrite, StagedSeed,
};
use goodfetch_protocol::foxhound::session_pool::{ProxyTier, ServingSession};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::{
    BLOCKED, CHALLENGE_UNSOLVED, PageId, PageResponse, SITE_PREFERENCES_REFUSED, SessionId,
};
use goodfetch_protocol::run::{RECORDING_INVALID, RESPONSE_NOT_RECORDED, RunUsage};
use serde_json::{Map, Value};

use crate::crawl_run::CrawlRun;
use crate::delivery;
use crate::ephemeral::{
    EphemeralHandOver, EphemeralRunArgs, EphemeralSetup, PageGuard, RequestIds,
    SYNTHETIC_LEASE_EPOCH, StartedEphemeral, build_ephemeral_hand_over, decode_saved_response,
    handle_ask, open_handler_replay, prepare_ephemeral_setup, start_ephemeral_run,
};
use crate::serving::{Crawls, Opened};

static REQUEST_IDS: RequestIds = RequestIds::new("run-handler");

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

    let request_id = REQUEST_IDS.resolve(params.request_id.as_deref())?;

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
