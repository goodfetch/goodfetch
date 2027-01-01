//! Shared Layer 3 competitive trial NDJSON schema, full pairing keys,
//! invalidation state, and non-destructive interleaved `--redo` ledger
//! (spec #4144, ticket #4173).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::collie_actions::{ActionTrialVerdict, CollieActionSummary};
use crate::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
use crate::open_loop::histogram::HdrHistogramSnapshot;
use crate::types::{
    DeliveryTiming, NetworkLatencyProfile, ProcessTreeUsage, RenderedLifetimeEvidence,
    TrialProvenance, TrialWorkload, WitnessEligibility,
};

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
    /// Stable host identity digest (`HostIdentityHard` SHA-256 fingerprint).
    pub host_id: String,
    /// Deterministic workload configuration digest preventing cross-workload pairing.
    pub workload_digest: String,
    /// Declared workload size (for example page or item count) preventing cross-size collisions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_size: Option<u64>,
    /// Allocation strategy (`system`, `jemalloc`, `mimalloc`, etc.) for this arm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allocator: Option<String>,
    /// Settings/controls profile label or digest distinguishing configurations beyond `guarantee_axis`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_profile: Option<String>,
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

/// Explicit planned-block join key preventing positional pairing across
/// mismatched hosts, lifecycles, workloads, or task IDs (`#4444`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PlannedBlockJoinKey {
    /// Experiment / campaign identifier.
    pub experiment: String,
    /// ADR 0025 family / scenario name preventing cross-family block collisions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    /// Deterministic `HostIdentityHard` SHA-256 hash.
    pub host_hard_hash: String,
    /// Symmetric adapter lifecycle (`cold` or `warm`).
    pub lifecycle: LifecycleKind,
    /// Deterministic workload digest.
    pub workload_digest: String,
    /// Declared workload size (for example page count).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_size: Option<u64>,
    /// Compile axis (`base` or `peak`).
    pub compile_axis: CompileAxis,
    /// Guarantee axis (`default` or `matched`).
    pub guarantee_axis: GuaranteeAxis,
    /// Settings/controls profile distinguishing configurations beyond `guarantee_axis`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_profile: Option<String>,
    /// Active worker concurrency for the cell.
    pub concurrency: u32,
    /// Paired interleaved block ordinal (`0..B`).
    pub block: u32,
    /// Task identifier inside the block.
    pub task_id: String,
}

/// Mandatory typed invalidation reason required whenever re-running a block via
/// interleaved `--redo` (`#4444`).
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ValueEnum,
)]
#[serde(rename_all = "snake_case")]
#[value(rename_all = "snake_case")]
pub enum RedoInvalidationReason {
    /// Quiet-host contract was breached before or during the original block.
    HostInvalidated,
    /// Network shaper calibration or loopback transport fault invalidated the block.
    NetworkShaperInvalidated,
    /// External harness or infrastructure fault prevented clean trial completion.
    InfrastructureFault,
}

impl RedoInvalidationReason {
    /// Canonical `snake_case` wire and CLI representation.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::HostInvalidated => "host_invalidated",
            Self::NetworkShaperInvalidated => "network_shaper_invalidated",
            Self::InfrastructureFault => "infrastructure_fault",
        }
    }
}

