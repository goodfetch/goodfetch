//! Build provenance, cache-state independence, guarantee parity, clean-stop
//! accounting, recovery capability, version-track separation, and default
//! pacing override types for Layer 3 competitive trials (Spec #4749, #4790).
//!
//! Kept in `types::provenance` (zero internal crate dependencies) so
//! `trial_schema`, `views`, `stats`, `compare`, `first_party`, `publish`,
//! and `release_gate` share one canonical wire contract.

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use serde::{Deserialize, Serialize};

use super::{ExecutionClass, PageCacheMode, SandboxCondition};

/// Required shipped Linux musl target triple for publishable first-party
/// comparative binaries (Spec #4749, #4790).
pub const SHIPPED_LINUX_MUSL_TARGET: &str = "x86_64-unknown-linux-musl";

/// Evidence proving whether requested OS executable page-cache conditioning
/// was actually applied before measurement (`#4790`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ExecutableCacheEvidence {
    /// No cold or warm executable page-cache state was claimed (`Unchanged`).
    #[default]
    NotRequired,
    /// Executable page-cache conditioning was applied and verified by `method`.
    Verified {
        /// Effective page-cache mode confirmed on the host.
        applied: PageCacheMode,
        /// Verification mechanism (for example `"posix_fadvise_dontneed"`, `"drop_caches"`, `"prewarm_read"`).
        method: String,
    },
    /// Cold or warm executable page-cache state was claimed without verifiable evidence.
    Missing {
        /// Human-readable reason executable cache evidence was absent.
        reason: String,
    },
    /// Applied executable page-cache state disagreed with the requested state.
    Mismatched {
        /// Requested executable page-cache mode.
        requested: PageCacheMode,
        /// Observed/applied executable page-cache mode.
        applied: PageCacheMode,
    },
}

/// Independent HTTP/browser document-cache state (`#4790`), kept orthogonal
/// to process lifecycle (`cold`/`warm`) and OS executable [`PageCacheMode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DocumentCacheState {
    /// Fresh, empty document/response cache at trial start.
    Cold,
    /// Pre-populated document/response cache at trial start.
    Warm,
    /// Document/response caching explicitly disabled or bypassed.
    Bypassed,
}

impl DocumentCacheState {
    /// Stable kebab-case label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Cold => "cold",
            Self::Warm => "warm",
            Self::Bypassed => "bypassed",
        }
    }
}

/// Unavoidable extra clean-stop work performed during a simple visit (`#4790`,
/// ADR 0142). Must always be counted inside the trial's reported wall and CPU
/// totals rather than subtracted out.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnavoidableCleanStopWork {
    /// Extra wall-clock duration in milliseconds attributable to mandatory clean stop.
    pub extra_wall_ms: f64,
    /// Extra CPU time in seconds attributable to mandatory clean stop.
    pub extra_cpu_seconds: f64,
    /// Extra storage/flush I/O operations performed during mandatory clean stop.
    #[serde(default)]
    pub extra_io_ops: u64,
    /// Must be `true` for publishable claims: proves the extra work is included in
    /// the trial's reported totals rather than subtracted or hidden.
    pub included_in_totals: bool,
    /// Human-readable explanation of the clean-stop work (for example run-state flush).
    pub reason: String,
}

/// Whether a tool implements the recovery capability required by a task (`#4790`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RecoveryCapability {
    /// Tool supports the required recovery guarantee (for example `"clean-stop-checkpoint"`).
    Supported {
        /// Name of the recovery mechanism exercised.
        mode: String,
    },
    /// Tool lacks the required recovery guarantee and must be excluded from
    /// comparative ranking rather than scored as faster.
    Lacking {
        /// Required recovery capability that is absent.
        required: String,
        /// Explicit capability-gap explanation.
        reason: String,
    },
}

