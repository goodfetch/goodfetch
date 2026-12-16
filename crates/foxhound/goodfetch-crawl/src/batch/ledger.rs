//! Pure SQLite batch ledger, Frontier duplicate-proof admission, and SHA-256
//! continuity-chain cursor verification (spec #4753, #4819, #4820).

use std::sync::Arc;

use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use goodfetch_counted_work::CountedWork;
use goodfetch_engine::egress::Policy;
use goodfetch_frontier::payload::Payload;
use goodfetch_frontier::{Candidate, Declared};
use goodfetch_protocol::foxhound::batch::{
    AdmissionIdentityProof, BatchDeliveryKind, BatchInput, BatchInputReceipt, CrawlRequestId,
    DatasetRecordRef, DatasetSequence, DeliveryCursor, InputPosition, PositionCorrelation,
};
use goodfetch_protocol::foxhound::frontier::{Enqueued, HttpBody, NotAddedReason};
use goodfetch_protocol::foxhound::outcomes::CrawlRequestOutcome;
use goodfetch_protocol::run::RunId;
use rusqlite::{Connection, OptionalExtension as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::invariants::Invariants;
use crate::work_items::{self, Adding, Positions};

const CURSOR_VERSION: u8 = 1;
const DIGEST_LEN: usize = 32;
const ZERO_DIGEST: [u8; DIGEST_LEN] = [0u8; DIGEST_LEN];

/// Singleton metadata recorded for a batch Run in `batch_meta`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BatchMeta {
    pub(crate) owner_principal: String,
    pub(crate) owner_account_id: Option<String>,
    pub(crate) detached: bool,
}

/// Wire JSON payload encoded inside an opaque [`DeliveryCursor`].
#[derive(Serialize, Deserialize)]
struct CursorWire {
    v: u8,
    r: String,
    s: u64,
    d: String,
}

/// Why a delivery cursor or pinned snapshot digest was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CursorRejection {
    pub(crate) reason: String,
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

/// One raw row read for `batch.snapshot`.
#[derive(Clone, Debug)]
pub(crate) struct StoredSnapshotRow {
    pub(crate) position: InputPosition,
    pub(crate) input_url: String,
    pub(crate) correlation: PositionCorrelation,
    pub(crate) delivery_seq: Option<u64>,
    pub(crate) kind: Option<BatchDeliveryKind>,
    pub(crate) attempt_superseded: bool,
    pub(crate) outcome: Option<CrawlRequestOutcome>,
    pub(crate) record_refs: Vec<DatasetRecordRef>,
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
            "INSERT OR REPLACE INTO batch_meta (id, owner_principal, owner_account_id, detached)
         VALUES (1, ?1, ?2, ?3)",
        )?
        .execute((
            &meta.owner_principal,
            meta.owner_account_id.as_deref(),
            i64::from(meta.detached),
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
            "SELECT owner_principal, owner_account_id, detached FROM batch_meta WHERE id = 1",
        )?
        .query_row([], |row| {
            Ok(BatchMeta {
                owner_principal: row.get(0)?,
                owner_account_id: row.get(1)?,
                detached: row.get::<_, i64>(2)? != 0,
            })
        })
        .optional()
}

/// Encodes `(run_id, delivery_seq, chain_digest)` into an opaque
/// [`DeliveryCursor`]. Intentionally excludes `run_epoch` so clean writer-epoch
/// migration preserves cursor validity.
#[must_use]
pub(crate) fn encode_cursor(
    run_id: &RunId,
    delivery_seq: u64,
    chain_digest: &[u8],
) -> DeliveryCursor {
    let wire = CursorWire {
        v: CURSOR_VERSION,
        r: run_id.as_str().to_owned(),
        s: delivery_seq,
        d: HEXLOWER.encode(chain_digest),
    };
    let json = serde_json::to_vec(&wire).expect("invariant: CursorWire encodes as JSON");
    DeliveryCursor(BASE64URL_NOPAD.encode(&json))
}