impl fmt::Display for RedoInvalidationReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl FromStr for RedoInvalidationReason {
    type Err = TrialLedgerError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "host_invalidated" => Ok(Self::HostInvalidated),
            "network_shaper_invalidated" => Ok(Self::NetworkShaperInvalidated),
            "infrastructure_fault" => Ok(Self::InfrastructureFault),
            other => Err(TrialLedgerError::InvalidRedo {
                detail: format!(
                    "untyped or unknown --redo reason `{other}` (expected `host_invalidated`, `network_shaper_invalidated`, or `infrastructure_fault`)"
                ),
            }),
        }
    }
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

    /// Recheck warmup evidence on replay even if the stored invalidation
    /// was lost. Keep the first cause when the host already rejected a job.
    pub(crate) fn with_preparation(&self, job: Option<&TrialWorkload>) -> Self {
        if self.is_valid()
            && let Some(job) = job
            && job.verified_warmups != job.inputs.warmup_iterations
        {
            return Self::InvalidatedOracle {
                reason: format!(
                    "verified {} of {} warmup jobs",
                    job.verified_warmups, job.inputs.warmup_iterations
                ),
            };
        }
        self.clone()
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
    /// Active network latency profile (`none`, `rtt-0`, `rtt-20`, `rtt-100`, `rtt-300`).
    pub network_profile: NetworkLatencyProfile,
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
    /// Optional separate client-process resource usage (for example a TypeScript
    /// or Python driver process outside the engine tree) charged alongside `usage` (`#4789`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_usage: Option<ProcessTreeUsage>,
    /// Optional external/third-party service charge in USD (proxy, API, or model fee),
    /// kept strictly separate from normalized compute and dedicated host rental (`#4789`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_service_charge_usd: Option<crate::types::Metric<f64>>,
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
    /// Mandatory typed invalidation reason recorded whenever `redo_generation > 0`
    /// or when a record is archived by `--redo`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redo_reason: Option<RedoInvalidationReason>,
    /// Optional extraction quality F1 score joined from Spec 4's corpus scorer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extraction_f1: Option<f64>,
    /// Optional extraction ROUGE-LSum score joined from Spec 4's corpus scorer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extraction_rouge_lsum: Option<f64>,
    /// Optional Collie actionability & Guard-off Provenance telemetry (`#2440`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collie_actions: Option<CollieActionSummary>,
    /// Optional lifecycle delivery timing milestones (first result, last consumed,
    /// mandatory close, and steady-state rate; `#4775`, `#4776`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_timing: Option<DeliveryTiming>,
    /// Independent witness eligibility status (`#4776`).
    #[serde(default)]
    pub witness_eligibility: WitnessEligibility,
    /// Auditable rendered browser lifetime, process start identity, opening cost,
    /// and identity-configuration evidence (`#4778`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendered_lifetime: Option<RenderedLifetimeEvidence>,
    /// Independent per-task action witness verdict separating tool replies,
    /// refusals, verified effects, forced-dispatch guarantees, and invalid
    /// observations (`#4779`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_witness: Option<ActionTrialVerdict>,
    /// Auditable build, cache, sandbox, guarantee, recovery, version-track, and
    /// default-pacing provenance (`#4790`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<TrialProvenance>,
    /// Structured Level 3 anti-bot `W8` trial evidence (Fingerprint method,
    /// engine, Access mode, build age, and factual Rung 1/2 outcomes; `#4675`,
    /// ADR 0035, ADR 0150).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub antibot_w8: Option<crate::antibot_w8::AntibotW8TrialEvidence>,
}

/// Named canonical sort key for [`Layer3TrialRecord`] ensuring deterministic
/// row-permutation invariance across every view and statistical estimator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CanonicalSortKey<'a> {
    pub campaign: &'a str,
    pub family: &'a str,
    pub host_id: &'a str,
    pub lifecycle: LifecycleKind,
    pub workload_digest: &'a str,
    pub workload_size: Option<u64>,
    pub compile_axis: CompileAxis,
    pub guarantee_axis: GuaranteeAxis,
    pub settings_profile: Option<&'a str>,
    pub concurrency: u32,
    pub block: u32,
    pub task: &'a str,
    pub arm: &'a str,
    pub allocator: Option<&'a str>,
    pub product_version: &'a str,
    pub commit: &'a str,
    pub redo_generation: u32,
    pub attempt_id: &'a str,
}

impl Layer3TrialRecord {
    /// Returns `true` when the record is active (not archived by a later `--redo`).
    #[must_use]
    pub const fn is_active(&self) -> bool {
        !self.archived
    }

    /// An isolated diagnostic oracle failure stays on its own row. Host and
    /// network breaches and live descendants can contaminate other arms.
    pub(crate) fn invalidates_campaign(&self) -> bool {
        self.is_active()
            && (self.surviving_children != 0
                || match self.invalidation {
                    InvalidationState::Valid => false,
                    InvalidationState::InvalidatedHost { .. }
                    | InvalidationState::InvalidatedNetwork { .. } => true,
                    InvalidationState::InvalidatedOracle { .. } => !self.is_descriptive(),
                })
    }

