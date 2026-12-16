//! Opaque [`DeliveryCursor`] encoding/decoding and SHA-256 continuity-chain
//! verification (spec #4753, #4819, #4820).
//!
//! The chain digest intentionally excludes `run_epoch` so clean writer-epoch
//! migration preserves cursor validity, while any Checkpoint rollback that
//! replaces committed delivery history immediately invalidates older cursors.

use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use goodfetch_protocol::foxhound::batch::DeliveryCursor;
use goodfetch_protocol::run::RunId;
use rusqlite::{Connection, OptionalExtension as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

const CURSOR_VERSION: u8 = 1;
pub(super) const DIGEST_LEN: usize = 32;
pub(super) const ZERO_DIGEST: [u8; DIGEST_LEN] = [0u8; DIGEST_LEN];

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

/// Formats a raw 32-byte chain digest as lowercase hex for pinned snapshot tokens.
#[must_use]
pub(super) fn encode_digest_hex(digest: &[u8]) -> String {
    HEXLOWER.encode(digest)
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
    let seq = i64::try_from(delivery_seq).unwrap_or(i64::MAX);
    let stored: Option<Vec<u8>> = connection
        .prepare_cached("SELECT chain_digest FROM batch_deliveries WHERE delivery_seq = ?1")?
        .query_row([seq], |row| row.get(0))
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
