//! Shared Layer 3 competitive trial NDJSON schema, full pairing keys,
//! invalidation state, and non-destructive interleaved `--redo` ledger
//! (spec #4144, ticket #4173).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::collie_actions::CollieActionSummary;
use crate::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
use crate::open_loop::histogram::HdrHistogramSnapshot;
use crate::types::ProcessTreeUsage;

/// Schema version stamped on every Layer 3 NDJSON trial record.
pub const LAYER3_TRIAL_SCHEMA_VERSION: &str = "goodfetch-bench.layer3.trial.v1";

/// Full canonical pairing key identifying one competitive trial attempt.
///
/// Fixing legacy bugs B and C, pairing strictly includes `concurrency`,
/// `compile_axis`, `guarantee_axis`, `block`, `task`, and `arm` so blocks never
/// pair across concurrencies or silently drop experimental dimensions.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PairingKey {
    /// Campaign identifier (for example `baseline-0` or `rc-0.1.0`).
    pub campaign: String,
    /// Goodfetch Product version or competitor release string.
    pub product_version: String,
    /// Git commit SHA of the tested repository tree.
    pub commit: String,
    /// Unique run identifier for the campaign invocation.
    pub run_id: String,
    /// Stable host identity digest (`HostIdentity` fingerprint or label).
    pub host_id: String,
    /// Compile axis (`base` or `peak`).
    pub compile_axis: CompileAxis,
    /// Guarantee axis (`default` or `matched`).
    pub guarantee_axis: GuaranteeAxis,
    /// Active worker concurrency for the cell.
    pub concurrency: u32,
    /// Paired interleaved block ordinal (`0..B`).
    pub block: u32,
    /// Task identifier inside the block (allows multi-task blocks).
    pub task: String,
    /// Arm identifier (`foxhound`, `collie`, `spider`, `crawlee-js`, etc.).
    pub arm: String,
    /// Unique attempt identifier for auditability and `--redo` lineage.
    pub attempt_id: String,
}

/// Fail-closed invalidation state carried by raw trials and propagated to every
/// derived view, Standing, and `release-gate` decision.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum InvalidationState {
    /// No host, network, or oracle invalidation occurred.
    #[default]
    Valid,
    /// Quiet-host contract was breached before or during the block.
    InvalidatedHost {
        /// Specific host calm breach reason.
        reason: String,
    },
    /// Network shaper calibration or loopback transport was compromised.
    InvalidatedNetwork {
        /// Specific network invalidation reason.
        reason: String,
    },
    /// Proving ground oracle or `same_work` contract was invalidated.
    InvalidatedOracle {
        /// Specific oracle invalidation reason.
        reason: String,
    },
}

impl InvalidationState {
    /// Returns `true` when the record or derived view is valid.
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        matches!(self, Self::Valid)
    }

    /// Combines two invalidation states, preserving the first non-valid breach.
    #[must_use]
    pub fn combine(&self, other: &Self) -> Self {
        if self.is_valid() {
            other.clone()
        } else {
            self.clone()
        }
    }

    /// Stable machine-readable label.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Valid => "valid",
            Self::InvalidatedHost { .. } => "invalidated_host",
            Self::InvalidatedNetwork { .. } => "invalidated_network",
            Self::InvalidatedOracle { .. } => "invalidated_oracle",
        }
    }

    /// Human-readable reason when invalidated.
    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Valid => None,
            Self::InvalidatedHost { reason }
            | Self::InvalidatedNetwork { reason }
            | Self::InvalidatedOracle { reason } => Some(reason.as_str()),
        }
    }
}

/// Optional coordinated-omission-free open-loop timestamps attached to a trial.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenLoopTimestamps {
    /// Scheduled request arrival timestamp in nanoseconds from window start.
    pub scheduled_at_ns: u64,
    /// Actual work start timestamp in nanoseconds from window start.
    pub started_at_ns: u64,
    /// Work completion timestamp in nanoseconds from window start.
    pub finished_at_ns: u64,
    /// Queue depth observed at arrival.
    pub queue_depth: u64,
}