/// Decodes and validates a [`DeliveryCursor`] against `run_id` and the
/// committed `chain_digest` at its `delivery_seq` in `batch_deliveries`.
///
/// # Errors
///
/// Returns [`CursorRejection`] if the cursor is malformed, belongs to another
/// Run, points beyond committed history, or fails the SHA-256 chain digest
/// check (for example after a Checkpoint rollback replaced a delivery).
pub(crate) fn verify_cursor(
    connection: &Connection,
    run_id: &RunId,
    cursor: &DeliveryCursor,
) -> rusqlite::Result<Result<u64, CursorRejection>> {
    let decoded = match decode_cursor_wire(cursor) {
        Ok(wire) => wire,
        Err(reason) => return Ok(Err(CursorRejection { reason })),
    };
    if decoded.r != run_id.as_str() {
        return Ok(Err(CursorRejection {
            reason: "cursor belongs to a different Run".to_owned(),
        }));
    }
    if decoded.s == 0 {
        return Ok(Err(CursorRejection {
            reason: "delivery sequence must be >= 1".to_owned(),
        }));
    }
    let expected = match decode_hex_digest(&decoded.d) {
        Ok(bytes) => bytes,
        Err(reason) => return Ok(Err(CursorRejection { reason })),
    };
    match verify_digest_at(connection, decoded.s, &expected)? {
        Ok(()) => Ok(Ok(decoded.s)),
        Err(reason) => Ok(Err(CursorRejection { reason })),
    }
}

/// Verifies a pinned snapshot `(through_delivery, through_digest)` pair against
/// committed `batch_deliveries` history.
pub(crate) fn verify_snapshot_pin(
    connection: &Connection,
    through_delivery: u64,
    through_digest: Option<&str>,
) -> rusqlite::Result<Result<(), CursorRejection>> {
    if through_delivery == 0 {
        if through_digest.is_some() {
            return Ok(Err(CursorRejection {
                reason: "`through_digest` must be omitted when `through_delivery` is 0".to_owned(),
            }));
        }
        return Ok(Ok(()));
    }
    let Some(hex) = through_digest else {
        return Ok(Err(CursorRejection {
            reason: "`through_digest` is required when `through_delivery` > 0".to_owned(),
        }));
    };
    let expected = match decode_hex_digest(hex) {
        Ok(bytes) => bytes,
        Err(reason) => return Ok(Err(CursorRejection { reason })),
    };
    match verify_digest_at(connection, through_delivery, &expected)? {
        Ok(()) => Ok(Ok(())),
        Err(reason) => Ok(Err(CursorRejection { reason })),
    }
}

fn decode_cursor_wire(cursor: &DeliveryCursor) -> Result<CursorWire, String> {
    let bytes = BASE64URL_NOPAD
        .decode(cursor.as_str().as_bytes())
        .map_err(|_| "cursor is not valid base64url".to_owned())?;
    let wire: CursorWire =
        serde_json::from_slice(&bytes).map_err(|_| "cursor payload is malformed".to_owned())?;
    if wire.v != CURSOR_VERSION {
        return Err(format!("unsupported cursor version {}", wire.v));
    }
    Ok(wire)
}

fn decode_hex_digest(hex: &str) -> Result<[u8; DIGEST_LEN], String> {
    let bytes = HEXLOWER
        .decode(hex.as_bytes())
        .map_err(|_| "continuity digest is not valid lowercase hex".to_owned())?;
    if bytes.len() != DIGEST_LEN {
        return Err("continuity digest length is invalid".to_owned());
    }
    let mut out = [0u8; DIGEST_LEN];
    out.copy_from_slice(&bytes);
    Ok(out)
}

fn verify_digest_at(
    connection: &Connection,
    delivery_seq: u64,
    expected: &[u8; DIGEST_LEN],
) -> rusqlite::Result<Result<(), String>> {
    let stored: Option<Vec<u8>> = connection
        .prepare_cached("SELECT chain_digest FROM batch_deliveries WHERE delivery_seq = ?1")?
        .query_row([to_i64(delivery_seq)], |row| row.get(0))
        .optional()?;
    let Some(stored) = stored else {
        return Ok(Err(format!(
            "delivery sequence {delivery_seq} does not exist in committed history"
        )));
    };
    if stored.as_slice() != expected.as_slice() {
        return Ok(Err(format!(
            "committed delivery {delivery_seq} no longer matches cursor continuity digest"
        )));
    }
    Ok(Ok(()))
}