/// Separates historical instruction/legacy comparison baselines from current
/// functional comparison versions so the two tracks are never mixed (`#4790`,
/// ADR 0134 line 162).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonVersionTrack {
    /// Historical pinned baseline track.
    Historical,
    /// Current functional comparison track.
    Functional,
}

impl ComparisonVersionTrack {
    /// Stable `snake_case` label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Historical => "historical",
            Self::Functional => "functional",
        }
    }
}

/// Declared pacing-only override permitted at `GuaranteeAxis::Default` while
/// preserving every normal-work control intact (`#4790`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultPacingOverride {
    /// Declared per-domain delay override in milliseconds (for example `Some(0)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_delay_ms: Option<u64>,
    /// Declared per-domain concurrency override (for example `Some(16)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_domain_concurrency: Option<u32>,
    /// `true` iff all non-pacing normal-work controls remained at Default settings.
    pub normal_work_preserved: bool,
    /// Any non-pacing control found weakened at `Default` (must be empty).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub weakened_non_pacing_controls: Vec<String>,
}

/// Canonical inputs for the plan, run ledger and public reports. Do not
/// include transient addresses, paths, observations or trial outcomes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobInputs {
    /// Original page count before a scenario supplied its own task count.
    pub requested_pages: u64,
    /// Caller-provided worker ceiling before scenario and tool limits.
    pub requested_concurrency: u32,
    /// Site generation and block randomization seed.
    pub seed: u64,
    /// Discarded jobs per warm worker before measurement. Always zero for cold.
    pub warmup_iterations: u32,
    /// Logical origin and path, without the ephemeral serving port.
    pub target: String,
    /// Job timeout supplied to the adapter, in milliseconds.
    pub timeout_ms: u64,
    /// Whether this job must consult the site's robots policy.
    pub respect_robots: bool,
    /// Whether the task requires JavaScript execution.
    pub render_js: bool,
    /// Whether article content must be materialized.
    pub extract_main_content: bool,
    /// Shared task parameters including action plan, deadlines and guard mode.
    pub controls: BTreeMap<String, serde_json::Value>,
}

/// Lifetime configured for a native HTTP client or a robots policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HttpScope {
    /// This state is disabled.
    Disabled,
    /// Separate state for each request.
    Request,
    /// State is confined to this job.
    Job,
    /// A process can retain state across jobs.
    Process,
    /// State can be shared beyond one process.
    Shared,
}

/// Native client settings, kept separate from assigned inputs. An unknown
/// value is never interpreted as an enforced zero or a disabled cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpClientSettings {
    /// Worker ceiling applied by the driver.
    pub worker_limit: Option<u32>,
    /// Maximum admitted page attempts when the adapter enforces a cap.
    pub page_budget: Option<u64>,
    /// Per-request timeout, independent of the job deadline.
    pub request_timeout_ms: Option<u64>,
    /// Additional application retries per page.
    pub retry_limit: Option<u32>,
    /// Additional HTTP transport retries within one dispatch.
    pub transport_retry_limit: Option<u32>,
    /// Owner of the HTTP session or transport pool.
    pub client_scope: Option<HttpScope>,
    /// Owner of robots policy state.
    pub policy_scope: Option<HttpScope>,
    /// Observed or explicitly disabled HTTP response cache at job start.
    pub document_cache: Option<DocumentCacheState>,
}

/// Client-side dispatches are distinct from callbacks and site arrivals.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpClientEvidence {
    /// Admitted page dispatches before network I/O, including application
    /// retries. Excludes robots lookups and redirects within a dispatch.
    pub page_attempts: Option<u64>,
    /// Pages refused before dispatch by the local attempt budget.
    pub budget_rejections: Option<u64>,
    /// Actual native controls, including partial disclosures.
    pub settings: HttpClientSettings,
}

