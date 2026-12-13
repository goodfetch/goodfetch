//! Build provenance, cache-state independence, guarantee parity, clean-stop
//! accounting, recovery capability, version-track separation, and default
//! pacing override types for Layer 3 competitive trials (Spec #4749, #4790).
//!
//! Kept in `types::provenance` (zero internal crate dependencies) so
//! `trial_schema`, `views`, `stats`, `compare`, `first_party`, `publish`,
//! and `release_gate` share one canonical wire contract.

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

/// Auditable build, cache, sandbox, guarantee, recovery, version-track, and
/// pacing provenance attached to a [`crate::trial_schema::Layer3TrialRecord`]
/// (`#4790`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TrialProvenance {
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
