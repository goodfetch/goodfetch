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

fn prepare_handler_document(
    saved: Option<&goodfetch_protocol::foxhound::run_handler::SavedResponse>,
    parsed_url: &goodfetch_frontier::Url,
    effective_tier: &FetchTier,
    base_replayed: goodfetch_engine::response_recording::Replayed,
) -> Result<
    (
        SavedDocument,
        goodfetch_engine::response_recording::Replayed,
    ),
    CallError,
> {
    if let Some(saved) = saved {
        let (status, headers, body) = decode_saved_response(saved)?;
        let attached = if *effective_tier == FetchTier::Browser {
            base_replayed.with_saved_document(parsed_url, status, headers.clone(), body.clone())
        } else {
            base_replayed
        };
        return Ok((
            SavedDocument {
                parsed_url: parsed_url.clone(),
                status,
                headers,
                body,
                origin: None,
            },
            attached,
        ));
    }
    let (served, recorded_at) = if *effective_tier == FetchTier::Browser {
        base_replayed.peek("GET", parsed_url)?
    } else {
        base_replayed.lookup("GET", parsed_url)?
    };
    let origin = recorded_at.map(|recorded_at| ResponseOrigin::ResponseRecording { recorded_at });
    Ok((
        SavedDocument {
            parsed_url: parsed_url.clone(),
            status: served.head.status,
            headers: served.head.headers.clone(),
            body: served.body.clone(),
            origin,
        },
        base_replayed,
    ))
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
    let (document, attached_replay) = prepare_handler_document(
        params.response.as_ref(),
        &parsed_url,
        &effective_tier,
        base_replayed,
    )?;

    let attempt_num = params.attempt.unwrap_or(1).max(1);
    let depth = params.depth.unwrap_or(0);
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
            crawl_request,
            session,
            effective_tier: effective_tier.clone(),
            choice,
            attempt_num,
            lease_epoch: SYNTHETIC_LEASE_EPOCH,
        },
        document,
        &mut asks,
    )
    .await?;

    // Collect everything the attempt staged, EVEN WHEN IT ENDED EARLY.
    let staged = staging.take(request_id, SYNTHETIC_LEASE_EPOCH);
    let records = collect_pushed_records(staged.pushed_records());
    let key_value_writes = staged
        .staged_writes()
        .iter()
        .map(convert_staged_write)
        .collect();
    let effects = collect_recorded_effects(send_window).await;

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

fn collect_pushed_records(
    pushed: &[goodfetch_protocol::foxhound::crawl::PushedRecord],
) -> BTreeMap<String, Vec<Value>> {
    let mut records: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for item in pushed {
        let value = serde_json::to_value(&item.data).unwrap_or(Value::Null);
        records.entry(item.dataset.clone()).or_default().push(value);
    }
    records
}

async fn collect_recorded_effects(send_window: &RunSendWindow) -> Vec<AttemptEffect> {
    send_window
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
        .collect()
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
