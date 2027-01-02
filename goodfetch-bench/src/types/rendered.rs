//! Auditable rendered browser lifetime, process start identity, opening cost,
//! per-page rendered identity, and lending/isolation evidence types (`#4778`).
//!
//! Kept in `types::rendered` (zero internal crate dependencies) so `adapter`,
//! `trial_schema`, `witness`, `first_party`, `compare`, and `validate` share
//! one canonical wire representation without expanding the module graph.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Metric, MissingReason, PageCacheMode};

/// Canonical OS process identity pairing PID with kernel start-time ticks and
/// optional boot ID so PID reuse can never spoof a persistent process (`#4778`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ProcessStartIdentity {
    /// OS process identifier.
    pub pid: u32,
    /// Kernel start time in clock ticks since boot (Linux `/proc/<pid>/stat` field 22),
    /// or `None` on platforms where start-time ticks are unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time_ticks: Option<u64>,
    /// Host boot identifier (Linux `/proc/sys/kernel/random/boot_id`) when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
}

impl ProcessStartIdentity {
    /// Returns `true` iff both records identify the exact same live OS process
    /// instance (same PID, identical `start_time_ticks`, and identical `boot_id`).
    ///
    /// Asymmetric `Some`/`None` fields return `false` (fail-closed) so an
    /// unverified record cannot spoof identity parity with a probed process,
    /// while `None == None` still matches on non-Linux hosts without `/proc`.
    #[must_use]
    pub fn same_instance(&self, other: &Self) -> bool {
        self.pid == other.pid
            && self.start_time_ticks == other.start_time_ticks
            && self.boot_id == other.boot_id
    }
}

/// Browser cache integrity verification mode (`browser_cache.verify`, ADR 0143).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum BrowserCacheVerifyMode {
    /// Walk file stat metadata and re-digest only when a build record changed (default).
    #[default]
    Changed,
    /// Digest the entire browser build on every launch.
    EveryLaunch,
}

impl BrowserCacheVerifyMode {
    /// Stable protocol wire value (`"changed"` or `"every_launch"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Changed => "changed",
            Self::EveryLaunch => "every_launch",
        }
    }

    /// Parses a wire value (`"changed"` or `"every_launch"`).
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "changed" => Some(Self::Changed),
            "every_launch" => Some(Self::EveryLaunch),
            _ => None,
        }
    }
}

/// Observed browser process lifetime across jobs (`#4778`, Spec `#4745` story 6).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum BrowserLifetimeScope {
    /// One or more browser processes persisted across consecutive jobs.
    ReusedAcrossJobs,
    /// A fresh browser process set was launched for this job.
    #[default]
    FreshPerJob,
    /// No browser process was launched.
    None,
}

/// Observed Session reuse scope across or within jobs (`#4778`, Spec `#4745` story 6).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SessionReuseScope {
    /// Sessions persisted across consecutive jobs.
    ReusedAcrossJobs,
    /// Fresh isolated Session(s) opened for this job.
    #[default]
    FreshPerJob,
    /// One intentional public Session shared across concurrent Pages within this job.
    SharedWithinJob,
    /// No browser Session was opened.
    None,
}

/// Separated browser opening costs (ADR 0143 line 68, `#4778`):
/// CPU use, storage bytes read, and elapsed opening time are never conflated.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserOpeningMetrics {
    /// CPU time in seconds spent verifying cache and opening browser process(es).
    pub cpu_seconds: Metric<f64>,
    /// Bytes read from storage / browser cache during opening (e.g. `/proc/<pid>/io`).
    pub bytes_read: Metric<u64>,
    /// Elapsed wall-clock time in milliseconds for browser/pool opening.
    pub elapsed_opening_ms: Metric<f64>,
    /// Active `browser_cache.verify` mode during opening.
    pub cache_verify_mode: BrowserCacheVerifyMode,
    /// Count of full Browser cache digests (`C7.cache_digests`) performed, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_digests: Option<u64>,
}

