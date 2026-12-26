//! Pure SQLite batch ledger and Frontier duplicate-proof admission
//! (spec #4753, #4819, #4820).

use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_counted_work::CountedWork;
use goodfetch_engine::egress::Policy;
use goodfetch_frontier::payload::Payload;
use goodfetch_frontier::{Candidate, Declared};
use goodfetch_protocol::foxhound::batch::{
    AdmissionIdentityProof, BatchDeliveryKind, BatchInput, BatchInputReceipt, BatchSnapshotEntry,
    CrawlRequestId, DatasetRecordRef, DatasetSequence, InputPosition, PositionCorrelation,
};
use goodfetch_protocol::foxhound::frontier::{Enqueued, HttpBody, NotAddedReason};
use goodfetch_protocol::foxhound::outcomes::CrawlRequestOutcome;
use rusqlite::{Connection, OptionalExtension as _};

use super::cursor::{DIGEST_LEN, ZERO_DIGEST, compute_chain_digest, encode_digest_hex};
use crate::invariants::Invariants;
use crate::work_items::{self, Adding, Positions};

/// Singleton metadata recorded for a batch Run in `batch_meta`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BatchMeta {
    pub(crate) owner_principal: String,
    pub(crate) owner_account_id: Option<String>,
    pub(crate) detached: bool,
    pub(crate) default_label: String,
}

/// Result of admitting one batch of [`BatchInput`]s into `batch_positions` and
/// `work_items`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BatchAdmitResult {
    pub(crate) first_position: InputPosition,
    pub(crate) upper_bound_delivery: u64,
    pub(crate) receipts: Vec<BatchInputReceipt>,
}

/// One raw row read from `batch_deliveries` joined with `batch_positions` and
/// `outcomes`.
#[derive(Clone, Debug)]
pub(crate) struct StoredDeliveryRow {
    pub(crate) delivery_seq: u64,
    pub(crate) position: InputPosition,
    pub(crate) input_url: String,
    pub(crate) kind: BatchDeliveryKind,
    pub(crate) attempt_superseded: bool,
    pub(crate) correlation: PositionCorrelation,
    pub(crate) outcome: Option<CrawlRequestOutcome>,
    pub(crate) record_refs: Vec<DatasetRecordRef>,
    pub(crate) chain_digest: Vec<u8>,
}

/// Returns whether the run file `connection` holds is an indexed batch Run.
///
/// Called once when a crawl's Run state opens so non-batch crawls pay zero
/// SQL or allocation overhead on attempt commits.
pub(crate) fn is_batch_run(connection: &Connection) -> rusqlite::Result<bool> {
    if !table_exists(connection, "batch_meta")? {
        return Ok(false);
    }
    Ok(connection
        .prepare_cached("SELECT 1 FROM batch_meta WHERE id = 1")?
        .query_row([], |_| Ok(()))
        .optional()?
        .is_some())
}

/// Records the singleton `batch_meta` row in the Run's opening transaction.
pub(crate) fn init_meta(connection: &Connection, meta: &BatchMeta) -> rusqlite::Result<()> {
    connection
        .prepare_cached(
            "INSERT OR REPLACE INTO batch_meta (id, owner_principal, owner_account_id, detached, default_label)
         VALUES (1, ?1, ?2, ?3, ?4)",
        )?
        .execute((
            &meta.owner_principal,
            meta.owner_account_id.as_deref(),
            i64::from(meta.detached),
            &meta.default_label,
        ))?;
    Ok(())
}

/// Reads the singleton `batch_meta` row, or `None` for non-batch Runs.
pub(crate) fn read_meta(connection: &Connection) -> rusqlite::Result<Option<BatchMeta>> {
    if !table_exists(connection, "batch_meta")? {
        return Ok(None);
    }
    connection
        .prepare_cached(
            "SELECT owner_principal, owner_account_id, detached, default_label FROM batch_meta WHERE id = 1",
        )?
        .query_row([], |row| {
            Ok(BatchMeta {
                owner_principal: row.get(0)?,
                owner_account_id: row.get(1)?,
                detached: row.get::<_, i64>(2)? != 0,
                default_label: row.get(3)?,
            })
        })
        .optional()
}