#[cfg(test)]
impl HttpClientEvidence {
    pub(crate) fn fixture(workers: u32, timeout_ms: u64) -> Box<Self> {
        Box::new(Self {
            page_attempts: None,
            budget_rejections: None,
            settings: HttpClientSettings {
                worker_limit: Some(workers),
                page_budget: None,
                request_timeout_ms: Some(timeout_ms),
                retry_limit: Some(0),
                transport_retry_limit: None,
                client_scope: Some(HttpScope::Job),
                policy_scope: Some(HttpScope::Disabled),
                document_cache: Some(DocumentCacheState::Bypassed),
            },
        })
    }
}

/// Inputs and independent observations for one attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrialWorkload {
    /// Host clock just before the cold process launch. Warm jobs have no launch origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_unix_micros: Option<u64>,
    /// Settings assigned to the adapter before starting work.
    #[serde(flatten)]
    pub inputs: JobInputs,
    /// Prior dispatches that passed the independent workload and delivery checks in this session.
    pub verified_warmups: u32,
    /// Effective service options observed outside the adapter process.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub service_options: BTreeMap<String, String>,
    /// Settings and attempts returned by a native HTTP client, when available.
    pub http_client: Option<Box<HttpClientEvidence>>,
    /// Independent request counts when observations were available.
    pub traffic: Option<SiteTraffic>,
    /// Adapter verdict before independent checks. Missing when the process
    /// returned no result, for example after a timeout.
    pub adapter_reported_success: Option<bool>,
    /// Adapter's own browser launch declaration, absent if there was no output.
    /// This is distinct from the independent browser process observations.
    pub adapter_reported_browser_launch: Option<bool>,
}

/// Observed site traffic, independent of the configured worker limit.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteTraffic {
    /// First admitted document of the 1,000-page site, in host Unix microseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_request_unix_micros: Option<u64>,
    /// Server monotonic time between successful documents 100 and 900, in microseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steady_span_micros: Option<u64>,
    /// All site requests, including redirects and retries.
    pub total_requests: u64,
    /// Requests for the case itself. Excludes automatic icons and robots.txt.
    pub case_requests: u64,
    /// Origins visited without a fresh robots.txt request after any lookup in
    /// this warm Default session, even when the policy returned HTTP 404.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub prior_robots_lookups: BTreeSet<String>,
    /// Origins visited without another policy request after an earlier
    /// successful read in this warm Default session. This records the
    /// observation without asserting that a client used a cached response.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub prior_policy_origins: BTreeSet<String>,
    /// Maximum simultaneous in-flight requests when observable.
    pub peak_inflight: Option<u64>,
    /// Simultaneous requests by origin. Omitted for origins with incomplete timings.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub peak_inflight_by_host: BTreeMap<String, u64>,
    /// Request count per origin.
    pub requests_by_host: BTreeMap<String, u64>,
    /// Robots requests per origin, including unsuccessful attempts.
    pub robots_by_host: BTreeMap<String, u64>,
}

/// Compile-time metadata emitted by a shipped Product executable on
/// `--build-info-json` (spec #4660, tickets #4716 and #4717).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShippedBinaryBuildInfo {
    /// Compiled global allocator (`mimalloc`, `system`, etc.).
    pub allocator: String,
    /// Cargo build profile (`release`, `debug`, etc.).
    pub profile: String,
    /// Lowercase SHA-256 hex digest of the active PGO profile, or `None` when PGO is off.
    pub pgo_corpus_sha256: Option<String>,
    /// Whether linker symbol ordering was enabled at link time.
    pub symbol_ordering: bool,
    /// Rust compilation target triple.
    pub target_triple: String,
    /// Git commit SHA baked into the binary at build time.
    pub commit_sha: String,
    /// Whether the source tree had uncommitted changes when built.
    pub tree_dirty: bool,
}

/// Identity and build settings probed from a Product before launching a trial.
/// Retain both probes with the raw observations so they can be checked without
/// access to the original executable or the summary report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShippedProductBuild {
    /// Product returned by the executable's version probe.
    pub product: Product,
    /// Product version returned by the same probe.
    pub version: ProductVersion,
    /// Build metadata from that executable.
    pub build_info: ShippedBinaryBuildInfo,
}

