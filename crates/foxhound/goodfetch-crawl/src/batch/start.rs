//! `batch.start` preparation and response assembly (spec #4753, #4819, #4820).
//!
//! Validates the batch envelope atomically (zero positions created on malformed
//! envelopes), constructs a [`CrawlStartParams`] for `start.rs`'s shared
//! validation/Run opening pipeline, and produces [`BatchStartInit`] so the
//! Run's opening transaction records `batch_meta` and admits every
//! [`BatchInput`] with an immutable [`InputPosition`].

use std::sync::{Arc, OnceLock};

use goodfetch_counted_work::CountedWork;
use goodfetch_engine::run::run_error;
use goodfetch_engine::run_state::run_row;
use goodfetch_engine::runs::RunError;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_protocol::foxhound::batch::{
    BatchInput, BatchInputReceipt, BatchStartParams, BatchStarted, InputPosition,
};
use goodfetch_protocol::foxhound::crawl::{
    CODE_FREE_LABEL, CrawlExtraction, CrawlStartParams, CrawlStarted, ExtractionFollow,
    RequestSeed, Seed, Seeds,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::{Asked, FormatsRequest, MarkdownFormat};
use rusqlite::Connection;

use crate::batch_ledger::{
    BatchAdmitResult, BatchMeta, CallerAuthority, authorize_batch, read_meta,
};

/// Outcome captured by the opening transaction of a new batch Run.
#[derive(Clone, Debug)]
pub(crate) struct BatchStartResult {
    pub(crate) run_epoch: u64,
    pub(crate) admitted: BatchAdmitResult,
}

/// State passed from `batch.start` into `start.rs::initialize` so the Run's
/// opening transaction initializes `batch_meta` and admits every input.
pub(crate) struct BatchStartInit {
    pub(crate) meta: BatchMeta,
    pub(crate) inputs: Vec<BatchInput>,
    pub(crate) default_label: String,
    pub(crate) work: CountedWork,
    pub(crate) result: Arc<OnceLock<BatchStartResult>>,
}

/// Validates `params` atomically and builds the [`CrawlStartParams`] +
/// [`BatchStartInit`] for `start_with_options`.
///
/// # Errors
///
/// Refuses empty `inputs` with `invalid_params` before any Run opens.
pub(crate) fn prepare(
    params: BatchStartParams,
    context: &CallContext,
) -> Result<(CrawlStartParams, BatchStartInit), CallError> {
    if params.inputs.is_empty() {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "`batch.start` requires a non-empty `inputs` array.".to_owned(),
        ));
    }

    let is_code_free =
        params.extraction.is_some() || (params.labels.is_empty() && params.datasets.is_empty());
    let extraction = if is_code_free {
        Some(params.extraction.unwrap_or_else(|| CrawlExtraction {
            formats: FormatsRequest {
                markdown: Some(MarkdownFormat::Asked(Asked)),
                ..FormatsRequest::default()
            },
            follow: ExtractionFollow::None,
            fields: goodfetch_protocol::foxhound::crawl::ExtractionFields::default(),
        }))
    } else {
        None
    };

    let default_label = if is_code_free || params.labels.contains_key(CODE_FREE_LABEL) {
        CODE_FREE_LABEL.to_owned()
    } else {
        params
            .labels
            .keys()
            .next()
            .cloned()
            .unwrap_or_else(|| CODE_FREE_LABEL.to_owned())
    };

    // Map every batch input deterministically into `StartInput::Seeds` so
    // idempotent `run_id` conflict checks see the full input list while
    // per-input validation happens in `batch::admit_inputs` inside `initialize`.
    let start_seeds: Vec<Seed> = params
        .inputs
        .iter()
        .map(|input| {
            Seed::Request(RequestSeed {
                url: input.url.clone(),
                label: input.label.clone().unwrap_or_else(|| default_label.clone()),
                payload: input.payload.clone(),
                priority: input.priority,
                forefront: input.forefront,
                method: input.method.clone(),
                headers: input.headers.clone(),
                secret_headers: std::collections::BTreeMap::default(),
                body: input.body.clone(),
                key: input.key.clone(),
            })
        })
        .collect();

    let caller = CallerAuthority::from_context(context);
    let batch_init = BatchStartInit {
        meta: BatchMeta {
            owner_principal: caller.principal.to_owned(),
            owner_account_id: caller.account_id,
            detached: params.detached,
            default_label: default_label.clone(),
        },
        inputs: params.inputs,
        default_label,
        work: context.runs().counted_work(),
        result: Arc::new(OnceLock::new()),
    };

    let start_params = CrawlStartParams {
        run_id: params.run_id,
        checkpoint: params.checkpoint,
        tags: params.tags,
        seeds: Seeds::new(start_seeds).expect("invariant: batch inputs are non-empty"),
        labels: params.labels,
        datasets: params.datasets,
        extraction,
        declaration: None,
        hooks: params.hooks,
        settings: params.settings,
        project: params.project,
        limits: params.limits,
        timeout: params.timeout,
        recording: params.recording,
        recording_bytes: params.recording_bytes,
        detached: params.detached,
        group_member: None,
        partitions: None,
    };

    Ok((start_params, batch_init))
}