    /// Rates and host charges require an observed, positive wall window on every attempt.
    pub(crate) fn has_measured_window(&self) -> bool {
        if !self.window_ms.is_finite() || self.window_ms <= 0.0 {
            return false;
        }
        // Open-loop dispatches and components can have independent windows.
        // Each recorded adapter job uses one clock for all three fields.
        if self
            .provenance
            .as_ref()
            .is_none_or(|p| p.workload.is_none())
        {
            return true;
        }
        let matches_window = |ms: f64| {
            ms.is_finite()
                && ms > 0.0
                && (self.window_ms - ms).abs() <= 8.0 * f64::EPSILON * self.window_ms
        };
        matches_window(self.wall_ms) && matches_window(self.usage.wall_seconds * 1_000.0)
    }

    /// The process can time out before opening a browser. Zero credit and
    /// absent launch evidence are both required to retain it as a failure.
    pub(crate) fn failed_before_browser_launch(&self) -> bool {
        matches!(self.family.as_str(), "browser" | "rendered")
            && self.failure_before_activity().is_some()
    }

    fn failure_before_activity(&self) -> Option<&TrialWorkload> {
        let proof = self.provenance.as_ref()?;
        let work = proof.workload.as_ref()?;
        ((self.timed_out || self.failed_reason.is_some())
            && self.verified_results == 0
            && self.false_success_count == 0
            && self.rendered_lifetime.is_none()
            && proof.observed_browser_sandbox.is_none()
            && work.adapter_reported_success != Some(true)
            && work.adapter_reported_browser_launch != Some(true)
            && work.traffic.as_ref().is_none_or(|t| {
                t.case_requests == 0
                    && t.total_requests == 0
                    && t.requests_by_host.is_empty()
                    && t.robots_by_host.is_empty()
                    && t.prior_robots_lookups.is_empty()
                    && t.prior_policy_origins.is_empty()
                    && t.peak_inflight.is_none_or(|peak| peak == 0)
                    && t.peak_inflight_by_host.is_empty()
                    && t.first_request_unix_micros.is_none()
                    && t.steady_span_micros.is_none()
            }))
        .then_some(work)
    }

    /// No response cache can be observed if the process failed before
    /// answering or making a request. HTTP requires a witnessed empty log.
    pub(crate) fn unanswered_cold_failure(&self) -> bool {
        self.lifecycle == LifecycleKind::Cold
            && self.surviving_children == 0
            && self.invalidation.is_valid()
            && self.has_measured_window()
            && self.witness_eligibility.is_eligible()
            && self
                .provenance
                .as_ref()
                .is_some_and(|p| p.document_cache_state.is_none())
            && self.failure_before_activity().is_some_and(|work| {
                let family = self.family.as_str();
                let http = crate::types::is_http_scenario(family);
                work.adapter_reported_success.is_none()
                    && work.adapter_reported_browser_launch.is_none()
                    && work.http_client.is_none()
                    && (matches!(family, "browser" | "rendered")
                        || (http && work.traffic.is_some()))
            })
    }

    // A non-timeout exit without a response still fails correctness.
    fn unanswered_cold_timeout(&self) -> bool {
        self.timed_out && self.unanswered_cold_failure()
    }

    pub(crate) fn has_oracle_failure(&self) -> bool {
        !self.oracle_ok && !self.unanswered_cold_timeout()
    }

    pub(crate) fn has_work_mismatch(&self) -> bool {
        !self.same_work_ok && !self.unanswered_cold_timeout()
    }

    /// Returns `true` when the record belongs to a descriptive Proving ground
    /// site-ledger observation pass (`#2439`, `#4883`) that confers no
    /// comparative Standing, measured target, or reference timing.
    #[must_use]
    pub fn is_descriptive_site_ledger(&self) -> bool {
        crate::types::is_descriptive_site_ledger_family(&self.family)
    }

    /// Descriptive trials remain in the ledger without contributing to claims.
    #[must_use]
    pub fn is_descriptive(&self) -> bool {
        self.is_descriptive_site_ledger()
            || self
                .provenance
                .as_ref()
                .is_some_and(|p| p.descriptive_reason.is_some())
            || self
                .key
                .settings_profile
                .as_deref()
                .and_then(crate::types::descriptive_controls)
                .is_some()
    }

