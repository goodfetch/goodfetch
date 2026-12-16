//! `batch.start` preparation and response assembly (spec #4753, #4819, #4820).
//!
//! Validates the batch envelope atomically (zero positions created on malformed
//! envelopes), constructs a [`CrawlStartParams`] for `start.rs`'s shared
//! validation/Run opening pipeline, and produces [`BatchStartInit`] so the
//! Run's opening transaction records `batch_meta` and admits every
//! [`BatchInput`] with an immutable [`InputPosition`].

use std::sync::{Arc, OnceLock};

use goodfetch_engine::run::run_error;
use goodfetch_engine::runs::RunError;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_protocol::foxhound::batch::{
    BatchInput, BatchInputReceipt, BatchStartParams, BatchStarted,
};
use goodfetch_protocol::foxhound::crawl::{
    CODE_FREE_LABEL, CrawlExtraction, CrawlStartParams, CrawlStarted, ExtractionFollow,
    RequestSeed, Seed, Seeds,
};
use goodfetch_protocol::foxhound::frontier::HttpMethod;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::{Asked, FormatsRequest, MarkdownFormat};
use rusqlite::Connection;

use super::auth::CallerAuthority;
use super::ledger::{BatchAdmitResult, BatchMeta};

/// State passed from `batch.start` into `start.rs::initialize` so the Run's
/// opening transaction initializes `batch_meta` and admits every input.
pub(crate) struct BatchStartInit {
    pub(crate) meta: BatchMeta,
    pub(crate) inputs: Vec<BatchInput>,
    pub(crate) default_label: String,
    pub(crate) result: Arc<OnceLock<BatchAdmitResult>>,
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
            fields: Default::default(),
        }))
    } else {
        None
    };

    let default_label = if is_code_free {
        CODE_FREE_LABEL.to_owned()
    } else if params.labels.contains_key(CODE_FREE_LABEL) {
        CODE_FREE_LABEL.to_owned()
    } else {
        params
            .labels
            .keys()
            .next()
            .cloned()
            .unwrap_or_else(|| CODE_FREE_LABEL.to_owned())
    };

    let placeholder_url = params
        .inputs
        .first()
        .map_or_else(|| "https://example.invalid/".to_owned(), |i| i.url.clone());
    let placeholder_seed = Seed::Request(RequestSeed {
        url: placeholder_url,
        label: default_label.clone(),
        payload: None,
        priority: 0,
        forefront: false,
        method: HttpMethod::default(),
        headers: Default::default(),
        secret_headers: Default::default(),
        body: None,
        key: None,
    });

    let caller = CallerAuthority::from_context(context);
    let batch_init = BatchStartInit {
        meta: BatchMeta {
            owner_principal: caller.principal.to_owned(),
            owner_account_id: caller.account_id,
            detached: params.detached,
        },
        inputs: params.inputs,
        default_label,
        result: Arc::new(OnceLock::new()),
    };

    let start_params = CrawlStartParams {
        run_id: params.run_id,
        checkpoint: params.checkpoint,
        tags: params.tags,
        seeds: Seeds::new(vec![placeholder_seed])
            .expect("invariant: placeholder seed list is non-empty"),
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
    result_cell: Arc<OnceLock<BatchAdmitResult>>,
    context: &CallContext,
) -> Result<BatchStarted, CallError> {
    let run_id = started.started.run_id;
    let run_epoch = started.started.run_epoch;

    if let Some(admitted) = result_cell.get() {
        return Ok(BatchStarted {
            run_id,
            run_epoch,
            accepted_positions: u64::try_from(admitted.receipts.len()).unwrap_or(u64::MAX),
            initial_upper_bound: admitted.upper_bound_delivery,
            positions: admitted.receipts.clone(),
        });
    }

    // Existing / Checkpoint-resumed batch: read committed receipts and upper bound.
    let failed = |error: RunError| run_error(error, context);
    let mut reader = context
        .runs()
        .reader(run_id.clone())
        .await
        .map_err(failed)?;
    let (upper_bound, positions) = reader.read(read_existing_batch).await.map_err(failed)?;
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
                position: goodfetch_protocol::foxhound::batch::InputPosition(pos),
                input_url,
                correlation,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((upper_bound, receipts))
}