/// One raw Layer 3 NDJSON trial record emitted by the competitive engine.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "serialized NDJSON trial contract exposes independent boolean verification and archive flags"
)]
pub struct Layer3TrialRecord {
    /// Schema version string (`goodfetch-bench.layer3.trial.v1`).
    pub schema_version: String,
    /// Full canonical pairing key.
    #[serde(flatten)]
    pub key: PairingKey,
    /// ADR 0025 family / scenario name (`raw`, `polite`, `rendered`, `extraction`, `browser`, etc.).
    pub family: String,
    /// Product under evaluation (`foxhound`, `collie`, or competitor identifier).
    pub product: String,
    /// Symmetric adapter lifecycle (`cold` or `warm`).
    pub lifecycle: LifecycleKind,
    /// True wall-clock cell window duration in milliseconds for the block/arm
    /// (fixes legacy bug B: never replaced with summed task wall durations).
    pub window_ms: f64,
    /// Individual task wall-clock duration in milliseconds.
    pub wall_ms: f64,
    /// Independently verified result count from the Proving ground oracle.
    pub verified_results: u64,
    /// Count of adapter-claimed successes refuted by the independent oracle.
    #[serde(default)]
    pub false_success_count: u64,
    /// Whether the trial satisfied the `same_work` equivalence contract.
    pub same_work_ok: bool,
    /// Whether the independent Proving ground oracle passed.
    pub oracle_ok: bool,
    /// Whether the trial timed out and was killed by `HostBackend`.
    #[serde(default)]
    pub timed_out: bool,
    /// Non-empty failure detail when the trial failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_reason: Option<String>,
    /// Externally measured whole-process-tree resource usage from `HostBackend`.
    pub usage: ProcessTreeUsage,
    /// Surviving child process count after teardown (`0` required).
    #[serde(default)]
    pub surviving_children: u32,
    /// Optional open-loop arrival timestamps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_loop: Option<OpenLoopTimestamps>,
    /// Optional merged `HdrHistogram` snapshot for request/page latencies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_histogram: Option<HdrHistogramSnapshot>,
    /// Invalidation status propagated to every derived view and `release-gate`.
    #[serde(default)]
    pub invalidation: InvalidationState,
    /// Whether this record was archived (superseded) by a non-destructive `--redo`.
    #[serde(default)]
    pub archived: bool,
    /// RFC 3339 UTC timestamp recorded when superseded by `--redo`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at_utc: Option<String>,
    /// Redo generation (`0` for original campaign run, `1+` for interleaved `--redo`).
    #[serde(default)]
    pub redo_generation: u32,
    /// Fresh randomization seed used when interleaving a `--redo` generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redo_seed: Option<u64>,
    /// Optional extraction quality F1 score joined from Spec 4's corpus scorer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extraction_f1: Option<f64>,
    /// Optional extraction ROUGE-LSum score joined from Spec 4's corpus scorer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extraction_rouge_lsum: Option<f64>,
    /// Optional Collie actionability & Guard-off Provenance telemetry (`#2440`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collie_actions: Option<CollieActionSummary>,
}

impl Layer3TrialRecord {
    /// Returns `true` when the record is active (not archived by a later `--redo`).
    #[must_use]
    pub const fn is_active(&self) -> bool {
        !self.archived
    }

    /// Returns `true` when the trial failed, timed out, violated `same_work`,
    /// failed the independent oracle, or leaked surviving child processes.
    ///
    /// Such blocks are never retried (`watch::retried` is deleted) and enter
    /// paired-block inference with worst rank alongside completion rate.
    #[must_use]
    pub fn is_failed_or_disqualified(&self) -> bool {
        self.timed_out
            || !self.same_work_ok
            || !self.oracle_ok
            || self.failed_reason.is_some()
            || self.surviving_children > 0
            || self.verified_results == 0
    }

    /// Deterministic canonical sort key ensuring bit-identical row-permutation
    /// invariance across every view and statistical estimator.
    #[must_use]
    pub fn canonical_sort_key(
        &self,
    ) -> (
        &str,
        &str,
        CompileAxis,
        GuaranteeAxis,
        u32,
        u32,
        &str,
        &str,
        u32,
        &str,
    ) {
        (
            self.key.campaign.as_str(),
            self.family.as_str(),
            self.key.compile_axis,
            self.key.guarantee_axis,
            self.key.concurrency,
            self.key.block,
            self.key.task.as_str(),
            self.key.arm.as_str(),
            self.redo_generation,
            self.key.attempt_id.as_str(),
        )
    }
}

/// Typed errors for parsing NDJSON trial ledgers and applying `--redo`.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum TrialLedgerError {
    /// JSON parsing error on a specific NDJSON line.
    #[error("invalid NDJSON trial record on line {line}: {source}")]
    JsonLine {
        line: usize,
        #[source]
        source: serde_json::Error,
    },
    /// Invalid or non-interleaved `--redo` request (fail closed).
    #[error("interleaved --redo rejected: {detail}")]
    InvalidRedo { detail: String },
}

/// Parses newline-delimited JSON (`NDJSON`) into [`Layer3TrialRecord`] rows.
///
/// # Errors
///
/// Returns [`TrialLedgerError::JsonLine`] on the first malformed line.
pub fn parse_ndjson(raw: &str) -> Result<Vec<Layer3TrialRecord>, TrialLedgerError> {
    let mut records = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec: Layer3TrialRecord =
            serde_json::from_str(trimmed).map_err(|source| TrialLedgerError::JsonLine {
                line: idx + 1,
                source,
            })?;
        records.push(rec);
    }
    Ok(records)
}

