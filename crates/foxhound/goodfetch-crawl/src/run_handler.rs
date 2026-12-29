//! Single-handler test execution (`crawl.run_handler`, ADR 0105): thin adapter
//! over shared Crawl preflight, canonical `HandOver`, and
//! `delivery::execute_single_handler`. Runs one Label's handler on a saved
//! document or Response recording in an ephemeral Run with one attempt, no
//! Frontier commit, and no live fetch, returning how the attempt ended
//! together with every Record, enqueue, seed, Key-value store write, Effect,
//! and Usage it staged, kept even when it ended early.

use std::collections::BTreeMap;
use std::sync::Arc;

use data_encoding::BASE64;
use goodfetch_engine::runs::RunSendWindow;
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::staging::StagedWrite;
use goodfetch_engine::{CallContext, CallError, Handler};
use goodfetch_fetch_tier::{FetchTiers, TierChoice};
use goodfetch_protocol::foxhound::crawl::{CrawlRequest, LABEL_UNKNOWN, LabelUnknownDetails};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::frontier::HttpMethod;
use goodfetch_protocol::foxhound::provenance::ResponseOrigin;
use goodfetch_protocol::foxhound::run_handler::{
    AttemptEffect, CRAWL_RUN_HANDLER, CrawlRunHandlerParams, CrawlRunHandlerResult, StagedEnqueue,
    StagedKeyValueWrite, StagedSeed,
};
use goodfetch_protocol::foxhound::session_pool::{ProxyTier, ServingSession};
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::run::RunUsage;
use serde_json::Value;

use crate::crawl_run::CrawlRun;
use crate::delivery::{self, SavedDocument, SingleHandlerArgs};
use crate::ephemeral::{
    EphemeralAskDrain, EphemeralHandOver, EphemeralRunArgs, EphemeralSetup, RequestIds,
    SYNTHETIC_LEASE_EPOCH, StartedEphemeral, build_ephemeral_hand_over, decode_saved_response,
    open_handler_replay, prepare_ephemeral_setup, start_ephemeral_run,
};
use crate::labels;
use crate::serving::{Crawls, Opened};

static REQUEST_IDS: RequestIds = RequestIds::new("run-handler");

/// The handler of `crawl.run_handler`.
pub(crate) fn handler(crawls: Crawls, tiers: FetchTiers) -> Handler {
    Handler::new(&CRAWL_RUN_HANDLER, move |params, context| {
        run_handler(params, context, crawls.clone(), tiers.clone())
    })
}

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
        label_settings: _,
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
        None,
        &params.label,
        label_decl,
        params.payload.as_ref(),
        params.tier.as_ref(),
        &params.settings,
    )
    .await?;

    let base_replayed = open_handler_replay(
        params.recording.as_ref(),
        params.recording_bytes.as_deref(),
        settings.resolved(),
        &context,
    )
    .await?;

    let (document, browser_replayed) = if let Some(saved) = &params.response {
        let (status, headers, body) = decode_saved_response(saved)?;
        let overlay =
            base_replayed.with_saved_document(&parsed_url, status, headers.clone(), body.clone());
        (
            SavedDocument {
                parsed_url: parsed_url.clone(),
                status,
                headers,
                body,
                origin: None,
            },
            overlay,
        )
    } else if effective_tier == FetchTier::Browser {
        let (served, recorded_at) = base_replayed.peek("GET", &parsed_url)?;
        let origin =
            recorded_at.map(|recorded_at| ResponseOrigin::ResponseRecording { recorded_at });
        (
            SavedDocument {
                parsed_url: parsed_url.clone(),
                status: served.head.status,
                headers: served.head.headers.clone(),
                body: served.body.clone(),
                origin,
            },
            base_replayed.clone(),
        )
    } else {
        let (served, recorded_at) = base_replayed.lookup("GET", &parsed_url)?;
        let origin =
            recorded_at.map(|recorded_at| ResponseOrigin::ResponseRecording { recorded_at });
        (
            SavedDocument {
                parsed_url: parsed_url.clone(),
                status: served.head.status,
                headers: served.head.headers.clone(),
                body: served.body.clone(),
                origin,
            },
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
        declared_labels: &declared_labels,
        params: &params,
        request_id: &request_id,
        effective_tier,
        choice,
        document,
        attempt_num,
        depth,
    })
    .await;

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
    declared_labels: &'a labels::Declared,
    params: &'a CrawlRunHandlerParams,
    request_id: &'a str,
    effective_tier: FetchTier,
    choice: TierChoice,
    document: SavedDocument,
    attempt_num: u32,
    depth: u32,
}