impl Default for BrowserOpeningMetrics {
    fn default() -> Self {
        Self {
            cpu_seconds: Metric::Missing(MissingReason::NoSamplesCollected {}),
            bytes_read: Metric::Missing(MissingReason::NoSamplesCollected {}),
            elapsed_opening_ms: Metric::Missing(MissingReason::NoSamplesCollected {}),
            cache_verify_mode: BrowserCacheVerifyMode::Changed,
            cache_digests: None,
        }
    }
}

/// Distinct identity configuration profiles for rendered comparisons (`#4778`, Spec `#4745`).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum RenderedIdentityProfile {
    /// Foxhound's actual shipped defaults (`on_demand`, `session_concurrency = 1`,
    /// `contexts_per_process = 8`, `page_reuse = true`, `spare_page = live`).
    #[default]
    ActualDefaults,
    /// One public Session shared by all concurrent Pages in the requested trial.
    SharedPublicIdentity,
    /// One intentional shared public identity serving sixteen concurrent Pages.
    SharedPublicIdentitySixteenPages,
    /// Sixteen separate isolated identities (one browser context per Session),
    /// with rotation held fixed while varying browser process count.
    SixteenSeparateIdentities,
}

impl RenderedIdentityProfile {
    /// Stable `snake_case` identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ActualDefaults => "actual_defaults",
            Self::SharedPublicIdentity => "shared_public_identity",
            Self::SharedPublicIdentitySixteenPages => "shared_public_16_pages",
            Self::SixteenSeparateIdentities => "sixteen_separate_identities",
        }
    }

    /// Parses a `snake_case` profile name.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "actual_defaults" => Some(Self::ActualDefaults),
            "shared_public_identity" => Some(Self::SharedPublicIdentity),
            "shared_public_16_pages" | "shared_public_identity_sixteen_pages" => {
                Some(Self::SharedPublicIdentitySixteenPages)
            }
            "sixteen_separate_identities" => Some(Self::SixteenSeparateIdentities),
            _ => None,
        }
    }
}

/// Session rotation thresholds held fixed across browser process-count sweeps (`#4778`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SessionRotationSettings {
    /// `session.pool.max_uses` (default 50).
    pub max_uses: u64,
    /// `session.pool.max_age` in milliseconds (default 3,000,000 = 50 min).
    pub max_age_ms: u64,
    /// `session.pool.max_error_score` (default 3).
    pub max_error_score: u64,
}

impl Default for SessionRotationSettings {
    fn default() -> Self {
        Self {
            max_uses: 50,
            max_age_ms: 3_000_000,
            max_error_score: 3,
        }
    }
}

/// Disclosed effective settings for one rendered identity configuration (`#4778`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RenderedIdentityEffectiveSettings {
    /// Named identity configuration profile.
    pub profile: RenderedIdentityProfile,
    /// `session.pool.growth` (`"on_demand"` or `"eager"`).
    pub session_pool_growth: String,
    /// `session.pool.session_concurrency` (`Some(1)` for isolated identities; `None` for shared public).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_pool_concurrency: Option<u32>,
    /// `session.pool.affinity` (`"host"` or `"none"`).
    pub session_pool_affinity: String,
    /// Session rotation parameters held fixed across process-count sweeps.
    pub rotation: SessionRotationSettings,
    /// `governor.browser.contexts_per_process` governing browser process count.
    pub contexts_per_process: u32,
    /// Target browser process count implied by `(distinct_identities, contexts_per_process)`.
    pub target_browser_processes: u32,
    /// Concurrent Pages driven in this configuration.
    pub concurrent_pages: u32,
    /// `crawl.browser.page_reuse`.
    pub page_reuse: bool,
    /// `crawl.browser.spare_page` (`"live"` or `"blank"`).
    pub spare_page: String,
    /// `browser_cache.verify`.
    pub browser_cache_verify: BrowserCacheVerifyMode,
    /// `security.browser_sandbox`.
    pub security_browser_sandbox: bool,
    /// Whether distinct Sessions keep isolated browser contexts and lending guarantees intact.
    pub lending_isolation_preserved: bool,
    /// Effective settings JSON fragment applied to the engine.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub resolved_settings: Value,
}