/// Finishes `batch.start`, returning [`BatchStarted`] from the opening
/// transaction's `result` cell or (on idempotent / Checkpoint resume) from
/// committed `batch_positions` + `batch_deliveries`.
pub(crate) async fn finish(
    started: CrawlStarted,
    result_cell: Arc<OnceLock<BatchStartResult>>,
    context: &CallContext,
) -> Result<BatchStarted, CallError> {
    let run_id = started.started.run_id;

    if let Some(BatchStartResult {
        run_epoch,
        admitted,
    }) = result_cell.get()
    {
        return Ok(BatchStarted {
            run_id,
            run_epoch: *run_epoch,
            accepted_positions: u64::try_from(admitted.receipts.len()).unwrap_or(u64::MAX),
            initial_upper_bound: admitted.upper_bound_delivery,
            positions: admitted.receipts.clone(),
        });
    }

    // Existing / Checkpoint-resumed batch: authorize and read committed receipts.
    let caller = CallerAuthority::from_context(context);
    let failed = |error: RunError| run_error(error, context);
    let mut reader = context
        .runs()
        .reader(run_id.clone())
        .await
        .map_err(failed)?;
    let run_id_check = run_id.clone();
    let (run_epoch, upper_bound, positions) = reader
        .read(move |connection| {
            let meta = read_meta(connection)?;
            if let Err(err) = authorize_batch(&run_id_check, meta.as_ref(), &caller) {
                return Ok(Err(err));
            }
            let epoch = run_row::epoch(connection)?;
            let (upper_bound, receipts) = read_existing_batch(connection)?;
            Ok(Ok((epoch, upper_bound, receipts)))
        })
        .await
        .map_err(failed)??;
    Ok(BatchStarted {
        run_id,
        run_epoch,
        accepted_positions: u64::try_from(positions.len()).unwrap_or(u64::MAX),
        initial_upper_bound: upper_bound,
        positions,
    })
}

fn read_existing_batch(connection: &Connection) -> rusqlite::Result<(u64, Vec<BatchInputReceipt>)> {
    let upper_bound: u64 = connection
        .prepare_cached("SELECT coalesce(max(delivery_seq), 0) FROM batch_deliveries")?
        .query_row([], |row| {
            Ok(u64::try_from(row.get::<_, i64>(0)?).unwrap_or_default())
        })?;
    let mut statement = connection.prepare_cached(
        "SELECT position, input_url, correlation_json
         FROM batch_positions
         ORDER BY position ASC",
    )?;
    let receipts = statement
        .query_map([], |row| {
            let pos = u64::try_from(row.get::<_, i64>(0)?).unwrap_or_default();
            let input_url: String = row.get(1)?;
            let corr_json: String = row.get(2)?;
            let correlation = serde_json::from_str(&corr_json).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    2,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?;
            Ok(BatchInputReceipt {
                position: InputPosition(pos),
                input_url,
                correlation,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((upper_bound, receipts))
}