/// Computes the cumulative SHA-256 continuity digest for a delivery row.
///
/// Intentionally excludes `run_epoch` so clean writer-epoch migration preserves
/// cursor validity, while any Checkpoint rollback replacing a delivery breaks
/// the chain immediately.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit domain fields hashed in canonical order for SHA-256 continuity chain"
)]
#[must_use]
pub(crate) fn compute_chain_digest(
    prev_digest: &[u8],
    delivery_seq: u64,
    position: u64,
    crawl_request_id: Option<&str>,
    outcome_position: Option<u64>,
    kind: &str,
    attempt_superseded: bool,
    correlation_json: &str,
    record_refs_json: &str,
) -> [u8; DIGEST_LEN] {
    let mut hasher = Sha256::new();
    hasher.update(b"goodfetch-batch-chain-v1");
    hasher.update(prev_digest);
    hasher.update(delivery_seq.to_be_bytes());
    hasher.update(position.to_be_bytes());
    hash_opt_str(&mut hasher, crawl_request_id);
    hash_opt_u64(&mut hasher, outcome_position);
    hash_str(&mut hasher, kind);
    hasher.update([u8::from(attempt_superseded)]);
    hash_str(&mut hasher, correlation_json);
    hash_str(&mut hasher, record_refs_json);
    let digest = hasher.finalize();
    let mut out = [0u8; DIGEST_LEN];
    out.copy_from_slice(&digest);
    out
}

fn hash_str(hasher: &mut Sha256, text: &str) {
    hasher.update((text.len() as u64).to_be_bytes());
    hasher.update(text.as_bytes());
}

fn hash_opt_str(hasher: &mut Sha256, text: Option<&str>) {
    match text {
        Some(value) => {
            hasher.update([1u8]);
            hash_str(hasher, value);
        }
        None => hasher.update([0u8]),
    }
}