/// Lending and Session-isolation invariants preserved during a rendered run (`#4778`, `#4748`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LendingIsolationEvidence {
    /// Every distinct Session keeps its own browser context (zero cookie-swapping across concurrent Pages).
    pub distinct_context_per_session: bool,
    /// Quarantined / un-restored lent Sessions are never silently reused.
    pub lending_quarantine_respected: bool,
    /// Closing owned resources never closes an external borrowed browser.
    pub borrowed_browser_preserved: bool,
}

impl LendingIsolationEvidence {
    /// Explicit constructor when every lending and Session-isolation invariant
    /// was verified to hold.
    #[must_use]
    pub const fn all_preserved() -> Self {
        Self {
            distinct_context_per_session: true,
            lending_quarantine_respected: true,
            borrowed_browser_preserved: true,
        }
    }

    /// Returns `true` only when every lending and isolation invariant holds.
    #[must_use]
    pub const fn is_preserved(&self) -> bool {
        self.distinct_context_per_session
            && self.lending_quarantine_respected
            && self.borrowed_browser_preserved
    }
}

/// Rendered browser viewport dimensions in CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ViewportSize {
    /// Viewport width in pixels.
    pub width: u32,
    /// Viewport height in pixels.
    pub height: u32,
}

/// Effective Chromium renderer sandbox condition observed for a rendered run or page (`#4778`).
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SandboxCondition {
    /// Sandbox state was not reported or could not be observed (fail-closed default).
    #[default]
    Unknown,
    /// Full Chromium renderer sandbox active (`security.browser_sandbox = true`, no `--no-sandbox`).
    Full,
    /// Reduced confinement explicitly declared.
    Reduced,
    /// Sandbox explicitly disabled (`--no-sandbox` or `security.browser_sandbox = false`).
    Disabled,
    /// Host or runtime sandbox configuration is incompatible with the requested contract.
    Incompatible {
        /// Human-readable incompatibility diagnostic.
        reason: String,
    },
}

impl SandboxCondition {
    /// Returns `true` when full renderer sandboxing is active.
    #[must_use]
    pub const fn is_full(&self) -> bool {
        matches!(self, Self::Full)
    }
}

/// Per-page rendered identity and browser environment evidence emitted on each
/// rendered `AdapterItem` (`#4778`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedPageEvidence {
    /// Effective account / identity label active when this page was rendered
    /// (for example `"public"` or `"account-a"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Effective viewport observed on this rendered page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewport: Option<ViewportSize>,
    /// Effective sandbox condition for this rendered page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxCondition>,
    /// Session ID that served this page, when exposed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Browser context ID that isolated this page, when exposed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_context_id: Option<String>,
    /// Origin-local proof read from the public rendered fixture. The seed
    /// creates it once and every descendant must observe the same value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_context_marker: Option<String>,
    /// Browser OS PID that rendered this page, when exposed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_pid: Option<u32>,
}