    /// Returns `true` when an attached `action_witness` recorded an invalid
    /// observation, plan-count mismatch, forced-dispatch contract violation,
    /// site-contradicted success, or tool failure (`#4791`).
    #[must_use]
    pub fn has_action_witness_failure(&self) -> bool {
        self.action_witness.as_ref().is_some_and(|v| {
            !v.forced_dispatch_contract_ok
                || v.totals.invalid_observation > 0
                || !v.totals.reconciles_to_plan()
                || v.totals.reported_success_contradicted_by_site > 0
                || v.totals.tool_failed > 0
        })
    }

    pub(crate) fn delivery_invalidation(&self) -> InvalidationState {
        self.invalidation
            .with_preparation(self.provenance.as_ref().and_then(|p| p.workload.as_ref()))
    }

    /// Returns `true` when this trial passed preparation, correctness, witness, and teardown
    /// checks without failing or timing out, so its `verified_results` may enter
    /// the verified delivery divisor (`#4789`).
    #[must_use]
    pub fn is_verified_delivery(&self) -> bool {
        !self.timed_out
            && self.delivery_invalidation().is_valid()
            && self.same_work_ok
            && self.oracle_ok
            && self.witness_eligibility.is_eligible()
            && !self.has_action_witness_failure()
            && self.failed_reason.is_none()
            && self.false_success_count == 0
            && self.surviving_children == 0
            && self.verified_results > 0
    }

    /// Returns `true` when the trial failed, timed out, violated `same_work`,
    /// failed the independent oracle, failed action witness verification, or
    /// leaked surviving child processes.
    ///
    /// Such blocks are never retried (`watch::retried` is deleted) and enter
    /// paired-block inference with worst rank alongside completion rate.
    #[must_use]
    pub fn is_failed_or_disqualified(&self) -> bool {
        !self.is_verified_delivery()
    }

    /// Returns the explicit planned-block join key for this trial record.
    #[must_use]
    pub fn planned_block_join_key(&self) -> PlannedBlockJoinKey {
        PlannedBlockJoinKey {
            experiment: self.key.campaign.clone(),
            family: Some(self.family.clone()),
            host_hard_hash: self.key.host_id.clone(),
            lifecycle: self.lifecycle,
            workload_digest: self.key.workload_digest.clone(),
            workload_size: self.key.workload_size,
            compile_axis: self.key.compile_axis,
            guarantee_axis: self.key.guarantee_axis,
            settings_profile: self.key.settings_profile.clone(),
            concurrency: self.key.concurrency,
            block: self.key.block,
            task_id: self.key.task.clone(),
        }
    }

    /// Deterministic canonical sort key ensuring bit-identical row-permutation
    /// invariance across every view and statistical estimator.
    #[must_use]
    pub fn canonical_sort_key(&self) -> CanonicalSortKey<'_> {
        CanonicalSortKey {
            campaign: self.key.campaign.as_str(),
            family: self.family.as_str(),
            host_id: self.key.host_id.as_str(),
            lifecycle: self.lifecycle,
            workload_digest: self.key.workload_digest.as_str(),
            workload_size: self.key.workload_size,
            compile_axis: self.key.compile_axis,
            guarantee_axis: self.key.guarantee_axis,
            settings_profile: self.key.settings_profile.as_deref(),
            concurrency: self.key.concurrency,
            block: self.key.block,
            task: self.key.task.as_str(),
            arm: self.key.arm.as_str(),
            allocator: self.key.allocator.as_deref(),
            product_version: self.key.product_version.as_str(),
            commit: self.key.commit.as_str(),
            redo_generation: self.redo_generation,
            attempt_id: self.key.attempt_id.as_str(),
        }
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
    /// A block combines independent runs or has an incomplete replacement history.
    #[error("invalid trial history: {detail}")]
    InvalidHistory {
        /// Broken relationship between the rows in a block.
        detail: String,
    },
    /// Invalid or non-interleaved `--redo` request (fail closed).
    #[error("interleaved --redo rejected: {detail}")]
    InvalidRedo { detail: String },
}