async fn execute_attempt(args: AttemptExecution<'_>) -> Result<CrawlRunHandlerResult, CallError> {
    let AttemptExecution {
        run,
        send_window,
        context,
        tiers,
        opened,
        settings,
        declared_labels,
        params,
        request_id,
        effective_tier,
        choice,
        document,
        attempt_num,
        depth,
    } = args;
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
        declared_labels,
        params.label.as_str(),
        request_id,
        &document.parsed_url,
        BTreeMap::new(),
        "crawl.run_handler",
    )
    .await?;

    let staging = opened.staging.clone();
    let mut enqueued_log: Vec<StagedEnqueue> = Vec::new();
    let mut seeds_log: Vec<StagedSeed> = Vec::new();
    let mut asks = EphemeralAskDrain {
        run,
        opened,
        request_id,
        session_id: &session_id,
        enqueued: &mut enqueued_log,
        seeds: &mut seeds_log,
    };

    let ended = delivery::execute_single_handler(
        SingleHandlerArgs {
            run,
            context,
            tiers,
            staging: &staging,
            http_tier: &http_tier,
            hand_over,
            scope,
            handle_statuses: &handle_statuses,
            crawl_request,
            session,
            effective_tier: effective_tier.clone(),
            choice,
            document,
            attempt_num,
            lease_epoch: SYNTHETIC_LEASE_EPOCH,
        },
        &mut asks,
    )
    .await?;

    // Collect everything the attempt staged, EVEN WHEN IT ENDED EARLY.
    let staged = staging.take(request_id, SYNTHETIC_LEASE_EPOCH);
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
    use goodfetch_engine::CallError;
    use goodfetch_fetch_tier::{BrowserStop, Stop};
    use goodfetch_protocol::browser_cache::ARTIFACT_UNAVAILABLE_OFFLINE;
    use goodfetch_protocol::catalog::ErrorCodeDefinition;
    use goodfetch_protocol::connection::{CALL_CANCELLED, CLOSED};
    use goodfetch_protocol::egress::EGRESS_REFUSED;
    use goodfetch_protocol::foxhound::block::BlockCause;
    use goodfetch_protocol::foxhound::outcomes::SkipReason;
    use goodfetch_protocol::foxhound::run_handler::AttemptEnd;
    use goodfetch_protocol::jsonrpc::ProtocolFailure;
    use goodfetch_protocol::page::{
        BLOCKED, CHALLENGE_UNSOLVED, NAVIGATION_FAILED, SITE_PREFERENCES_REFUSED,
    };
    use goodfetch_protocol::run::{RECORDING_INVALID, RESPONSE_NOT_RECORDED};
    use serde_json::{Value, json};

    use crate::delivery::single_browser_error_end;

    #[rstest::rstest]
    #[case::rate_limit(CallError::new(&BLOCKED, "rate limited", &json!({ "cause": "rate_limit" })), Ok(AttemptEnd::Blocked { cause: BlockCause::RateLimit }))]
    #[case::missing_cause(CallError::new(&BLOCKED, "challenge", &json!({})), Ok(AttemptEnd::Blocked { cause: BlockCause::Challenge }))]
    #[case::protocol(
        CallError::protocol(ProtocolFailure::InvalidParams, "bad input"),
        Err(ProtocolFailure::InvalidParams.name())
    )]
    fn classify_browser_open_error_maps_attempt_outcomes_and_propagates_setup_errors(
        #[case] error: CallError,
        #[case] expected: Result<AttemptEnd, &'static str>,
    ) {
        let result =
            single_browser_error_end(&BrowserStop::default(), error).map_err(|error| error.code());
        assert_eq!(result, expected);
    }

    #[rstest::rstest]
    #[case::egress(&EGRESS_REFUSED, json!({ "host": "x" }), SkipReason::DomainPolicy)]
    #[case::robots(&SITE_PREFERENCES_REFUSED, json!({ "by": "robots_txt" }), SkipReason::RobotsTxt)]
    #[case::signals(&SITE_PREFERENCES_REFUSED, json!({ "by": "content_signal" }), SkipReason::UseSignals)]
    fn browser_refusal_skips_with_the_original_message(
        #[case] code: &'static ErrorCodeDefinition,
        #[case] details: Value,
        #[case] reason: SkipReason,
    ) {
        let error = CallError::new(code, "blocked by site", &details);
        let ended = single_browser_error_end(&BrowserStop::default(), error).unwrap();
        assert_eq!(
            ended,
            AttemptEnd::Skipped {
                reason,
                message: Some("blocked by site".to_owned())
            }
        );
    }

    #[rstest::rstest]
    #[case::missing_recording(&RESPONSE_NOT_RECORDED)]
    #[case::offline(&ARTIFACT_UNAVAILABLE_OFFLINE)]
    #[case::invalid_recording(&RECORDING_INVALID)]
    #[case::cancelled(&CALL_CANCELLED)]
    #[case::closed(&CLOSED)]
    fn setup_and_cancellation_errors_keep_their_rpc_details(
        #[case] code: &'static ErrorCodeDefinition,
    ) {
        let error = CallError::new(code, "setup failed", &json!({ "path": "a.warc" }));
        let returned = single_browser_error_end(&BrowserStop::default(), error).unwrap_err();
        assert_eq!(returned.code(), code.name);
        assert_eq!(returned.details().unwrap()["path"], "a.warc");
    }

    #[test]
    fn a_navigation_failure_preserves_its_attempt_error() {
        let nav = CallError::new(
            &NAVIGATION_FAILED,
            "tls handshake failed",
            &json!({ "url": "https://example.test/" }),
        )
        .non_retryable();
        let ended = single_browser_error_end(&BrowserStop::default(), nav).unwrap();
        let AttemptEnd::Failed { error } = ended else {
            panic!("expected a failed attempt");
        };
        assert_eq!(error.code, NAVIGATION_FAILED.name);
        assert_eq!(error.message, "tls handshake failed");
        assert_eq!(error.details["url"], "https://example.test/");
        assert!(!error.retryable);
    }

    #[test]
    fn a_recorded_browser_stop_wins_over_a_later_error() {
        let recorded = BrowserStop::default();
        recorded.record(Stop::NotModified {
            headers: Vec::new(),
        });
        let later = CallError::protocol(ProtocolFailure::InvalidParams, "ignored");

        let ended = single_browser_error_end(&recorded, later).unwrap();

        assert_eq!(ended, AttemptEnd::Returned);
    }

    #[rstest::rstest]
    #[case::captcha(json!({ "block_cause": "captcha" }), "captcha")]
    #[case::missing(json!({}), "challenge")]
    #[case::malformed(json!({ "block_cause": 1 }), "challenge")]
    #[case::newer_engine(json!({ "block_cause": "future_cause" }), "future_cause")]
    fn classify_browser_open_error_maps_challenge_unsolved_to_blocked(
        #[case] details: Value,
        #[case] expected: &str,
    ) {
        let error = CallError::new(&CHALLENGE_UNSOLVED, "challenge unsolved", &details);
        let ended = single_browser_error_end(&BrowserStop::default(), error).unwrap();
        let AttemptEnd::Blocked { cause } = ended else {
            panic!("expected a blocked attempt");
        };
        assert_eq!(cause.as_str(), expected);
    }
}