/// Auditable process, engine, browser, cache, and identity lifetime evidence
/// captured for a rendered trial (`#4778`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RenderedLifetimeEvidence {
    /// Adapter driver process start identity (`pid` + `start_time_ticks`).
    pub driver_process: ProcessStartIdentity,
    /// Engine OS process start identity (same as driver for in-process Linked engine,
    /// or child `attached-engine` process identity for Attached engine).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_process: Option<ProcessStartIdentity>,
    /// Unique engine instance identifier; changes whenever a fresh engine is constructed or spawned.
    pub engine_instance_id: String,
    /// Observed browser process start identities active during this trial.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub browser_processes: Vec<ProcessStartIdentity>,
    /// Browser instance identifiers reported by the runtime, when available.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub browser_instance_ids: Vec<String>,
    /// Observed browser lifetime scope (`reused_across_jobs`, `fresh_per_job`, `none`).
    #[serde(default)]
    pub browser_lifetime: BrowserLifetimeScope,
    /// Observed Session reuse scope (`reused_across_jobs`, `fresh_per_job`, `shared_within_job`, `none`).
    #[serde(default)]
    pub session_reuse: SessionReuseScope,
    /// Page-cache conditioning requested by the harness/spec.
    pub requested_page_cache: PageCacheMode,
    /// Page-cache conditioning actually applied.
    pub applied_page_cache: PageCacheMode,
    /// Browser cache verification mode requested by the spec.
    #[serde(default)]
    pub requested_browser_cache_verify: BrowserCacheVerifyMode,
    /// Browser cache verification mode actually applied.
    #[serde(default)]
    pub applied_browser_cache_verify: BrowserCacheVerifyMode,
    /// Separated opening metrics: CPU use, bytes read, and elapsed opening time.
    #[serde(default)]
    pub opening_metrics: BrowserOpeningMetrics,
    /// Disclosed effective settings for the active rendered identity configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_settings: Option<RenderedIdentityEffectiveSettings>,
    /// Lending and Session-isolation preservation flags.
    #[serde(default)]
    pub lending_isolation: LendingIsolationEvidence,
    /// Effective browser sandbox state for this trial.
    #[serde(default)]
    pub sandbox: SandboxCondition,
    /// Probed browser build version string (`<CHROME_BIN> --version`) when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chrome_version: Option<String>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn rendered_evidence_serde_defaults_fail_closed() {
        let default_lending = LendingIsolationEvidence::default();
        assert!(!default_lending.is_preserved());
        assert!(LendingIsolationEvidence::all_preserved().is_preserved());

        let default_sandbox = SandboxCondition::default();
        assert_eq!(default_sandbox, SandboxCondition::Unknown);
        assert!(!default_sandbox.is_full());

        let raw = json!({
            "driver_process": { "pid": 42 },
            "engine_instance_id": "eng-1",
            "requested_page_cache": "unchanged",
            "applied_page_cache": "unchanged"
        });
        let parsed: RenderedLifetimeEvidence =
            serde_json::from_value(raw).expect("minimal lifetime JSON parses");
        assert!(!parsed.lending_isolation.is_preserved());
        assert_eq!(parsed.sandbox, SandboxCondition::Unknown);
        assert!(!parsed.sandbox.is_full());
    }

    #[test]
    fn process_start_identity_same_instance_rejects_asymmetric_fields() {
        let probed = ProcessStartIdentity {
            pid: 100,
            start_time_ticks: Some(12345),
            boot_id: Some("boot-1".to_owned()),
        };
        let missing_ticks = ProcessStartIdentity {
            pid: 100,
            start_time_ticks: None,
            boot_id: Some("boot-1".to_owned()),
        };
        let missing_boot = ProcessStartIdentity {
            pid: 100,
            start_time_ticks: Some(12345),
            boot_id: None,
        };
        assert!(!probed.same_instance(&missing_ticks));
        assert!(!missing_ticks.same_instance(&probed));
        assert!(!probed.same_instance(&missing_boot));
        assert!(!missing_boot.same_instance(&probed));
        assert!(probed.same_instance(&probed.clone()));

        let non_linux_a = ProcessStartIdentity {
            pid: 100,
            start_time_ticks: None,
            boot_id: None,
        };
        let non_linux_b = ProcessStartIdentity {
            pid: 100,
            start_time_ticks: None,
            boot_id: None,
        };
        assert!(non_linux_a.same_instance(&non_linux_b));
    }
}