/// Auditable build, cache, sandbox, guarantee, recovery, version-track, and
/// pacing provenance attached to a [`crate::trial_schema::Layer3TrialRecord`]
/// (`#4790`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TrialProvenance {
    /// Isolation at collection time. An absent class can never certify a strict run.
    pub execution_class: Option<ExecutionClass>,
    /// Why this observation cannot support a comparison, fixed before warmup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub descriptive_reason: Option<String>,
    /// Planned inputs and independent observation evidence for this job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload: Option<TrialWorkload>,
    /// Product identity and compile settings for a shipped first-party executable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shipped_build: Option<Box<ShippedProductBuild>>,
    /// Target triple baked into the measured binary (for example `x86_64-unknown-linux-musl`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_target_triple: Option<String>,
    /// Canonical filesystem path of the measured binary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_path: Option<String>,
    /// Content SHA-256 digest of the measured binary (detects undeclared reuse across axes/arms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_sha256: Option<String>,
    /// `true` only when sharing one binary across distinct sibling arms on the same compile axis
    /// was explicitly declared (cross-axis `Base`/`Peak` reuse is always rejected).
    #[serde(default)]
    pub declared_shared_binary: bool,
    /// `true` when the trial fell back to an in-process linked engine instead of a shipped binary.
    #[serde(default)]
    pub used_linked_fallback: bool,
    /// `true` when a binary was reused across axes or products without declaration.
    #[serde(default)]
    pub undeclared_binary_reuse: bool,
    /// Requested OS executable page-cache state (`cold`, `warm`, `unchanged`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_executable_cache: Option<PageCacheMode>,
    /// Evidence confirming whether executable page-cache conditioning ran.
    #[serde(default)]
    pub executable_cache_evidence: ExecutableCacheEvidence,
    /// Independent HTTP/browser document-cache state (`cold`, `warm`, `bypassed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_cache_state: Option<DocumentCacheState>,
    /// Expected Chromium renderer sandbox condition for browser trials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_browser_sandbox: Option<SandboxCondition>,
    /// Observed Chromium renderer sandbox condition for browser trials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_browser_sandbox: Option<SandboxCondition>,
    /// Every guarantee explicitly declared and active for this trial.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub declared_guarantees: Vec<String>,
    /// Every guarantee required by the task / claim specification.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_guarantees: Vec<String>,
    /// Unavoidable extra clean-stop work counted inside the trial's totals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavoidable_clean_stop_work: Option<UnavoidableCleanStopWork>,
    /// Whether the arm supports the task's required recovery guarantee.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_capability: Option<RecoveryCapability>,
    /// Version track (`historical` vs `functional`) preventing cross-track mixing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_track: Option<ComparisonVersionTrack>,
    /// Declared pacing-only override at `GuaranteeAxis::Default`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_pacing_override: Option<DefaultPacingOverride>,
}

/// Typed category of provenance or configuration-parity defect (`#4790`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvenanceViolationKind {
    /// Publishable `strict-exclusive` trial lacked required `TrialProvenance` evidence.
    MissingTrialProvenance,
    /// A trial came from a development run or omitted its acquisition class.
    ExecutionClass,
    /// First-party binary was not compiled for the shipped Linux musl target.
    WrongBinaryTarget,
    /// Publishable run fell back to in-process linked execution instead of the shipped binary.
    LinkedFallbackDisallowed,
    /// Same executable was reused across distinct axes or products without declaration.
    UndeclaredBinaryReuse,
    /// Claimed executable page-cache state lacked verifiable host evidence or mismatched.
    MissingExecutableCacheEvidence,
    /// Browser sandbox state mismatched the expected contract or paired peer arm.
    MismatchedBrowserSandbox,
    /// One or more required guarantees were undeclared or mismatched between paired arms.
    MissingDeclaredGuarantees,
    /// Unavoidable clean-stop work was excluded from or inconsistent with reported trial totals.
    ExcludedCleanStopWork,
    /// Tool lacked a required recovery capability and cannot be ranked comparatively.
    LackingRequiredRecovery,
    /// Historical and functional comparison versions were mixed in the same family or pair.
    MixedVersionTrack,
    /// A `Default` guarantee row weakened non-pacing normal-work controls beyond the pacing override.
    UnauthorizedDefaultWorkWeakening,
    /// Cold, warm, and document-cache states were mixed within a cell or paired block.
    MixedCacheStates,
    /// Claimed Spider HTTP rows omitted one of `system`, `jemalloc`, or `mimalloc` under identical guarantees.
    IncompleteSpiderAllocatorSet,
    /// Claimed Spider HTTP primary arm did not match the workload-preselected documented primary allocator.
    WrongSpiderPrimaryAllocator,
}