/// Admits `inputs` into `batch_positions` and the Frontier in one writer
/// transaction, assigning contiguous immutable [`InputPosition`]s even for
/// invalid URLs, invalid per-input labels/payloads, refused inputs, and
/// duplicates.
///
/// Correlates duplicates ONLY from proven Frontier admission identity within
/// this Run's committed/staged `work_items` (never URL-only joins). If a
/// proven duplicate's original work item already committed a terminal outcome,
/// stages the duplicate's terminal delivery row immediately in the same
/// transaction.
pub(crate) fn admit_inputs(
    connection: &Connection,
    positions: &mut Positions,
    invariants: &Invariants,
    policy: &Policy,
    work: &CountedWork,
    inputs: &[BatchInput],
    default_label: &str,
) -> rusqlite::Result<BatchAdmitResult> {
    let first_raw = next_position(connection)?;
    let first_position = InputPosition(first_raw);
    let mut receipts = Vec::with_capacity(inputs.len());
    let mut ctx = AdmitBatchContext {
        connection,
        positions,
        invariants,
        policy,
        work,
        default_label,
    };

    for (pos_num, input) in (first_raw..).zip(inputs.iter()) {
        let receipt = BatchInputReceipt {
            position: InputPosition(pos_num),
            correlation: admit_one_input(&mut ctx, input)?,
            input_url: input.url.clone(),
        };
        insert_position(connection, &receipt)?;
        receipts.push(receipt);
    }

    let upper_bound_delivery = max_delivery_seq(connection)?;
    Ok(BatchAdmitResult {
        first_position,
        upper_bound_delivery,
        receipts,
    })
}

struct AdmitBatchContext<'a> {
    connection: &'a Connection,
    positions: &'a mut Positions,
    invariants: &'a Invariants,
    policy: &'a Policy,
    work: &'a CountedWork,
    default_label: &'a str,
}

fn duplicate_correlation(
    connection: &Connection,
    proof: Option<goodfetch_frontier::DuplicateProof>,
) -> rusqlite::Result<PositionCorrelation> {
    if let Some(proof) = proof
        && work_item_exists(connection, &proof.original_crawl_request_id)?
    {
        let original_position =
            position_of_crawl_request(connection, &proof.original_crawl_request_id)?;
        return Ok(PositionCorrelation::DuplicateOf {
            original_crawl_request_id: CrawlRequestId(proof.original_crawl_request_id),
            original_position,
            proof: AdmissionIdentityProof {
                matched_identity: proof.matched_identity,
            },
        });
    }
    Ok(PositionCorrelation::Refused {
        reason: NotAddedReason::Duplicate,
    })
}

fn admit_one_input(
    ctx: &mut AdmitBatchContext<'_>,
    input: &BatchInput,
) -> rusqlite::Result<PositionCorrelation> {
    let label = input.label.as_deref().unwrap_or(ctx.default_label);
    let checked_payload = match check_batch_input(ctx.invariants, ctx.work, label, input) {
        Ok(payload) => payload,
        Err(reason) => return Ok(PositionCorrelation::InvalidInput { reason }),
    };
    let declared = Declared {
        method: &input.method,
        body: input.body.as_ref().map(HttpBody::bytes),
        key: input.key.as_deref(),
        keeps_fragment: ctx.invariants.keeps_fragment(label),
    };
    let candidate = Candidate::Seed {
        url: &input.url,
        declared,
    };
    let adding = Adding {
        method: &input.method,
        headers: (!input.headers.is_empty()).then_some(&input.headers),
        secret_headers: None,
        body: input.body.as_ref(),
        label,
        payload: checked_payload.as_ref(),
        priority: input.priority,
        forefront: input.forefront,
        depth: 0,
        initial_interval_ms: None,
    };
    let admitted = work_items::admit_with_proof(
        ctx.connection,
        ctx.positions,
        ctx.invariants,
        ctx.policy,
        candidate,
        adding,
    )?;

    match admitted.enqueued {
        Enqueued::Added { id, .. } => Ok(PositionCorrelation::Admitted {
            crawl_request_id: CrawlRequestId(id),
        }),
        Enqueued::NotAdded {
            reason: NotAddedReason::InvalidUrl,
            ..
        } => Ok(PositionCorrelation::InvalidInput {
            reason: "invalid URL".to_owned(),
        }),
        Enqueued::NotAdded {
            reason: NotAddedReason::Duplicate,
            ..
        } => duplicate_correlation(ctx.connection, admitted.duplicate_proof),
        Enqueued::NotAdded { reason, .. } => Ok(PositionCorrelation::Refused { reason }),
    }
}