/// Parses newline-delimited JSON (`NDJSON`) into [`Layer3TrialRecord`] rows.
///
/// # Errors
///
/// Rejects malformed lines and incomplete or mixed trial histories.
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
        if rec.redo_generation > 0 && rec.redo_reason.is_none() {
            return Err(TrialLedgerError::InvalidRedo {
                detail: format!(
                    "NDJSON line {} has redo_generation={} without a typed redo_reason",
                    idx + 1,
                    rec.redo_generation
                ),
            });
        }
        records.push(rec);
    }
    validate_history(&records)?;
    Ok(records)
}

/// In-memory consumers can receive a selection of active trials after the
/// source histories have been checked. Keep each block in one invocation,
/// with a separate source allowed for the previous release.
pub(crate) fn validate_active_identities(
    trials: &[Layer3TrialRecord],
) -> Result<(), TrialLedgerError> {
    let mut invocations = BTreeMap::new();
    for row in trials.iter().filter(|row| row.is_active()) {
        validate_product(row)?;
        let invocation = row.key.run_id.as_str();
        let historical = row.key.arm.ends_with("@previous");
        let first = invocations
            .entry((redo_block_key(row), historical))
            .or_insert(invocation);
        if invocation.trim().is_empty() || invocation != *first {
            return Err(TrialLedgerError::InvalidHistory {
                detail: format!(
                    "{} block {} lacks a single invocation",
                    row.family, row.key.block
                ),
            });
        }
    }
    Ok(())
}

fn validate_product(row: &Layer3TrialRecord) -> Result<(), TrialLedgerError> {
    use crate::types::ArmProductKind;
    let base = row
        .key
        .arm
        .strip_suffix("@previous")
        .unwrap_or(&row.key.arm);
    let control = row.is_descriptive()
        && base == row.key.arm
        && match row.family.as_str() {
            crate::collie_actions::COLLIE_SCENARIO_NAME => {
                crate::collie_actions::collie_scenario_rows()
                    .iter()
                    .any(|entry| entry.arm == base && entry.competitor == row.product)
            }
            family if crate::antibot_w8::is_w8_scenario(family) => {
                crate::antibot_w8::w8_arm_base_competitor(base) == Some(row.product.as_str())
            }
            _ => false,
        };
    let valid = !base.trim().is_empty()
        && !base.ends_with("@previous")
        && (base == row.product
            || control
            || matches!(
                (ArmProductKind::from_arm(base), row.product.as_str()),
                (ArmProductKind::Collie, "collie") | (ArmProductKind::Foxhound, "foxhound")
            ));
    if !valid {
        return Err(TrialLedgerError::InvalidHistory {
            detail: format!(
                "arm `{}` cannot supply results for product `{}`",
                row.key.arm, row.product
            ),
        });
    }
    Ok(())
}

/// Validate each invocation before filtering archived rows or joining the
/// current release to a historical source. Historical sources can carry a
/// different run ID even when their campaign names coincide.
pub(crate) fn validate_history(trials: &[Layer3TrialRecord]) -> Result<(), TrialLedgerError> {
    let mut groups = BTreeMap::<_, BTreeMap<u32, Vec<&Layer3TrialRecord>>>::new();
    for row in trials {
        validate_product(row)?;
        let historical = row.key.arm.ends_with("@previous");
        groups
            .entry((redo_block_key(row), historical))
            .or_default()
            .entry(row.redo_generation)
            .or_default()
            .push(row);
    }
    for ((key, _), generations) in groups {
        check_generations(&generations).map_err(|detail| TrialLedgerError::InvalidHistory {
            detail: format!("{} block {}: {detail}", key.family, key.block),
        })?;
    }
    Ok(())
}