fn hash_opt_u64(hasher: &mut Sha256, value: Option<u64>) {
    match value {
        Some(n) => {
            hasher.update([1u8]);
            hasher.update(n.to_be_bytes());
        }
        None => hasher.update([0u8]),
    }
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
    let mut pos_num = first_raw;

    for input in inputs {
        let position = InputPosition(pos_num);
        pos_num += 1;

        let label = input.label.as_deref().unwrap_or(default_label);
        let checked_payload =
            match invariants
                .payloads()
                .check(label, input.payload.as_ref(), Some(work))
            {
                Ok(payload) => payload.map(Arc::new),
                Err(error) => {
                    let reason = error.message().to_owned();
                    let correlation = PositionCorrelation::InvalidInput {
                        reason: reason.clone(),
                    };
                    insert_position(
                        connection,
                        position,
                        &input.url,
                        &correlation,
                        PositionFields {
                            invalid_reason: Some(&reason),
                            ..PositionFields::default()
                        },
                    )?;
                    append_delivery(
                        connection,
                        DeliveryInsert {
                            position,
                            crawl_request_id: None,
                            outcome_position: None,
                            kind: BatchDeliveryKind::InvalidInput,
                            attempt_superseded: false,
                            correlation: &correlation,
                            record_refs: &[],
                        },
                    )?;
                    receipts.push(BatchInputReceipt {
                        position,
                        input_url: input.url.clone(),
                        correlation,
                    });
                    continue;
                }
            };

        let declared = Declared {
            method: &input.method,
            body: input.body.as_ref().map(HttpBody::bytes),
            key: input.key.as_deref(),
            keeps_fragment: invariants.keeps_fragment(label),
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
            connection, positions, invariants, policy, candidate, adding,
        )?;

        let correlation = match admitted.enqueued {
            Enqueued::Added { id, .. } => {
                let correlation = PositionCorrelation::Admitted {
                    crawl_request_id: CrawlRequestId(id.clone()),
                };
                insert_position(
                    connection,
                    position,
                    &input.url,
                    &correlation,
                    PositionFields {
                        crawl_request_id: Some(&id),
                        ..PositionFields::default()
                    },
                )?;
                correlation
            }
            Enqueued::NotAdded {
                reason: NotAddedReason::InvalidUrl,
                ..
            } => {
                let reason = "invalid URL".to_owned();
                let correlation = PositionCorrelation::InvalidInput {
                    reason: reason.clone(),
                };
                insert_position(
                    connection,
                    position,
                    &input.url,
                    &correlation,
                    PositionFields {
                        invalid_reason: Some(&reason),
                        ..PositionFields::default()
                    },
                )?;
                append_delivery(
                    connection,
                    DeliveryInsert {
                        position,
                        crawl_request_id: None,
                        outcome_position: None,
                        kind: BatchDeliveryKind::InvalidInput,
                        attempt_superseded: false,
                        correlation: &correlation,
                        record_refs: &[],
                    },
                )?;
                correlation
            }
            Enqueued::NotAdded {
                reason: NotAddedReason::Duplicate,
                ..
            } => {
                if let Some(proof) = admitted.duplicate_proof
                    && work_item_exists(connection, &proof.original_crawl_request_id)?
                {
                    let original_position =
                        position_of_crawl_request(connection, &proof.original_crawl_request_id)?;
                    let correlation = PositionCorrelation::DuplicateOf {
                        original_crawl_request_id: CrawlRequestId(
                            proof.original_crawl_request_id.clone(),
                        ),
                        original_position,
                        proof: AdmissionIdentityProof {
                            matched_identity: proof.matched_identity.clone(),
                        },
                    };
                    insert_position(
                        connection,
                        position,
                        &input.url,
                        &correlation,
                        PositionFields {
                            duplicate_of_request_id: Some(&proof.original_crawl_request_id),
                            duplicate_proof_identity: Some(&proof.matched_identity),
                            ..PositionFields::default()
                        },
                    )?;
                    // If the original already reached a terminal outcome,
                    // deliver this duplicate position immediately in the same tx.
                    if let Some(outcome_position) =
                        latest_outcome_position(connection, &proof.original_crawl_request_id)?
                    {
                        let record_refs =
                            record_refs_of(connection, &proof.original_crawl_request_id)?;
                        append_delivery(
                            connection,
                            DeliveryInsert {
                                position,
                                crawl_request_id: Some(&proof.original_crawl_request_id),
                                outcome_position: Some(outcome_position),
                                kind: BatchDeliveryKind::Outcome,
                                attempt_superseded: false,
                                correlation: &correlation,
                                record_refs: &record_refs,
                            },
                        )?;
                    }
                    correlation
                } else {
                    let correlation = PositionCorrelation::Refused {
                        reason: NotAddedReason::Duplicate,
                    };
                    let reason_text = reason_str(&NotAddedReason::Duplicate);
                    insert_position(
                        connection,
                        position,
                        &input.url,
                        &correlation,
                        PositionFields {
                            refusal_reason: Some(&reason_text),
                            ..PositionFields::default()
                        },
                    )?;
                    append_delivery(
                        connection,
                        DeliveryInsert {
                            position,
                            crawl_request_id: None,
                            outcome_position: None,
                            kind: BatchDeliveryKind::Refused,
                            attempt_superseded: false,
                            correlation: &correlation,
                            record_refs: &[],
                        },
                    )?;
                    correlation
                }
            }
            Enqueued::NotAdded { reason, .. } => {
                let reason_text = reason_str(&reason);
                let correlation = PositionCorrelation::Refused { reason };
                insert_position(
                    connection,
                    position,
                    &input.url,
                    &correlation,
                    PositionFields {
                        refusal_reason: Some(&reason_text),
                        ..PositionFields::default()
                    },
                )?;
                append_delivery(
                    connection,
                    DeliveryInsert {
                        position,
                        crawl_request_id: None,
                        outcome_position: None,
                        kind: BatchDeliveryKind::Refused,
                        attempt_superseded: false,
                        correlation: &correlation,
                        record_refs: &[],
                    },
                )?;
                correlation
            }
        };

        receipts.push(BatchInputReceipt {
            position,
            input_url: input.url.clone(),
            correlation,
        });
    }

    let upper_bound_delivery = max_delivery_seq(connection)?;
    Ok(BatchAdmitResult {
        first_position,
        upper_bound_delivery,
        receipts,
    })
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
    let Some(outcome_position) = latest_outcome_position(connection, crawl_request_id)? else {
        return Ok(());
    };
    let correlated: Vec<(u64, String, Option<i64>)> = connection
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
        .collect::<rusqlite::Result<_>>()?;
    if correlated.is_empty() {
        return Ok(());
    }
    let record_refs = record_refs_of(connection, crawl_request_id)?;
    let record_refs_json =
        serde_json::to_string(&record_refs).expect("invariant: DatasetRecordRef encodes as JSON");

    let (mut last_seq, mut prev_digest) = latest_chain_head(connection)?;
    for (position, correlation_json, prev_delivery) in correlated {
        let next_seq = last_seq + 1;
        let attempt_superseded = prev_delivery.is_some();
        let kind_str = kind_as_str(&BatchDeliveryKind::Outcome);
        let digest = compute_chain_digest(
            &prev_digest,
            next_seq,
            position,
            Some(crawl_request_id),
            Some(outcome_position),
            kind_str,
            attempt_superseded,
            &correlation_json,
            &record_refs_json,
        );
        connection
            .prepare_cached(
                "INSERT INTO batch_deliveries (
                     delivery_seq, position, crawl_request_id, outcome_position,
                     kind, attempt_superseded, correlation_json, record_refs_json, chain_digest
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?
            .execute((
                to_i64(next_seq),
                to_i64(position),
                Some(crawl_request_id),
                Some(to_i64(outcome_position)),
                kind_str,
                i64::from(attempt_superseded),
                &correlation_json,
                &record_refs_json,
                digest.as_slice(),
            ))?;
        connection
            .prepare_cached(
                "UPDATE batch_positions SET latest_delivery_seq = ?1 WHERE position = ?2",
            )?
            .execute((to_i64(next_seq), to_i64(position)))?;
        last_seq = next_seq;
        prev_digest = digest;
    }
    Ok(())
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
    let (through_delivery, digest) = latest_chain_head(connection)?;
    let through_digest = (through_delivery > 0).then(|| HEXLOWER.encode(&digest));
    Ok((through_delivery, through_digest, total_positions))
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
) -> rusqlite::Result<Vec<StoredSnapshotRow>> {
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
                Ok(StoredSnapshotRow {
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

#[derive(Default)]
struct PositionFields<'a> {
    crawl_request_id: Option<&'a str>,
    duplicate_of_request_id: Option<&'a str>,
    duplicate_proof_identity: Option<&'a str>,
    refusal_reason: Option<&'a str>,
    invalid_reason: Option<&'a str>,
}

struct DeliveryInsert<'a> {
    position: InputPosition,
    crawl_request_id: Option<&'a str>,
    outcome_position: Option<u64>,
    kind: BatchDeliveryKind,
    attempt_superseded: bool,
    correlation: &'a PositionCorrelation,
    record_refs: &'a [DatasetRecordRef],
}

fn insert_position(
    connection: &Connection,
    position: InputPosition,
    input_url: &str,
    correlation: &PositionCorrelation,
    fields: PositionFields<'_>,
) -> rusqlite::Result<()> {
    let correlation_json =
        serde_json::to_string(correlation).expect("invariant: PositionCorrelation encodes as JSON");
    connection
        .prepare_cached(
            "INSERT INTO batch_positions (
                 position, input_url, correlation_json, crawl_request_id,
                 duplicate_of_request_id, duplicate_proof_identity,
                 refusal_reason, invalid_reason, latest_delivery_seq
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL)",
        )?
        .execute((
            to_i64(position.get()),
            input_url,
            &correlation_json,
            fields.crawl_request_id,
            fields.duplicate_of_request_id,
            fields.duplicate_proof_identity,
            fields.refusal_reason,
            fields.invalid_reason,
        ))?;
    Ok(())
}

fn append_delivery(connection: &Connection, insert: DeliveryInsert<'_>) -> rusqlite::Result<u64> {
    let (last_seq, prev_digest) = latest_chain_head(connection)?;
    let next_seq = last_seq + 1;
    let correlation_json = serde_json::to_string(insert.correlation)
        .expect("invariant: PositionCorrelation encodes as JSON");
    let record_refs_json = serde_json::to_string(insert.record_refs)
        .expect("invariant: DatasetRecordRef encodes as JSON");
    let kind_str = kind_as_str(&insert.kind);
    let digest = compute_chain_digest(
        &prev_digest,
        next_seq,
        insert.position.get(),
        insert.crawl_request_id,
        insert.outcome_position,
        kind_str,
        insert.attempt_superseded,
        &correlation_json,
        &record_refs_json,
    );
    connection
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
            &correlation_json,
            &record_refs_json,
            digest.as_slice(),
        ))?;
    connection
        .prepare_cached("UPDATE batch_positions SET latest_delivery_seq = ?1 WHERE position = ?2")?
        .execute((to_i64(next_seq), to_i64(insert.position.get())))?;
    Ok(next_seq)
}

fn latest_chain_head(connection: &Connection) -> rusqlite::Result<(u64, [u8; DIGEST_LEN])> {
    let row: Option<(i64, Vec<u8>)> = connection
        .prepare_cached(
            "SELECT delivery_seq, chain_digest FROM batch_deliveries
             ORDER BY delivery_seq DESC LIMIT 1",
        )?
        .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let Some((seq, bytes)) = row else {
        return Ok((0, ZERO_DIGEST));
    };
    let mut digest = ZERO_DIGEST;
    if bytes.len() == DIGEST_LEN {
        digest.copy_from_slice(&bytes);
    }
    Ok((parse_u64(seq), digest))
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