impl ProvenanceViolationKind {
    /// Stable `snake_case` label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::MissingTrialProvenance => "missing_trial_provenance",
            Self::ExecutionClass => "execution_class",
            Self::WrongBinaryTarget => "wrong_binary_target",
            Self::LinkedFallbackDisallowed => "linked_fallback_disallowed",
            Self::UndeclaredBinaryReuse => "undeclared_binary_reuse",
            Self::MissingExecutableCacheEvidence => "missing_executable_cache_evidence",
            Self::MismatchedBrowserSandbox => "mismatched_browser_sandbox",
            Self::MissingDeclaredGuarantees => "missing_declared_guarantees",
            Self::ExcludedCleanStopWork => "excluded_clean_stop_work",
            Self::LackingRequiredRecovery => "lacking_required_recovery",
            Self::MixedVersionTrack => "mixed_version_track",
            Self::UnauthorizedDefaultWorkWeakening => "unauthorized_default_work_weakening",
            Self::MixedCacheStates => "mixed_cache_states",
            Self::IncompleteSpiderAllocatorSet => "incomplete_spider_allocator_set",
            Self::WrongSpiderPrimaryAllocator => "wrong_spider_primary_allocator",
        }
    }
}

/// One provenance or configuration-parity defect recorded by [`ProvenanceAudit`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenanceViolation {
    /// Typed violation category.
    pub kind: ProvenanceViolationKind,
    /// Arm identifier where the defect was observed.
    pub arm: String,
    /// Family / scenario where the defect was observed.
    pub family: String,
    /// Actionable human-readable diagnostic.
    pub message: String,
}

/// Tool transparently excluded from comparative ranking because it lacks a
/// required recovery capability (`#4790`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedRecoveryTool {
    /// Excluded arm identifier.
    pub arm: String,
    /// Scenario / family identifier.
    pub family: String,
    /// Required recovery guarantee that was missing.
    pub required: String,
    /// Human-readable capability-gap reason.
    pub reason: String,
}

/// Complete provenance audit result across a set of raw trials (`#4790`).
///
/// Under [`ExecutionClass::StrictExclusive`], any violation renders the claim
/// ineligible and non-publishable. Under [`ExecutionClass::DevIsolated`],
/// exploratory raw trials remain preserved (`preserved_exploratory_trials`)
/// with `publishable = false` and `claim_eligible = false`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenanceAudit {
    /// Execution class audited.
    pub execution_class: ExecutionClass,
    /// `true` iff `execution_class.publishable()` and zero violations exist.
    pub publishable: bool,
    /// `true` iff every provenance and configuration-parity prerequisite passed.
    pub claim_eligible: bool,
    /// Count of active exploratory trials preserved when `execution_class == DevIsolated`.
    pub preserved_exploratory_trials: usize,
    /// Every provenance or configuration-parity defect detected.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub violations: Vec<ProvenanceViolation>,
    /// Tools transparently excluded for lacking required recovery guarantees.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_tools: Vec<ExcludedRecoveryTool>,
}