fn check_generations(
    generations: &BTreeMap<u32, Vec<&Layer3TrialRecord>>,
) -> Result<(), &'static str> {
    let mut seen = BTreeSet::new();
    let mut original = None;
    let mut prior_reason = None;
    for (index, (&generation, rows)) in generations.iter().enumerate() {
        let first = rows[0];
        let archived = index + 1 != generations.len();
        if generation as usize != index || first.archived != archived {
            return Err("only a contiguous history ending in one active generation is valid");
        }
        let invocation = first.key.run_id.as_str();
        if invocation.trim().is_empty() || !seen.insert(invocation) {
            return Err("each generation requires a distinct invocation");
        }
        if (generation > 0) != first.redo_seed.is_some()
            || (archived || generation > 0) != first.redo_reason.is_some()
            || archived != first.archived_at_utc.is_some()
            || first
                .archived_at_utc
                .as_deref()
                .is_some_and(|s| s.trim().is_empty())
        {
            return Err("incomplete or unexpected archive, seed or reason");
        }
        // An archived row records why it was superseded. Only the final
        // replacement still carries the reason for the preceding transition.
        if !archived && first.redo_reason != prior_reason {
            return Err("the replacement and superseded generation disagree on the reason");
        }
        prior_reason = first.redo_reason;
        let mut tasks = BTreeSet::new();
        for row in rows {
            if row.key.run_id != invocation
                || row.archived != archived
                || row.archived_at_utc != first.archived_at_utc
                || row.redo_reason != first.redo_reason
                || row.redo_seed != first.redo_seed
            {
                return Err("arms mix invocations or replacement histories");
            }
            if generations.len() > 1 && !tasks.insert((TrialArm::from(*row), row.key.task.as_str()))
            {
                return Err("duplicate arm and task in replacement history");
            }
        }
        if let Some(expected) = &original {
            if *expected != tasks {
                return Err("replacement changed the set of arms, builds or tasks");
            }
        } else {
            original = Some(tasks);
        }
    }
    Ok(())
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

/// Arm identity independent of invocation, attempt, task and block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TrialArm<'a> {
    pub(crate) name: &'a str,
    allocator: Option<&'a str>,
    product: &'a str,
    version: &'a str,
    commit: &'a str,
    target: Option<&'a str>,
    binary_sha256: Option<&'a str>,
}

impl<'a> From<&'a Layer3TrialRecord> for TrialArm<'a> {
    fn from(record: &'a Layer3TrialRecord) -> Self {
        let provenance = record.provenance.as_ref();
        Self {
            name: &record.key.arm,
            allocator: record.key.allocator.as_deref(),
            product: &record.product,
            version: &record.key.product_version,
            commit: &record.key.commit,
            target: provenance.and_then(|p| p.binary_target_triple.as_deref()),
            binary_sha256: provenance.and_then(|p| p.binary_sha256.as_deref()),
        }
    }
}

/// Cell-block scope key targeted by a non-destructive interleaved `--redo`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct RedoBlockKey<'a> {
    network_profile: NetworkLatencyProfile,
    descriptive: bool,
    campaign: &'a str,
    family: &'a str,
    host_id: &'a str,
    lifecycle: LifecycleKind,
    workload_digest: &'a str,
    workload_size: Option<u64>,
    compile_axis: CompileAxis,
    guarantee_axis: GuaranteeAxis,
    settings_profile: Option<&'a str>,
    concurrency: u32,
    block: u32,
}

#[derive(Default)]
struct RedoBlock<'a> {
    tasks: BTreeSet<(TrialArm<'a>, &'a str)>,
    generation: u32,
}

fn index_redo_blocks<'a>(
    records: impl Iterator<Item = &'a Layer3TrialRecord>,
) -> Result<BTreeMap<RedoBlockKey<'a>, RedoBlock<'a>>, TrialLedgerError> {
    let mut blocks = BTreeMap::new();
    for record in records {
        let key = redo_block_key(record);
        let block = blocks.entry(key).or_insert_with(RedoBlock::default);
        if !record.is_active() || !block.tasks.insert((record.into(), &record.key.task)) {
            return Err(TrialLedgerError::InvalidRedo {
                detail: format!(
                    "inactive or duplicate task `{}` for arm `{}` in block {} of family `{}`",
                    record.key.task, record.key.arm, key.block, key.family
                ),
            });
        }
        block.generation = block.generation.max(record.redo_generation);
    }
    Ok(blocks)
}