/// Emits committed `batch_deliveries` rows for every batch position correlated
/// with `crawl_request_id` (original + proven duplicates) inside the SAME `F2`
/// attempt-outcome transaction.
///
/// Callers MUST gate this behind `batch_enabled == true` so non-batch crawls
/// execute zero SQL and zero allocations.
pub(crate) fn record_work_item_outcome(
    connection: &Connection,
    crawl_request_id: &str,
) -> rusqlite::Result<()> {
    record_work_item_outcome_inner(connection, crawl_request_id, false)
}

fn record_work_item_outcome_inner(
    connection: &Connection,
    crawl_request_id: &str,
    only_lagging: bool,
) -> rusqlite::Result<()> {
    let Some(outcome_position) = latest_outcome_position(connection, crawl_request_id)? else {
        return Ok(());
    };
    let correlated: Vec<(u64, String, Option<i64>)> = if only_lagging {
        connection
            .prepare_cached(
                "SELECT p.position, p.correlation_json, p.latest_delivery_seq
                 FROM batch_positions AS p
                 WHERE (p.crawl_request_id = ?1 OR p.duplicate_of_request_id = ?1)
                   AND (
                       p.latest_delivery_seq IS NULL
                       OR coalesce(
                           (SELECT d.outcome_position FROM batch_deliveries AS d
                            WHERE d.delivery_seq = p.latest_delivery_seq),
                           -1
                       ) < ?2
                   )
                 ORDER BY p.position ASC",
            )?
            .query_map((crawl_request_id, to_i64(outcome_position)), |row| {
                Ok((
                    parse_u64(row.get::<_, i64>(0)?),
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?
    } else {
        connection
            .prepare_cached(
                "SELECT position, correlation_json, latest_delivery_seq
                 FROM batch_positions
                 WHERE crawl_request_id = ?1 OR duplicate_of_request_id = ?1
                 ORDER BY position ASC",
            )?
            .query_map([crawl_request_id], |row| {
                Ok((
                    parse_u64(row.get::<_, i64>(0)?),
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?
    };
    if correlated.is_empty() {
        return Ok(());
    }
    let record_refs_json = encode_record_refs(&record_refs_of(connection, crawl_request_id)?);
    let mut chain = DeliveryChain::load(connection)?;
    for (position, correlation_json, prev_delivery) in correlated {
        chain.append(&DeliveryInsert {
            position: InputPosition(position),
            crawl_request_id: Some(crawl_request_id),
            outcome_position: Some(outcome_position),
            kind: BatchDeliveryKind::Outcome,
            attempt_superseded: prev_delivery.is_some(),
            correlation_json: &correlation_json,
            record_refs_json: &record_refs_json,
        })?;
    }
    Ok(())
}

/// Emits any missing `batch_deliveries` rows for work items that reached a
/// terminal `outcomes` row outside normal attempt settlement (for example
/// lease recovery after a crash).
pub(crate) fn record_missing_outcomes(connection: &Connection) -> rusqlite::Result<()> {
    if !table_exists(connection, "outcomes")? || !table_exists(connection, "batch_positions")? {
        return Ok(());
    }
    let missing_ids: Vec<String> = connection
        .prepare_cached(
            "SELECT DISTINCT coalesce(p.crawl_request_id, p.duplicate_of_request_id) AS wid
             FROM batch_positions AS p
             WHERE coalesce(p.crawl_request_id, p.duplicate_of_request_id) IS NOT NULL
               AND EXISTS (
                   SELECT 1 FROM outcomes AS o
                   WHERE o.work_item = coalesce(p.crawl_request_id, p.duplicate_of_request_id)
                     AND (
                         p.latest_delivery_seq IS NULL
                         OR o.position > coalesce(
                             (SELECT d.outcome_position FROM batch_deliveries AS d
                              WHERE d.delivery_seq = p.latest_delivery_seq),
                             -1
                         )
                     )
               )
             ORDER BY wid ASC",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in missing_ids {
        record_work_item_outcome_inner(connection, &id, true)?;
    }
    Ok(())
}

fn check_batch_input(
    invariants: &Invariants,
    work: &CountedWork,
    label: &str,
    input: &BatchInput,
) -> Result<Option<Arc<Payload>>, String> {
    work_items::check_headers(&input.headers, &BTreeMap::new())
        .map_err(|error| error.message().to_owned())?;
    let payload = input
        .payload
        .clone()
        .map(|value| Arc::new(Payload::of(value, work)));
    invariants
        .payloads()
        .check(label, payload.as_deref(), work)
        .map_err(|error| error.message().to_owned())?;
    Ok(payload)
}

/// Reads the committed delivery bound and ordered receipts for an existing batch Run.
pub(crate) fn read_existing_batch(
    connection: &Connection,
) -> rusqlite::Result<(u64, Vec<BatchInputReceipt>)> {
    let upper_bound = max_delivery_seq(connection)?;
    let mut statement = connection.prepare_cached(
        "SELECT position, input_url, correlation_json
         FROM batch_positions
         ORDER BY position ASC",
    )?;
    let receipts = statement
        .query_map([], |row| {
            Ok(BatchInputReceipt {
                position: InputPosition(parse_u64(row.get(0)?)),
                input_url: row.get(1)?,
                correlation: decode_json(2, &row.get::<_, String>(2)?)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((upper_bound, receipts))
}

/// Reads up to `limit` delivery rows with `delivery_seq > after_seq` in strict
/// ascending `delivery_seq` order.
pub(crate) fn read_deliveries_after(
    connection: &Connection,
    after_seq: u64,
    limit: u32,
) -> rusqlite::Result<Vec<StoredDeliveryRow>> {
    let mut statement = connection.prepare_cached(
        "SELECT d.delivery_seq, d.position, p.input_url, d.kind, d.attempt_superseded,
                d.correlation_json, d.record_refs_json, d.chain_digest, o.outcome
         FROM batch_deliveries AS d
         JOIN batch_positions AS p ON p.position = d.position
         LEFT JOIN outcomes AS o ON o.position = d.outcome_position
         WHERE d.delivery_seq > ?1
         ORDER BY d.delivery_seq ASC
         LIMIT ?2",
    )?;
    statement
        .query_map((to_i64(after_seq), i64::from(limit)), |row| {
            let delivery_seq = parse_u64(row.get::<_, i64>(0)?);
            let position = InputPosition(parse_u64(row.get::<_, i64>(1)?));
            let input_url: String = row.get(2)?;
            let kind_str: String = row.get(3)?;
            let attempt_superseded = row.get::<_, i64>(4)? != 0;
            let correlation_json: String = row.get(5)?;
            let record_refs_json: String = row.get(6)?;
            let chain_digest: Vec<u8> = row.get(7)?;
            let outcome_json: Option<String> = row.get(8)?;
            let kind = decode_kind(&kind_str)?;
            let correlation = decode_json(5, &correlation_json)?;
            let record_refs = decode_json(6, &record_refs_json)?;
            let outcome = outcome_json
                .as_deref()
                .map(|raw| decode_json(8, raw))
                .transpose()?;
            Ok(StoredDeliveryRow {
                delivery_seq,
                position,
                input_url,
                kind,
                attempt_superseded,
                correlation,
                outcome,
                record_refs,
                chain_digest,
            })
        })?
        .collect()
}

/// Returns the current `(through_delivery, through_digest_hex, total_positions)`
/// head for opening a fresh pinned snapshot view inside a read transaction.
pub(crate) fn read_snapshot_head(
    connection: &Connection,
) -> rusqlite::Result<(u64, Option<String>, u64)> {
    let total_positions = count_positions(connection)?;
    let chain = DeliveryChain::load(connection)?;
    let through_digest = (chain.sequence > 0).then(|| encode_digest_hex(&chain.digest));
    Ok((chain.sequence, through_digest, total_positions))
}

/// Reads up to `limit` position-ordered snapshot rows with
/// `position > after_position` and `position < total_positions`, taking each
/// position's latest delivery with `delivery_seq <= through_delivery`.
pub(crate) fn read_snapshot_entries(
    connection: &Connection,
    through_delivery: u64,
    total_positions: u64,
    after_position: Option<InputPosition>,
    limit: u32,
) -> rusqlite::Result<Vec<BatchSnapshotEntry>> {
    let min_pos = after_position.map_or(0, |pos| pos.get().saturating_add(1));
    let mut statement = connection.prepare_cached(
        "SELECT p.position, p.input_url, p.correlation_json,
                d.delivery_seq, d.kind, d.attempt_superseded, d.record_refs_json, o.outcome
         FROM batch_positions AS p
         LEFT JOIN batch_deliveries AS d
           ON d.delivery_seq = (
               SELECT max(d2.delivery_seq)
               FROM batch_deliveries AS d2
               WHERE d2.position = p.position AND d2.delivery_seq <= ?1
           )
         LEFT JOIN outcomes AS o ON o.position = d.outcome_position
         WHERE p.position >= ?2 AND p.position < ?3
         ORDER BY p.position ASC
         LIMIT ?4",
    )?;
    statement
        .query_map(
            (
                to_i64(through_delivery),
                to_i64(min_pos),
                to_i64(total_positions),
                i64::from(limit),
            ),
            |row| {
                let position = InputPosition(parse_u64(row.get::<_, i64>(0)?));
                let input_url: String = row.get(1)?;
                let correlation_json: String = row.get(2)?;
                let delivery_seq = row.get::<_, Option<i64>>(3)?.map(parse_u64);
                let kind_str: Option<String> = row.get(4)?;
                let attempt_superseded = row.get::<_, Option<i64>>(5)?.unwrap_or(0) != 0;
                let record_refs_json: Option<String> = row.get(6)?;
                let outcome_json: Option<String> = row.get(7)?;
                let correlation = decode_json(2, &correlation_json)?;
                let kind = kind_str.as_deref().map(decode_kind).transpose()?;
                let record_refs = record_refs_json
                    .as_deref()
                    .map(|raw| decode_json(6, raw))
                    .transpose()?
                    .unwrap_or_default();
                let outcome = outcome_json
                    .as_deref()
                    .map(|raw| decode_json(7, raw))
                    .transpose()?;
                Ok(BatchSnapshotEntry {
                    position,
                    input_url,
                    correlation,
                    delivery_seq,
                    kind,
                    attempt_superseded,
                    outcome,
                    record_refs,
                })
            },
        )?
        .collect()
}

/// Returns whether every position `< total_positions` has at least one delivery
/// row with `delivery_seq <= through_delivery`.
pub(crate) fn snapshot_is_complete(
    connection: &Connection,
    through_delivery: u64,
    total_positions: u64,
) -> rusqlite::Result<bool> {
    let missing: Option<i64> = connection
        .prepare_cached(
            "SELECT 1
             FROM batch_positions AS p
             WHERE p.position < ?1
               AND NOT EXISTS (
                   SELECT 1 FROM batch_deliveries AS d
                   WHERE d.position = p.position AND d.delivery_seq <= ?2
               )
             LIMIT 1",
        )?
        .query_row((to_i64(total_positions), to_i64(through_delivery)), |row| {
            row.get(0)
        })
        .optional()?;
    Ok(missing.is_none())
}

/// Resolves the distinct work-item IDs correlated to `positions` (or all batch
/// positions when `positions` is empty).
pub(crate) fn work_item_ids_for_positions(
    connection: &Connection,
    positions: &[InputPosition],
) -> rusqlite::Result<Vec<String>> {
    if positions.is_empty() {
        let mut statement = connection.prepare_cached(
            "SELECT DISTINCT coalesce(crawl_request_id, duplicate_of_request_id)
             FROM batch_positions
             WHERE coalesce(crawl_request_id, duplicate_of_request_id) IS NOT NULL
             ORDER BY 1 ASC",
        )?;
        return statement
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>();
    }
    let pos_json = serde_json::to_string(positions).expect("invariant: positions encode as JSON");
    let mut statement = connection.prepare_cached(
        "SELECT DISTINCT coalesce(crawl_request_id, duplicate_of_request_id)
         FROM batch_positions
         WHERE position IN (SELECT value FROM json_each(?1))
           AND coalesce(crawl_request_id, duplicate_of_request_id) IS NOT NULL
         ORDER BY 1 ASC",
    )?;
    statement
        .query_map([pos_json], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()
}

/// Returns all `InputPosition`s correlated with any work-item ID in `ids`
/// (including both original and proven duplicate positions) in ascending order.
pub(crate) fn positions_for_work_items(
    connection: &Connection,
    ids: &[String],
) -> rusqlite::Result<Vec<InputPosition>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let ids_json = serde_json::to_string(ids).expect("invariant: IDs encode as JSON");
    let mut statement = connection.prepare_cached(
        "SELECT position
         FROM batch_positions
         WHERE crawl_request_id IN (SELECT value FROM json_each(?1))
            OR duplicate_of_request_id IN (SELECT value FROM json_each(?1))
         ORDER BY position ASC",
    )?;
    statement
        .query_map([ids_json], |row| {
            Ok(InputPosition(parse_u64(row.get::<_, i64>(0)?)))
        })?
        .collect()
}

/// Total number of positions stored in `batch_positions`.
pub(crate) fn count_positions(connection: &Connection) -> rusqlite::Result<u64> {
    connection
        .prepare_cached("SELECT COUNT(*) FROM batch_positions")?
        .query_row([], |row| Ok(parse_u64(row.get::<_, i64>(0)?)))
}

fn insert_position(connection: &Connection, receipt: &BatchInputReceipt) -> rusqlite::Result<()> {
    let mut request_id = None;
    let mut duplicate_of_request_id = None;
    let mut duplicate_proof_identity = None;
    let mut refusal_reason = None;
    let mut invalid_reason = None;
    let initial_kind = match &receipt.correlation {
        PositionCorrelation::Admitted { crawl_request_id } => {
            request_id = Some(crawl_request_id.as_str());
            None
        }
        PositionCorrelation::DuplicateOf {
            original_crawl_request_id,
            proof,
            ..
        } => {
            duplicate_of_request_id = Some(original_crawl_request_id.as_str());
            duplicate_proof_identity = Some(proof.matched_identity.as_str());
            Some(BatchDeliveryKind::Outcome)
        }
        PositionCorrelation::Refused { reason } => {
            refusal_reason = Some(reason_str(reason));
            Some(BatchDeliveryKind::Refused)
        }
        PositionCorrelation::InvalidInput { reason } => {
            invalid_reason = Some(reason.as_str());
            Some(BatchDeliveryKind::InvalidInput)
        }
    };
    let correlation_json = serde_json::to_string(&receipt.correlation)
        .expect("invariant: PositionCorrelation encodes as JSON");
    connection
        .prepare_cached(
            "INSERT INTO batch_positions (
                 position, input_url, correlation_json, crawl_request_id,
                 duplicate_of_request_id, duplicate_proof_identity,
                 refusal_reason, invalid_reason, latest_delivery_seq
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL)",
        )?
        .execute((
            to_i64(receipt.position.get()),
            &receipt.input_url,
            &correlation_json,
            request_id,
            duplicate_of_request_id,
            duplicate_proof_identity,
            refusal_reason,
            invalid_reason,
        ))?;

    let Some(kind) = initial_kind else {
        return Ok(());
    };
    // If the original already reached a terminal outcome, deliver this duplicate
    // position immediately in the same transaction.
    let (outcome_position, record_refs) = if let Some(original) = duplicate_of_request_id {
        let Some(outcome) = latest_outcome_position(connection, original)? else {
            return Ok(());
        };
        (Some(outcome), record_refs_of(connection, original)?)
    } else {
        (None, Vec::new())
    };
    DeliveryChain::load(connection)?.append(&DeliveryInsert {
        position: receipt.position,
        crawl_request_id: duplicate_of_request_id,
        outcome_position,
        kind,
        attempt_superseded: false,
        correlation_json: &correlation_json,
        record_refs_json: &encode_record_refs(&record_refs),
    })
}

fn encode_record_refs(record_refs: &[DatasetRecordRef]) -> String {
    serde_json::to_string(record_refs).expect("invariant: DatasetRecordRef encodes as JSON")
}

struct DeliveryInsert<'a> {
    position: InputPosition,
    crawl_request_id: Option<&'a str>,
    outcome_position: Option<u64>,
    kind: BatchDeliveryKind,
    attempt_superseded: bool,
    correlation_json: &'a str,
    record_refs_json: &'a str,
}

/// One head read per outcome, even when it also delivers duplicate positions.
struct DeliveryChain<'a> {
    connection: &'a Connection,
    sequence: u64,
    digest: [u8; DIGEST_LEN],
}

impl<'a> DeliveryChain<'a> {
    fn load(connection: &'a Connection) -> rusqlite::Result<Self> {
        let row: Option<(i64, Vec<u8>)> = connection
            .prepare_cached(
                "SELECT delivery_seq, chain_digest FROM batch_deliveries
                 ORDER BY delivery_seq DESC LIMIT 1",
            )?
            .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let mut chain = Self {
            connection,
            sequence: 0,
            digest: ZERO_DIGEST,
        };
        if let Some((seq, bytes)) = row {
            chain.sequence = parse_u64(seq);
            if bytes.len() == DIGEST_LEN {
                chain.digest.copy_from_slice(&bytes);
            }
        }
        Ok(chain)
    }

    fn append(&mut self, insert: &DeliveryInsert<'_>) -> rusqlite::Result<()> {
        let next_seq = self.sequence + 1;
        let kind_str = kind_as_str(&insert.kind);
        let digest = compute_chain_digest(
            &self.digest,
            next_seq,
            insert.position.get(),
            insert.crawl_request_id,
            insert.outcome_position,
            kind_str,
            insert.attempt_superseded,
            insert.correlation_json,
            insert.record_refs_json,
        );
        self.connection
            .prepare_cached(
                "INSERT INTO batch_deliveries (
                     delivery_seq, position, crawl_request_id, outcome_position,
                     kind, attempt_superseded, correlation_json, record_refs_json, chain_digest
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?
            .execute((
                to_i64(next_seq),
                to_i64(insert.position.get()),
                insert.crawl_request_id,
                insert.outcome_position.map(to_i64),
                kind_str,
                i64::from(insert.attempt_superseded),
                insert.correlation_json,
                insert.record_refs_json,
                digest.as_slice(),
            ))?;
        self.connection
            .prepare_cached(
                "UPDATE batch_positions SET latest_delivery_seq = ?1 WHERE position = ?2",
            )?
            .execute((to_i64(next_seq), to_i64(insert.position.get())))?;
        self.sequence = next_seq;
        self.digest = digest;
        Ok(())
    }
}

fn max_delivery_seq(connection: &Connection) -> rusqlite::Result<u64> {
    connection
        .prepare_cached("SELECT coalesce(max(delivery_seq), 0) FROM batch_deliveries")?
        .query_row([], |row| Ok(parse_u64(row.get::<_, i64>(0)?)))
}

fn next_position(connection: &Connection) -> rusqlite::Result<u64> {
    connection
        .prepare_cached("SELECT coalesce(max(position) + 1, 0) FROM batch_positions")?
        .query_row([], |row| Ok(parse_u64(row.get::<_, i64>(0)?)))
}

fn work_item_exists(connection: &Connection, id: &str) -> rusqlite::Result<bool> {
    Ok(connection
        .prepare_cached("SELECT 1 FROM work_items WHERE id = ?1")?
        .query_row([id], |_| Ok(()))
        .optional()?
        .is_some())
}

fn position_of_crawl_request(
    connection: &Connection,
    crawl_request_id: &str,
) -> rusqlite::Result<Option<InputPosition>> {
    connection
        .prepare_cached(
            "SELECT position FROM batch_positions WHERE crawl_request_id = ?1
             ORDER BY position ASC LIMIT 1",
        )?
        .query_row([crawl_request_id], |row| {
            Ok(InputPosition(parse_u64(row.get::<_, i64>(0)?)))
        })
        .optional()
}

fn latest_outcome_position(
    connection: &Connection,
    crawl_request_id: &str,
) -> rusqlite::Result<Option<u64>> {
    if !table_exists(connection, "outcomes")? {
        return Ok(None);
    }
    connection
        .prepare_cached(
            "SELECT position FROM outcomes WHERE work_item = ?1 ORDER BY position DESC LIMIT 1",
        )?
        .query_row([crawl_request_id], |row| {
            Ok(parse_u64(row.get::<_, i64>(0)?))
        })
        .optional()
}

fn record_refs_of(
    connection: &Connection,
    crawl_request_id: &str,
) -> rusqlite::Result<Vec<DatasetRecordRef>> {
    if !table_exists(connection, "records")? {
        return Ok(Vec::new());
    }
    connection
        .prepare_cached(
            "SELECT dataset, number FROM records WHERE work_item = ?1
             ORDER BY dataset ASC, number ASC",
        )?
        .query_map([crawl_request_id], |row| {
            Ok(DatasetRecordRef {
                dataset: row.get(0)?,
                sequence: DatasetSequence(parse_u64(row.get::<_, i64>(1)?)),
            })
        })?
        .collect()
}

fn table_exists(connection: &Connection, table: &str) -> rusqlite::Result<bool> {
    Ok(connection
        .prepare_cached("SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1")?
        .query_row([table], |_| Ok(()))
        .optional()?
        .is_some())
}

fn kind_as_str(kind: &BatchDeliveryKind) -> &'static str {
    match kind {
        BatchDeliveryKind::Outcome => "outcome",
        BatchDeliveryKind::Refused => "refused",
        BatchDeliveryKind::InvalidInput => "invalid_input",
    }
}

fn decode_kind(text: &str) -> rusqlite::Result<BatchDeliveryKind> {
    match text {
        "outcome" => Ok(BatchDeliveryKind::Outcome),
        "refused" => Ok(BatchDeliveryKind::Refused),
        "invalid_input" => Ok(BatchDeliveryKind::InvalidInput),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            3,
            rusqlite::types::Type::Text,
            format!("unknown batch delivery kind `{other}`").into(),
        )),
    }
}

fn reason_str(reason: &NotAddedReason) -> String {
    serde_json::to_string(reason)
        .unwrap_or_default()
        .trim_matches('"')
        .to_owned()
}

fn decode_json<T: serde::de::DeserializeOwned>(col: usize, text: &str) -> rusqlite::Result<T> {
    serde_json::from_str(text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(col, rusqlite::types::Type::Text, Box::new(error))
    })
}

fn to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn parse_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or_default()
}