/// Serializes [`Layer3TrialRecord`] rows as deterministic NDJSON (one record per line).
///
/// # Errors
///
/// Returns [`serde_json::Error`] if serialization fails.
pub fn serialize_ndjson(records: &[Layer3TrialRecord]) -> Result<String, serde_json::Error> {
    let mut out = String::new();
    for rec in records {
        out.push_str(&serde_json::to_string(rec)?);
        out.push('\n');
    }
    Ok(out)
}

/// Cell-block scope key targeted by a non-destructive interleaved `--redo`.
type RedoBlockKey = (String, String, CompileAxis, GuaranteeAxis, u32, u32);

/// Applies a non-destructive, interleaved `--redo` batch to an existing trial ledger.
///
/// Unlike legacy `xtask::compare::run::redo` (which deleted earlier rows via
/// `earlier.retain(...)` and re-ran a single arm without re-interleaving), this:
/// 1. Refuses any `--redo` block that does not re-run every arm originally present
///    in that block (enforcing interleaved paired re-execution),
/// 2. Archives superseded originals (`archived = true`, `archived_at_utc = Some(...)`)
///    without deleting a single original record,
/// 3. Stamps `redo_generation = max_prev + 1` and `redo_seed = Some(redo_seed)` on
///    the appended redo records.
///
/// # Errors
///
/// Returns [`TrialLedgerError::InvalidRedo`] if `redo_records` is empty, lacks
/// multiple interleaved arms for any redone block, or omits any original arm.
pub fn apply_interleaved_redo(
    existing: &[Layer3TrialRecord],
    redo_records: &[Layer3TrialRecord],
    archived_at_utc: &str,
    redo_seed: u64,
) -> Result<Vec<Layer3TrialRecord>, TrialLedgerError> {
    if redo_records.is_empty() {
        return Err(TrialLedgerError::InvalidRedo {
            detail: "redo batch must contain at least one interleaved block".to_owned(),
        });
    }
    if archived_at_utc.trim().is_empty() {
        return Err(TrialLedgerError::InvalidRedo {
            detail: "archived_at_utc timestamp must not be empty".to_owned(),
        });
    }

    let mut redo_arms_by_block: BTreeMap<RedoBlockKey, BTreeSet<&str>> = BTreeMap::new();
    for rec in redo_records {
        redo_arms_by_block
            .entry(redo_block_key(rec))
            .or_default()
            .insert(rec.key.arm.as_str());
    }

    let mut existing_arms_by_block: BTreeMap<RedoBlockKey, BTreeSet<&str>> = BTreeMap::new();
    let mut max_gen_by_block: BTreeMap<RedoBlockKey, u32> = BTreeMap::new();
    for rec in existing.iter().filter(|r| r.is_active()) {
        let bk = redo_block_key(rec);
        existing_arms_by_block
            .entry(bk.clone())
            .or_default()
            .insert(rec.key.arm.as_str());
        let entry = max_gen_by_block.entry(bk).or_insert(0);
        *entry = (*entry).max(rec.redo_generation);
    }

    for (bk, new_arms) in &redo_arms_by_block {
        if new_arms.len() < 2 {
            return Err(TrialLedgerError::InvalidRedo {
                detail: format!(
                    "block {} in family `{}` only re-ran arm(s) {:?}; --redo must re-run both arms interleaved",
                    bk.5, bk.1, new_arms
                ),
            });
        }
        if let Some(prev_arms) = existing_arms_by_block.get(bk) {
            let missing: Vec<&str> = prev_arms.difference(new_arms).copied().collect();
            if !missing.is_empty() {
                return Err(TrialLedgerError::InvalidRedo {
                    detail: format!(
                        "block {} in family `{}` omitted existing arm(s) {:?}; --redo must re-interleave every arm",
                        bk.5, bk.1, missing
                    ),
                });
            }
        }
    }

    let mut merged = Vec::with_capacity(existing.len() + redo_records.len());
    for rec in existing {
        let mut cloned = rec.clone();
        if cloned.is_active() && redo_arms_by_block.contains_key(&redo_block_key(&cloned)) {
            cloned.archived = true;
            cloned.archived_at_utc = Some(archived_at_utc.to_owned());
        }
        merged.push(cloned);
    }

    for rec in redo_records {
        let mut cloned = rec.clone();
        let bk = redo_block_key(&cloned);
        let prev_gen = max_gen_by_block.get(&bk).copied().unwrap_or(0);
        cloned.archived = false;
        cloned.archived_at_utc = None;
        cloned.redo_generation = prev_gen.saturating_add(1);
        cloned.redo_seed = Some(redo_seed);
        merged.push(cloned);
    }

    Ok(merged)
}

fn redo_block_key(rec: &Layer3TrialRecord) -> RedoBlockKey {
    (
        rec.key.campaign.clone(),
        rec.family.clone(),
        rec.key.compile_axis,
        rec.key.guarantee_axis,
        rec.key.concurrency,
        rec.key.block,
    )
}