/// Applies a non-destructive, interleaved `--redo` batch to an existing trial ledger.
///
/// Unlike legacy `xtask::compare::run::redo` (which deleted earlier rows via
/// `earlier.retain(...)` and re-ran a single arm without re-interleaving), this:
/// 1. Refuses any `--redo` block that does not re-run every arm originally present
///    in that block (enforcing interleaved paired re-execution),
/// 2. Requires a typed [`RedoInvalidationReason`] (`host_invalidated`,
///    `network_shaper_invalidated`, or `infrastructure_fault`),
/// 3. Archives superseded originals (`archived = true`, `archived_at_utc = Some(...)`,
///    `redo_reason = Some(reason)`) without deleting a single original record,
/// 4. Stamps `redo_generation = max_prev + 1`, `redo_seed = Some(redo_seed)`, and
///    `redo_reason = Some(reason)` on the appended redo records.
///
/// # Errors
///
/// Returns [`TrialLedgerError::InvalidRedo`] if `redo_records` is empty, lacks
/// a typed invalidation reason, lacks multiple distinct arms for a comparative
/// block, or changes the exact set of active tasks, builds or allocators.
pub fn apply_interleaved_redo(
    existing: &[Layer3TrialRecord],
    redo_records: &[Layer3TrialRecord],
    archived_at_utc: &str,
    redo_seed: u64,
    redo_reason: Option<RedoInvalidationReason>,
) -> Result<Vec<Layer3TrialRecord>, TrialLedgerError> {
    let reason = redo_reason.ok_or_else(|| TrialLedgerError::InvalidRedo {
        detail: "missing typed --redo invalidation reason (expected `host_invalidated`, `network_shaper_invalidated`, or `infrastructure_fault`)".to_owned(),
    })?;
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

    validate_history(existing)?;
    let mut replacements = index_redo_blocks(redo_records.iter())?;
    let originals = index_redo_blocks(existing.iter().filter(|record| record.is_active()))?;
    for (key, replacement) in &mut replacements {
        let Some(original) = originals.get(key) else {
            return Err(TrialLedgerError::InvalidRedo {
                detail: format!(
                    "no active block {} in family `{}` matches the requested work",
                    key.block, key.family
                ),
            });
        };
        let mut arms = replacement.tasks.iter().map(|(arm, _)| arm.name);
        if !key.descriptive
            && let Some(first) = arms.next()
            && arms.all(|name| first == name)
        {
            return Err(TrialLedgerError::InvalidRedo {
                detail: format!(
                    "block {} in family `{}` must re-run both arms interleaved",
                    key.block, key.family
                ),
            });
        }
        if replacement.tasks != original.tasks {
            return Err(TrialLedgerError::InvalidRedo {
                detail: format!(
                    "block {} in family `{}` must preserve the exact arms, builds, allocators and tasks",
                    key.block, key.family
                ),
            });
        }
        replacement.generation =
            original
                .generation
                .checked_add(1)
                .ok_or_else(|| TrialLedgerError::InvalidRedo {
                    detail: format!("redo generation overflow for block {}", key.block),
                })?;
    }

    let mut merged = Vec::with_capacity(existing.len() + redo_records.len());
    for rec in existing {
        let mut cloned = rec.clone();
        if cloned.is_active() && replacements.contains_key(&redo_block_key(rec)) {
            cloned.archived = true;
            cloned.archived_at_utc = Some(archived_at_utc.to_owned());
            cloned.redo_reason = Some(reason);
        }
        merged.push(cloned);
    }

    for rec in redo_records {
        let mut cloned = rec.clone();
        let bk = redo_block_key(rec);
        cloned.archived_at_utc = None;
        cloned.redo_generation = replacements[&bk].generation;
        cloned.redo_seed = Some(redo_seed);
        cloned.redo_reason = Some(reason);
        merged.push(cloned);
    }

    validate_history(&merged)?;
    Ok(merged)
}

fn redo_block_key(rec: &Layer3TrialRecord) -> RedoBlockKey<'_> {
    RedoBlockKey {
        network_profile: rec.network_profile,
        descriptive: rec.is_descriptive(),
        campaign: rec.key.campaign.as_str(),
        family: rec.family.as_str(),
        host_id: rec.key.host_id.as_str(),
        lifecycle: rec.lifecycle,
        workload_digest: rec.key.workload_digest.as_str(),
        workload_size: rec.key.workload_size,
        compile_axis: rec.key.compile_axis,
        guarantee_axis: rec.key.guarantee_axis,
        settings_profile: rec.key.settings_profile.as_deref(),
        concurrency: rec.key.concurrency,
        block: rec.key.block,
    }
}
