//! Independent rendered-scenario witness evaluator (`#4778`).
//!
//! Proves per-page JavaScript execution (including on leaf pages with zero
//! children), per-page rendered identity (account, viewport, sandbox, and
//! Session/context isolation), auditable process/engine/browser start
//! identities, cache-condition conformance, separated opening costs (CPU use,
//! bytes read, and elapsed opening time), lending/isolation preservation,
//! defaults-settlement eligibility under host activity, required-build
//! fail-closed validation, and lifecycle-sequence checks that invalidate
//! mislabeled warm runs (including a persistent driver spawning a fresh engine
//! per job) and enforce fresh instances across cold boundaries.
//!
//! Size: one concern, the independent rendered lifetime and identity witness
//! plus its deterministic unit tests.
#![cfg_attr(
    target_os = "linux",
    expect(
        clippy::disallowed_methods,
        reason = "goodfetch-bench reads Linux /proc/<pid>/stat, /proc/<pid>/io, and /proc/sys/kernel/random/boot_id synchronously for process identity and opening read-bytes accounting (STYLE.md)"
    )
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::VisitAssessment;
use crate::adapter::{AdapterItem, AdapterTrialSpec};
use crate::competitor::{GuaranteeAxis, LifecycleKind};
use crate::gate::QuietThresholds;
pub use crate::platform::linux::proc_metrics::{
    parse_linux_proc_io_bytes_read, parse_linux_proc_stat_cpu_ticks,
    parse_linux_proc_stat_start_time,
};
use crate::types::{
    BrowserCacheVerifyMode, BrowserLifetimeScope, ExecutionClass, HostProbe, PageCacheMode,
    ProcessStartIdentity, RenderedIdentityEffectiveSettings, RenderedIdentityProfile,
    RenderedLifetimeEvidence, SessionReuseScope, SessionRotationSettings, ViewportSize,
    WitnessEligibility,
};
use crate::witness::raw_visit::{
    ExpectedRawGraph, NormalizedIdentity, verify_raw_server_observations,
};

/// Tree fan-out of the Proving ground `rendered.localhost/sites/<size>/<page>`
/// site (`proving-ground/src/crawl/scale.rs::SITE_FAN_OUT`).
const RENDERED_SITE_FAN_OUT: u64 = 10;

/// Default account label for unauthenticated public rendered crawls.
pub const DEFAULT_RENDERED_ACCOUNT: &str = "public";

/// Default viewport used across rendered browser comparisons when no custom
/// viewport is requested.
pub const DEFAULT_RENDERED_VIEWPORT: ViewportSize = ViewportSize {
    width: 1280,
    height: 720,
};

/// Returns whether page `page` in a `rendered.localhost/sites/<size>/<page>`
/// tree is a leaf (has zero children in the DOM).
#[must_use]
pub const fn is_rendered_leaf_page(size: u64, page: u64) -> bool {
    if page == 0 || page > size {
        return false;
    }
    let first_child = page
        .saturating_sub(1)
        .saturating_mul(RENDERED_SITE_FAN_OUT)
        .saturating_add(2);
    first_child > size
}

/// Computes the deterministic script-execution marker stamped by
/// `rendered.localhost`'s inline script on every page, including leaves
/// (`proving-ground/src/crawl/comparison.rs::LINKS_SCRIPT`).
#[must_use]
pub fn expected_rendered_script_marker(size: u64, page: u64) -> String {
    format!("rendered:{size}:{page}:S-{page:07}")
}

/// Parses a canonical `/sites/<size>/<page>` path into `(size, page)`.
#[must_use]
pub fn parse_rendered_site_path(target: &str) -> Option<(u64, u64)> {
    let path = target.split_once('?').map_or(target, |(p, _)| p);
    let rest = path.strip_prefix("/sites/")?;
    let (size_raw, page_raw) = rest.split_once('/')?;
    if size_raw.is_empty()
        || page_raw.is_empty()
        || size_raw.starts_with('0')
        || page_raw.starts_with('0')
    {
        return None;
    }
    let size: u64 = size_raw.parse().ok()?;
    let page: u64 = page_raw.parse().ok()?;
    if size == 0 || page == 0 || page > size {
        return None;
    }
    Some((size, page))
}

/// Reads cumulative CPU time in seconds for `pid` from Linux `/proc/<pid>/stat`,
/// returning `None` on non-Linux hosts or if the process has already exited.
#[must_use]
#[cfg(target_os = "linux")]
#[expect(
    clippy::cast_precision_loss,
    reason = "converting kernel CPU ticks and _SC_CLK_TCK to f64 seconds"
)]
pub fn read_process_cpu_seconds(pid: u32) -> Option<f64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let ticks = parse_linux_proc_stat_cpu_ticks(&stat)?;
    let hz = crate::platform::linux::proc_metrics::linux_clk_tck()?;
    Some(ticks as f64 / hz)
}

/// Reads cumulative CPU time in seconds for `pid` (Linux-only; returns `None` elsewhere).
#[must_use]
#[cfg(not(target_os = "linux"))]
pub const fn read_process_cpu_seconds(_pid: u32) -> Option<f64> {
    None
}

/// Reads the live OS [`ProcessStartIdentity`] for `pid` (Linux `/proc/<pid>/stat`
/// + `/proc/sys/kernel/random/boot_id`; PID-only fallback on other OSes).
#[must_use]
pub fn read_process_start_identity(pid: u32) -> Option<ProcessStartIdentity> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        Some(identity_from_stat(
            std::path::Path::new("/proc"),
            pid,
            &stat,
        ))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Some(ProcessStartIdentity {
            pid,
            start_time_ticks: None,
            boot_id: None,
        })
    }
}

/// Use the same stat snapshot for start time and any caller-side parent check.
#[cfg(target_os = "linux")]
pub(crate) fn identity_from_stat(
    proc_root: &std::path::Path,
    pid: u32,
    stat: &str,
) -> ProcessStartIdentity {
    let boot_id = std::fs::read_to_string(proc_root.join("sys/kernel/random/boot_id"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    ProcessStartIdentity {
        pid,
        start_time_ticks: parse_linux_proc_stat_start_time(stat),
        boot_id,
    }
}

/// Reads cumulative bytes read for `pid` from Linux `/proc/<pid>/io` (`None`
/// when unavailable or denied).
#[must_use]
pub fn read_process_bytes_read(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let raw = std::fs::read_to_string(format!("/proc/{pid}/io")).ok()?;
        parse_linux_proc_io_bytes_read(&raw)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

/// Builds a disclosed [`RenderedIdentityEffectiveSettings`] configuration for
/// one of the rendered identity profiles (`#4778`, ADR 0143):
///
/// 1. [`RenderedIdentityProfile::ActualDefaults`]
/// 2. [`RenderedIdentityProfile::SharedPublicIdentity`]
/// 3. [`RenderedIdentityProfile::SharedPublicIdentitySixteenPages`]
/// 4. [`RenderedIdentityProfile::SixteenSeparateIdentities`]
///
/// # Errors
///
/// Returns an error if `contexts_per_process == 0`, if `concurrent_pages == 0`,
/// or if `spare_page` is not `"live"` or `"blank"`.
#[expect(
    clippy::too_many_arguments,
    reason = "identity configuration builder takes explicit orthogonal browser/session settings without hidden globals"
)]
pub fn build_rendered_identity_settings(
    profile: RenderedIdentityProfile,
    concurrent_pages: u32,
    contexts_per_process: Option<u32>,
    rotation: SessionRotationSettings,
    page_reuse: bool,
    spare_page: &str,
    browser_cache_verify: BrowserCacheVerifyMode,
    security_browser_sandbox: bool,
) -> Result<RenderedIdentityEffectiveSettings, String> {
    if concurrent_pages == 0 {
        return Err("concurrent_pages must be >= 1".to_owned());
    }
    if !matches!(spare_page, "live" | "blank") {
        return Err(format!(
            "invalid crawl.browser.spare_page `{spare_page}` (expected `live` or `blank`)"
        ));
    }

    let (effective_pages, session_concurrency, default_contexts_per_process, distinct_identities) =
        match profile {
            RenderedIdentityProfile::ActualDefaults => {
                (concurrent_pages, Some(1), 8_u32, concurrent_pages)
            }
            RenderedIdentityProfile::SharedPublicIdentity => (concurrent_pages, None, 8, 1),
            RenderedIdentityProfile::SharedPublicIdentitySixteenPages => {
                (16_u32, None, 8_u32, 1_u32)
            }
            RenderedIdentityProfile::SixteenSeparateIdentities => (16_u32, Some(1), 8_u32, 16_u32),
        };

    let ctx_per_proc = contexts_per_process.unwrap_or(default_contexts_per_process);
    if ctx_per_proc == 0 {
        return Err("governor.browser.contexts_per_process must be >= 1".to_owned());
    }
    let target_browser_processes = distinct_identities.div_ceil(ctx_per_proc).max(1);

    let session_concurrency_json = match session_concurrency {
        Some(n) => json!(n),
        None => Value::Null,
    };

    let resolved_settings = json!({
        "session": {
            "pool": {
                "growth": "on_demand",
                "session_concurrency": session_concurrency_json,
                "affinity": "host",
                "max_uses": rotation.max_uses,
                "max_age": rotation.max_age_ms,
                "max_error_score": rotation.max_error_score,
            }
        },
        "governor": {
            "browser": {
                "contexts_per_process": ctx_per_proc,
            }
        },
        "crawl": {
            "handler": { "concurrency": effective_pages },
            "browser": {
                "page_reuse": page_reuse,
                "spare_page": spare_page,
            }
        },
        "browser_cache": {
            "verify": browser_cache_verify.as_str(),
        },
        "security": {
            "browser_sandbox": security_browser_sandbox,
        }
    });

    Ok(RenderedIdentityEffectiveSettings {
        profile,
        session_pool_growth: "on_demand".to_owned(),
        session_pool_concurrency: session_concurrency,
        session_pool_affinity: "host".to_owned(),
        rotation,
        contexts_per_process: ctx_per_proc,
        target_browser_processes,
        concurrent_pages: effective_pages,
        page_reuse,
        spare_page: spare_page.to_owned(),
        browser_cache_verify,
        security_browser_sandbox,
        lending_isolation_preserved: true,
        resolved_settings,
    })
}

/// Validates a browser process-count sweep over sixteen separate identities:
///
/// - Requires at least two configurations, all strictly
///   [`RenderedIdentityProfile::SixteenSeparateIdentities`] (never conflated
///   with `ActualDefaults` or either shared identity profile).
/// - Requires `session_pool_concurrency == Some(1)` and
///   `lending_isolation_preserved == true` on every entry.
/// - Requires `rotation` (`max_uses`, `max_age_ms`, `max_error_score`) to be
///   strictly held fixed across every entry while `target_browser_processes`
///   and `contexts_per_process` vary.
///
/// # Errors
///
/// Returns every invariant violation found in `configs`.
pub fn verify_process_count_sweep(
    configs: &[RenderedIdentityEffectiveSettings],
) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    if configs.len() < 2 {
        errors.push(
            "process-count sweep requires at least two configurations to vary browser process count"
                .to_owned(),
        );
        return Err(errors);
    }

    let baseline_rotation = configs[0].rotation;
    let mut distinct_process_counts = BTreeSet::new();
    let mut distinct_contexts_per_process = BTreeSet::new();

    for (idx, cfg) in configs.iter().enumerate() {
        if cfg.profile != RenderedIdentityProfile::SixteenSeparateIdentities {
            errors.push(format!(
                "sweep entry #{idx} uses profile `{}` instead of `sixteen_separate_identities`",
                cfg.profile.as_str()
            ));
        }
        if cfg.concurrent_pages != 16 {
            errors.push(format!(
                "sweep entry #{idx} uses concurrent_pages={} (expected 16)",
                cfg.concurrent_pages
            ));
        }
        if cfg.session_pool_concurrency != Some(1) {
            errors.push(format!(
                "sweep entry #{idx} violates isolated identity concurrency (expected Some(1), got {:?})",
                cfg.session_pool_concurrency
            ));
        }
        if !cfg.lending_isolation_preserved {
            errors.push(format!(
                "sweep entry #{idx} failed to preserve lending and Session isolation"
            ));
        }
        if cfg.rotation != baseline_rotation {
            errors.push(format!(
                "sweep entry #{idx} drifted rotation settings ({:?} != baseline {:?}); rotation must stay fixed while varying process count",
                cfg.rotation, baseline_rotation
            ));
        }
        distinct_process_counts.insert(cfg.target_browser_processes);
        distinct_contexts_per_process.insert(cfg.contexts_per_process);
    }

    if distinct_process_counts.len() < 2 || distinct_contexts_per_process.len() < 2 {
        errors.push(format!(
            "process-count sweep did not vary browser process count (observed target_browser_processes={distinct_process_counts:?}, contexts_per_process={distinct_contexts_per_process:?})"
        ));
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Whether a rendered measurement is eligible to settle Goodfetch default
/// browser/identity settings (`#4778`, ADR 0143 line 80).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DefaultsSettlementVerdict {
    /// Quiet exclusive host with zero unrelated activity or invalidations;
    /// measurements may settle default layout decisions.
    EligibleToSettle,
    /// Measurement ran under dev-isolated class, invalidation, or unrelated
    /// host activity; informative only and CANNOT settle defaults.
    CannotSettle {
        /// Every blocking host-activity or isolation reason.
        reasons: Vec<String>,
    },
}

impl DefaultsSettlementVerdict {
    /// Returns `true` iff this measurement may settle defaults.
    #[must_use]
    pub const fn can_settle(&self) -> bool {
        matches!(self, Self::EligibleToSettle)
    }
}

/// Evaluates whether a rendered measurement may settle default browser/identity
/// configurations (`#4778`).
///
/// Any measurement under `DevIsolated`, a non-publishable host identity, an
/// active invalidation, conflicting host processes, or noisy CPU/memory/I/O
/// host activity is rejected as `CannotSettle`.
#[must_use]
pub fn evaluate_defaults_settlement(
    execution_class: ExecutionClass,
    host_publishable: bool,
    invalidation_reason: Option<&str>,
    host_probe: Option<&HostProbe>,
) -> DefaultsSettlementVerdict {
    let mut reasons = Vec::new();
    if execution_class != ExecutionClass::StrictExclusive {
        reasons.push(format!(
            "execution class `{}` cannot settle defaults (`strict-exclusive` required)",
            execution_class.label()
        ));
    }
    if !host_publishable {
        reasons.push("host identity is not publishable".to_owned());
    }
    if let Some(reason) = invalidation_reason
        && !reason.trim().is_empty()
    {
        reasons.push(format!("trial/block invalidated: {reason}"));
    }
    if let Some(probe) = host_probe {
        let thresholds = QuietThresholds::default();
        if !probe.active_conflicting_processes.is_empty() {
            reasons.push(format!(
                "unrelated host activity detected: {}",
                probe.active_conflicting_processes.join(", ")
            ));
        }
        if let Some(idle) = probe.cpu_idle_percent
            && idle < thresholds.min_cpu_idle_percent
        {
            reasons.push(format!(
                "unrelated host CPU activity: cpu_idle={idle:.1}% < {:.1}%",
                thresholds.min_cpu_idle_percent
            ));
        }
        if let Some(psi) = probe.cpu_psi_some_avg10
            && psi > thresholds.max_cpu_psi_some_avg10
        {
            reasons.push(format!(
                "unrelated host CPU contention: cpu_psi_some_avg10={psi:.2}% > {:.2}%",
                thresholds.max_cpu_psi_some_avg10
            ));
        }
        if let Some(psi) = probe.memory_psi_some_avg10
            && psi > thresholds.max_memory_psi_some_avg10
        {
            reasons.push(format!(
                "unrelated host memory contention: memory_psi_some_avg10={psi:.2}% > {:.2}%",
                thresholds.max_memory_psi_some_avg10
            ));
        }
        if let Some(mem_avail) = probe.memory_available_percent
            && mem_avail < thresholds.min_memory_available_percent
        {
            reasons.push(format!(
                "unrelated host memory exhaustion: memory_available={mem_avail:.1}% < {:.1}%",
                thresholds.min_memory_available_percent
            ));
        }
        if probe.memory_pressure_critical {
            reasons.push("host reported critical memory pressure".to_owned());
        }
        if let Some(psi) = probe.io_psi_some_avg10
            && psi > thresholds.max_io_psi_some_avg10
        {
            reasons.push(format!(
                "unrelated host I/O contention: io_psi_some_avg10={psi:.2}% > {:.2}%",
                thresholds.max_io_psi_some_avg10
            ));
        }
        if let Some(disk) = probe.disk_busy_percent
            && disk > thresholds.max_disk_busy_percent
        {
            reasons.push(format!(
                "unrelated host disk activity: disk_busy={disk:.1}% > {:.1}%",
                thresholds.max_disk_busy_percent
            ));
        }
        if probe.thermal_state.is_throttled() {
            reasons.push(format!(
                "host thermally throttled ({})",
                probe.thermal_state.label()
            ));
        }
    }
    if reasons.is_empty() {
        DefaultsSettlementVerdict::EligibleToSettle
    } else {
        DefaultsSettlementVerdict::CannotSettle { reasons }
    }
}

/// Fail-closed requirement for a rendered browser or shipped binary build (`#4778`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedBuildRequirement {
    /// Human-readable name of the required build (e.g. `"chrome-for-testing"` or `"peak-bin"`).
    pub build_name: String,
    /// Path to the resolved executable, or `None` when unavailable.
    pub resolved_executable: Option<PathBuf>,
    /// Required exact version substring/line, when pinned.
    pub required_version: Option<String>,
    /// Actual version probed from the executable, when available.
    pub probed_version: Option<String>,
}

/// Rejects an unavailable, missing, or version-mismatched required build
/// fail-closed (`#4778`).
///
/// # Errors
///
/// Returns a descriptive diagnostic when the required build is absent,
/// non-existent on disk, missing version metadata, or mismatched.
pub fn verify_required_rendered_build(req: &RenderedBuildRequirement) -> Result<(), String> {
    let Some(exe) = req.resolved_executable.as_deref() else {
        return Err(format!(
            "required build `{}` is unavailable (no executable resolved)",
            req.build_name
        ));
    };
    if !exe.is_file() {
        return Err(format!(
            "required build `{}` executable `{}` does not exist on disk",
            req.build_name,
            exe.display()
        ));
    }
    if let Some(expected) = req
        .required_version
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let Some(actual) = req
            .probed_version
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err(format!(
                "required build `{}` at `{}` failed version probe (expected `{expected}`)",
                req.build_name,
                exe.display()
            ));
        };
        let matches_bare_numeric = crate::chrome::extract_chrome_numeric_version(actual)
            .is_some_and(|act_num| {
                actual == act_num
                    && crate::chrome::extract_chrome_numeric_version(expected).as_deref()
                        == Some(act_num.as_str())
            });
        if actual != expected && !actual.contains(expected) && !matches_bare_numeric {
            return Err(format!(
                "required build `{}` version mismatch at `{}`: expected `{expected}`, got `{actual}`",
                req.build_name,
                exe.display()
            ));
        }
    }
    Ok(())
}

/// Expected per-page and per-trial rendered contract verified by
/// [`verify_rendered_trial`] (`#4778`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedExpectedContract {
    /// Expected account label on every rendered page (when `Some`).
    pub expected_account: Option<String>,
    /// Expected viewport dimensions on every rendered page (when `Some`).
    pub expected_viewport: Option<ViewportSize>,
    /// Whether full Chromium renderer sandboxing is required.
    pub require_sandbox: bool,
    /// Whether every rendered page (including leaves) must carry the exact
    /// script-written marker from `rendered.localhost`.
    pub require_script_marker: bool,
    /// Whether lending and Session isolation invariants must be preserved.
    pub require_lending_isolation: bool,
    /// Optional expected identity configuration profile.
    pub expected_identity_profile: Option<RenderedIdentityProfile>,
    /// Optional expected page-cache mode.
    pub expected_page_cache: Option<PageCacheMode>,
    /// Optional expected `browser_cache.verify` mode.
    pub expected_browser_cache_verify: Option<BrowserCacheVerifyMode>,
}

impl Default for RenderedExpectedContract {
    fn default() -> Self {
        Self {
            expected_account: Some(DEFAULT_RENDERED_ACCOUNT.to_owned()),
            expected_viewport: Some(DEFAULT_RENDERED_VIEWPORT),
            require_sandbox: true,
            require_script_marker: true,
            require_lending_isolation: true,
            expected_identity_profile: None,
            expected_page_cache: None,
            expected_browser_cache_verify: None,
        }
    }
}

/// The matched profile applies even when constructing the trial directly.
/// Explicit identity sweeps use their own contract and never inherit this default.
pub(crate) fn requested_identity_profile(
    spec: &AdapterTrialSpec,
) -> Result<Option<RenderedIdentityProfile>, String> {
    match spec.extra.get("identity_profile") {
        Some(value) => value
            .as_str()
            .and_then(RenderedIdentityProfile::parse)
            .map(Some)
            .ok_or_else(|| format!("unknown rendered identity_profile {value}")),
        None if spec.scenario == "rendered" && spec.guarantee_axis == GuaranteeAxis::Matched => {
            Ok(Some(RenderedIdentityProfile::SharedPublicIdentity))
        }
        None => Ok(None),
    }
}

impl RenderedExpectedContract {
    /// Derives a [`RenderedExpectedContract`] from `spec.extra`, preserving
    /// strict defaults unless explicitly configured on the trial spec.
    #[must_use]
    pub fn from_spec(spec: &AdapterTrialSpec) -> Self {
        let mut contract = Self::default();
        if let Some(account) = spec.extra.get("expected_account").and_then(Value::as_str) {
            contract.expected_account = Some(account.to_owned());
        } else if let Some(account) = spec.extra.get("account").and_then(Value::as_str) {
            contract.expected_account = Some(account.to_owned());
        }
        if let Some(vp) = spec
            .extra
            .get("expected_viewport")
            .or_else(|| spec.extra.get("viewport"))
            && let (Some(w), Some(h)) = (
                vp.get("width").and_then(Value::as_u64),
                vp.get("height").and_then(Value::as_u64),
            )
            && let (Ok(width), Ok(height)) = (u32::try_from(w), u32::try_from(h))
        {
            contract.expected_viewport = Some(ViewportSize { width, height });
        }
        if let Some(req_sb) = spec.extra.get("require_sandbox").and_then(Value::as_bool) {
            contract.require_sandbox = req_sb;
        }
        contract.expected_identity_profile = requested_identity_profile(spec).ok().flatten();
        if let Some(mode) = spec
            .extra
            .get("browser_cache_verify")
            .and_then(Value::as_str)
            .and_then(BrowserCacheVerifyMode::parse)
        {
            contract.expected_browser_cache_verify = Some(mode);
        }
        contract
    }
}

/// Inputs to [`verify_rendered_trial`].
pub struct RenderedTrialInput<'a> {
    /// Competitor selected by the harness, independent of adapter claims.
    pub arm: &'a str,
    /// Active trial specification.
    pub spec: &'a AdapterTrialSpec,
    /// Whether the adapter reported `ok = true`.
    pub adapter_ok: bool,
    /// Page count reported by the adapter.
    pub reported_pages: u64,
    /// Per-page items emitted by the adapter.
    pub items: &'a [AdapterItem],
    /// Whether the adapter reported launching a browser.
    pub browser_launched: bool,
    /// Raw Proving ground `/observations` payload, when available.
    pub observations: Option<&'a Value>,
    /// Optional rendered lifetime evidence attached to the trial.
    pub rendered_lifetime: Option<&'a RenderedLifetimeEvidence>,
    /// Expected per-page and per-trial rendered contract.
    pub contract: &'a RenderedExpectedContract,
}

/// Independent verification verdict for a `rendered` trial (`#4778`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedTrialVerdict {
    /// Whether the complete visit and page witnesses passed, including when
    /// an observed browser profile separately precludes comparison.
    pub delivery_ok: bool,
    /// Whether observations and browser profile support strict comparison.
    pub eligibility: WitnessEligibility,
    /// Distinct pages with verified delivery and exact multiplicity 1.
    pub verified_pages: u64,
    /// Count of adapter-reported pages that were not verified.
    pub false_success_count: u64,
    /// Total expected leaf pages checked in the site tree.
    pub leaf_pages_expected: u64,
    /// Leaf pages whose script marker was missing or mismatched.
    pub leaf_pages_unexecuted: u64,
    /// Total pages (internal + leaf) whose script marker was missing or mismatched.
    pub unexecuted_script_pages: u64,
    /// Delivered pages with a missing or wrong account.
    pub wrong_account_pages: u64,
    /// Delivered pages with a missing or wrong viewport.
    pub wrong_viewport_pages: u64,
    /// Delivered pages (or trial-level runtime) with an incompatible or disabled sandbox.
    pub incompatible_sandbox_pages: u64,
    /// Expected pages missing from client delivery.
    pub missing_pages: u64,
    /// Duplicate page deliveries beyond multiplicity 1.
    pub duplicate_pages: u64,
    /// Unexpected URLs not belonging to the expected graph.
    pub unexpected_pages: u64,
    /// Whether lending and Session isolation invariants held.
    pub lending_isolation_ok: bool,
    /// Whether requested cache conditioning matched applied cache conditioning.
    pub cache_condition_ok: bool,
    /// Human-readable diagnostic summary when `ok == false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
}

impl RenderedTrialVerdict {
    /// Strict comparison requires successful delivery and an eligible profile.
    #[must_use]
    pub const fn ok(&self) -> bool {
        self.delivery_ok && self.eligibility.is_eligible()
    }
}

fn shared_public_profile(profile: RenderedIdentityProfile) -> bool {
    matches!(
        profile,
        RenderedIdentityProfile::SharedPublicIdentity
            | RenderedIdentityProfile::SharedPublicIdentitySixteenPages
    )
}

/// Check the same engine disclosures on live delivery and offline replay.
/// Other drivers can demonstrate a shared context without Foxhound settings.
pub(crate) fn verify_rendered_identity_settings(
    arm: &str,
    life: &RenderedLifetimeEvidence,
    expected_profile: RenderedIdentityProfile,
    concurrent_pages: u32,
    require_lending_isolation: bool,
) -> Result<(), String> {
    let shared = shared_public_profile(expected_profile);
    let Some(settings) = &life.identity_settings else {
        if shared && !matches!(arm, "foxhound" | "foxhound@previous") {
            return Ok(());
        }
        return Err(format!(
            "missing disclosed identity_settings for required profile `{}`",
            expected_profile.as_str()
        ));
    };
    if settings.profile != expected_profile {
        return Err(format!(
            "identity profile mismatch: expected `{}`, got `{}`",
            expected_profile.as_str(),
            settings.profile.as_str()
        ));
    }
    if shared && settings.session_pool_concurrency.is_some() {
        return Err("shared public Session has an isolated Session pool limit".to_owned());
    }
    if expected_profile == RenderedIdentityProfile::SharedPublicIdentity
        && settings.concurrent_pages != concurrent_pages
    {
        return Err(format!(
            "shared public Session requested {concurrent_pages} concurrent pages, reported {}",
            settings.concurrent_pages
        ));
    }
    if require_lending_isolation && !settings.lending_isolation_preserved {
        return Err("identity_settings reports lending_isolation_preserved = false".to_owned());
    }
    Ok(())
}

fn verify_opening_cache_mode(life: &RenderedLifetimeEvidence) -> Result<(), String> {
    if life.opening_metrics.cache_verify_mode != life.applied_browser_cache_verify {
        return Err(format!(
            "opening_metrics.cache_verify_mode `{}` disagrees with applied `{}`",
            life.opening_metrics.cache_verify_mode.as_str(),
            life.applied_browser_cache_verify.as_str()
        ));
    }
    Ok(())
}

/// The fixture proves shared origin storage. Driver IDs can contradict that
/// proof but are never substitutes for the page observation.
enum PublicSessionEvidence {
    Shared,
    Unobserved,
    SeparateServicePages,
    Contradicted(&'static str),
}

fn verify_public_session(
    input: &RenderedTrialInput<'_>,
    lifetime: &RenderedLifetimeEvidence,
) -> PublicSessionEvidence {
    use PublicSessionEvidence::{Contradicted, SeparateServicePages, Shared, Unobserved};
    let separate_service =
        input.arm == "firecrawl" && lifetime.session_reuse == SessionReuseScope::FreshPerJob;
    if lifetime.session_reuse != SessionReuseScope::SharedWithinJob && !separate_service {
        return Contradicted("matched rendered requires session_reuse=shared_within_job");
    }

    let mut missing = false;
    let mut marker = None;
    let mut session = None;
    let mut context = None;
    for item in input.items {
        let Some(page) = &item.rendered_page else {
            missing = true;
            continue;
        };
        if !separate_service {
            for (known, observed) in [
                (&mut session, page.session_id.as_deref()),
                (&mut context, page.browser_context_id.as_deref()),
            ] {
                if let Some(id) = observed
                    && (id.trim().is_empty() || *known.get_or_insert(id) != id)
                {
                    return Contradicted(
                        "multiple or invalid Session or browser context IDs for one public Session",
                    );
                }
            }
        }
        match page.public_context_marker.as_deref() {
            None | Some("" | "unavailable") => missing = true,
            Some("reused") => {
                return Contradicted("rendered seed inherited storage from a previous job");
            }
            Some("isolated") if separate_service && item.url != input.spec.seed_url => {}
            Some("isolated") => {
                return Contradicted("rendered page did not share the seed's public context");
            }
            Some(value)
                if value.strip_prefix("public-").is_some_and(|id| {
                    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric())
                }) =>
            {
                if *marker.get_or_insert(value) != value {
                    return Contradicted("rendered public context marker changed within the job");
                }
            }
            Some(_) => return Contradicted("invalid rendered public context marker"),
        }
    }
    if missing || marker.is_none() {
        Unobserved
    } else if separate_service {
        SeparateServicePages
    } else {
        Shared
    }
}

/// Evaluates one `rendered` trial independently against the Proving ground
/// `rendered.localhost` graph, server observations, per-page script markers
/// (including leaves), account, viewport, sandbox, lending/isolation, and
/// cache conditions (`#4778`).
#[must_use]
pub fn verify_rendered_trial(input: &RenderedTrialInput<'_>) -> RenderedTrialVerdict {
    assess_rendered_trial(input).verdict
}

#[expect(
    clippy::too_many_lines,
    reason = "rendered witness keeps two-sided server verification, leaf script markers, per-page identity/viewport/sandbox checks, and lifetime invariants cohesive"
)]
pub(crate) fn assess_rendered_trial(
    input: &RenderedTrialInput<'_>,
) -> VisitAssessment<RenderedTrialVerdict> {
    let graph = match ExpectedRawGraph::from_spec(
        "rendered",
        &input.spec.seed_url,
        input.spec.expected_pages,
        input.spec.respect_robots,
    ) {
        Ok(g) => g,
        Err(err) => {
            return VisitAssessment::unavailable(RenderedTrialVerdict {
                delivery_ok: false,
                eligibility: WitnessEligibility::Ineligible {
                    reason: err.to_string(),
                },
                verified_pages: 0,
                false_success_count: 0,
                leaf_pages_expected: 0,
                leaf_pages_unexecuted: 0,
                unexecuted_script_pages: 0,
                wrong_account_pages: 0,
                wrong_viewport_pages: 0,
                incompatible_sandbox_pages: 0,
                missing_pages: 0,
                duplicate_pages: 0,
                unexpected_pages: 0,
                lending_isolation_ok: false,
                cache_condition_ok: false,
                failure_reason: Some(err.to_string()),
            });
        }
    };

    let expected_pages = input.spec.expected_pages;
    let leaf_pages_expected = (1..=expected_pages)
        .filter(|&page| is_rendered_leaf_page(expected_pages, page))
        .count() as u64;

    let mut eligibility = WitnessEligibility::Eligible;

    // 1. Server-side independent visit verification (supports both <1,000 raw
    //    requests and >=1,000 `--benchmark-observations` digest).
    let site_failure = if let Some(obs) = input.observations {
        let server = verify_raw_server_observations(&graph, Some(obs));
        if !server.eligibility.is_eligible() {
            eligibility = server.eligibility;
        }
        (!server.ok).then(|| {
            server
                .failure_reason
                .unwrap_or_else(|| "server rendered observations failed verification".to_owned())
        })
    } else {
        let reason = "rendered witness missing Proving ground `/observations` payload".to_owned();
        eligibility = WitnessEligibility::Ineligible {
            reason: reason.clone(),
        };
        Some(reason)
    };

    if !eligibility.is_eligible() {
        return VisitAssessment::unavailable(RenderedTrialVerdict {
            delivery_ok: false,
            eligibility,
            verified_pages: 0,
            false_success_count: 0,
            leaf_pages_expected,
            leaf_pages_unexecuted: 0,
            unexecuted_script_pages: 0,
            wrong_account_pages: 0,
            wrong_viewport_pages: 0,
            incompatible_sandbox_pages: 0,
            missing_pages: expected_pages,
            duplicate_pages: 0,
            unexpected_pages: 0,
            lending_isolation_ok: false,
            cache_condition_ok: false,
            failure_reason: site_failure,
        });
    }

    let server_ok = site_failure.is_none();
    let mut failures: Vec<_> = site_failure.iter().cloned().collect();
    if !input.browser_launched {
        failures.push(
            "rendered witness failed: adapter did not launch a browser (`browser_launched = false`)"
                .to_owned(),
        );
    }
    if input.reported_pages != expected_pages {
        failures.push(format!(
            "adapter reported {} pages for a {expected_pages}-page graph",
            input.reported_pages
        ));
    }

    // 2. Trial-level lifetime, cache, sandbox, and lending/isolation invariants.
    let mut lending_isolation_ok = true;
    let mut cache_condition_ok = true;
    let mut trial_sandbox_incompatible = false;
    let mut known_sandbox_difference = false;
    let mut profile_differences = Vec::new();
    let mut public_session = None;
    let expected_profile = match requested_identity_profile(input.spec) {
        Ok(requested) => requested.or(input.contract.expected_identity_profile),
        Err(reason) => {
            failures.push(reason);
            None
        }
    };

    if let Some(lt) = input.rendered_lifetime {
        if input.contract.require_lending_isolation && !lt.lending_isolation.is_preserved() {
            lending_isolation_ok = false;
            failures.push(format!(
                "lending/isolation violated: distinct_context_per_session={}, lending_quarantine_respected={}, borrowed_browser_preserved={}",
                lt.lending_isolation.distinct_context_per_session,
                lt.lending_isolation.lending_quarantine_respected,
                lt.lending_isolation.borrowed_browser_preserved
            ));
        }
        if lt.requested_page_cache != lt.applied_page_cache {
            cache_condition_ok = false;
            failures.push(format!(
                "page-cache condition mismatch: requested `{}`, applied `{}`",
                lt.requested_page_cache.label(),
                lt.applied_page_cache.label()
            ));
        }
        if let Some(expected_pc) = input.contract.expected_page_cache
            && lt.applied_page_cache != expected_pc
        {
            cache_condition_ok = false;
            failures.push(format!(
                "page-cache condition mismatch: expected `{}`, applied `{}`",
                expected_pc.label(),
                lt.applied_page_cache.label()
            ));
        }
        if lt.requested_browser_cache_verify != lt.applied_browser_cache_verify {
            cache_condition_ok = false;
            failures.push(format!(
                "browser_cache.verify mismatch: requested `{}`, applied `{}`",
                lt.requested_browser_cache_verify.as_str(),
                lt.applied_browser_cache_verify.as_str()
            ));
        }
        if let Err(reason) = verify_opening_cache_mode(lt) {
            cache_condition_ok = false;
            failures.push(reason);
        }
        if let Some(expected_cv) = input.contract.expected_browser_cache_verify
            && lt.applied_browser_cache_verify != expected_cv
        {
            cache_condition_ok = false;
            failures.push(format!(
                "browser_cache.verify mismatch: expected `{}`, applied `{}`",
                expected_cv.as_str(),
                lt.applied_browser_cache_verify.as_str()
            ));
        }
        if input.contract.require_sandbox && !lt.sandbox.is_full() {
            trial_sandbox_incompatible = true;
            let detail = format!(
                "incompatible sandbox at trial level: expected full sandbox, got {:?}",
                lt.sandbox
            );
            known_sandbox_difference =
                super::browser::known_sandbox_difference(input.arm, &lt.sandbox);
            if known_sandbox_difference {
                profile_differences.push(detail);
            } else {
                failures.push(detail);
            }
        }
        if let Some(expected_profile) = expected_profile {
            if shared_public_profile(expected_profile) {
                public_session = Some(verify_public_session(input, lt));
            }
            if let Err(reason) = verify_rendered_identity_settings(
                input.arm,
                lt,
                expected_profile,
                input.spec.concurrency,
                input.contract.require_lending_isolation,
            ) {
                if input.contract.require_lending_isolation
                    && lt
                        .identity_settings
                        .as_ref()
                        .is_some_and(|s| !s.lending_isolation_preserved)
                {
                    lending_isolation_ok = false;
                }
                failures.push(reason);
            }
        }
    }

    if input.rendered_lifetime.is_none() {
        failures.push("rendered trial missing lifetime evidence".to_owned());
        cache_condition_ok = false;
        lending_isolation_ok = false;
    }

    // 3. This graph has a single origin. The normalized host/path alone
    // would also accept the same path served on an unrelated port.
    let mut by_identity: BTreeMap<NormalizedIdentity, Vec<&AdapterItem>> = BTreeMap::new();
    let mut unexpected_pages = 0_u64;
    let origin = url::Url::parse(&input.spec.seed_url)
        .ok()
        .map(|seed| seed.origin());
    for item in input.items {
        let identity = url::Url::parse(&item.url).ok().and_then(|url| {
            if Some(url.origin()) != origin
                || url.query().is_some()
                || url.fragment().is_some()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return None;
            }
            Some(NormalizedIdentity::from_parts(url.host_str()?, url.path()))
        });
        match identity {
            Some(id) if graph.expected_200.contains(&id) => {
                by_identity.entry(id).or_default().push(item);
            }
            _ => {
                unexpected_pages = unexpected_pages.saturating_add(1);
            }
        }
    }

    let mut missing_pages = 0_u64;
    let mut duplicate_pages = 0_u64;
    let mut unexecuted_script_pages = 0_u64;
    let mut leaf_pages_unexecuted = 0_u64;
    let mut wrong_account_pages = 0_u64;
    let mut wrong_viewport_pages = 0_u64;
    let mut incompatible_sandbox_pages = 0_u64;
    let mut verified_pages = 0_u64;
    let mut first_page_failure: Option<String> = None;
    // The pinned service has a fixed 1280x800 viewport. Only this precise
    // observation may explain a difference from the standard request.
    let service_viewport = ViewportSize {
        width: 1280,
        height: 800,
    };
    let fixed_viewport = input.arm == "firecrawl"
        && input.contract.expected_viewport == Some(DEFAULT_RENDERED_VIEWPORT)
        && !input.items.iter().any(|item| {
            item.rendered_page.as_ref().and_then(|p| p.viewport) == Some(DEFAULT_RENDERED_VIEWPORT)
        });

    // Track (session_id -> browser_context_id) and (browser_context_id -> session_id)
    // to catch distinct Sessions sharing a browser context (ADR 0143 / #4748 violation).
    let mut context_to_session: BTreeMap<&str, &str> = BTreeMap::new();

    for expected_id in &graph.expected_200 {
        let Some((size, page)) = parse_rendered_site_path(&expected_id.target) else {
            continue;
        };
        let is_leaf = is_rendered_leaf_page(size, page);
        let Some(group) = by_identity.get(expected_id) else {
            missing_pages = missing_pages.saturating_add(1);
            continue;
        };
        if group.len() > 1 {
            duplicate_pages = duplicate_pages.saturating_add((group.len() - 1) as u64);
        }

        let item = group[0];
        // A Dataset Record has no HTTP status. The independently observed
        // exact graph must prove every response was 200 for an unknown status.
        let status_ok = item.status == 200 || (item.status == 0 && server_ok);
        let mut page_ok = group.len() == 1 && status_ok;

        if !status_ok && first_page_failure.is_none() {
            first_page_failure = Some(format!(
                "{}: expected HTTP 200, got {}",
                expected_id.target, item.status
            ));
        }

        // Script marker check on EVERY page, including leaves!
        if input.contract.require_script_marker {
            let expected_marker = expected_rendered_script_marker(size, page);
            let actual_marker = item.script_marker.as_deref().map(str::trim);
            if actual_marker != Some(expected_marker.as_str()) {
                page_ok = false;
                unexecuted_script_pages = unexecuted_script_pages.saturating_add(1);
                if is_leaf {
                    leaf_pages_unexecuted = leaf_pages_unexecuted.saturating_add(1);
                }
                if first_page_failure.is_none() {
                    first_page_failure = Some(format!(
                        "{} ({}): unexecuted script marker (expected `{expected_marker}`, got `{}`)",
                        expected_id.target,
                        if is_leaf { "leaf" } else { "internal" },
                        actual_marker.unwrap_or("<missing>")
                    ));
                }
            }
        }

        // Account check.
        if let Some(expected_acct) = input.contract.expected_account.as_deref() {
            let actual_acct = item
                .rendered_page
                .as_ref()
                .and_then(|p| p.account.as_deref())
                .map(str::trim);
            if actual_acct != Some(expected_acct) {
                page_ok = false;
                wrong_account_pages = wrong_account_pages.saturating_add(1);
                if first_page_failure.is_none() {
                    first_page_failure = Some(format!(
                        "{}: wrong account (expected `{expected_acct}`, got `{}`)",
                        expected_id.target,
                        actual_acct.unwrap_or("<missing>")
                    ));
                }
            }
        }

        // Viewport check.
        if let Some(expected_vp) = input.contract.expected_viewport {
            let actual_vp = item.rendered_page.as_ref().and_then(|p| p.viewport);
            if actual_vp != Some(expected_vp) {
                wrong_viewport_pages = wrong_viewport_pages.saturating_add(1);
                if !fixed_viewport || actual_vp != Some(service_viewport) {
                    page_ok = false;
                    first_page_failure.get_or_insert_with(|| {
                        format!(
                            "{}: wrong viewport (expected {}x{}, got {:?})",
                            expected_id.target, expected_vp.width, expected_vp.height, actual_vp
                        )
                    });
                }
            }
        }

        // Even a diagnostic arm must bind every observed page to the same
        // browser evidence. An unexpected PID is a real contradiction.
        let process_matches = item
            .rendered_page
            .as_ref()
            .zip(input.rendered_lifetime)
            .is_some_and(|(page, life)| super::browser::matches_browser_process(page, life));
        if !process_matches || trial_sandbox_incompatible {
            incompatible_sandbox_pages = incompatible_sandbox_pages.saturating_add(1);
        }
        if !process_matches || (trial_sandbox_incompatible && !known_sandbox_difference) {
            page_ok = false;
            first_page_failure.get_or_insert_with(|| {
                format!(
                    "{}: incompatible sandbox or inconsistent browser process",
                    expected_id.target
                )
            });
        }

        // Context isolation check: two distinct Sessions must never share one browser_context_id.
        if let Some(rp) = item.rendered_page.as_ref()
            && let (Some(sess), Some(ctx)) =
                (rp.session_id.as_deref(), rp.browser_context_id.as_deref())
        {
            if let Some(&prev_sess) = context_to_session.get(ctx)
                && prev_sess != sess
            {
                lending_isolation_ok = false;
                page_ok = false;
                if first_page_failure.is_none() {
                    first_page_failure = Some(format!(
                        "{}: browser context `{ctx}` shared across distinct Sessions `{prev_sess}` and `{sess}`",
                        expected_id.target
                    ));
                }
            } else {
                context_to_session.insert(ctx, sess);
            }
        }

        if page_ok {
            verified_pages = verified_pages.saturating_add(1);
        }
    }

    if !lending_isolation_ok
        && failures
            .iter()
            .all(|f| !f.contains("lending") && !f.contains("context"))
    {
        failures.push("distinct Sessions shared a browser context".to_owned());
    }
    if missing_pages > 0 {
        failures.push(format!("{missing_pages} expected rendered page(s) missing"));
    }
    if duplicate_pages > 0 {
        failures.push(format!(
            "{duplicate_pages} duplicate rendered page delivery(ies)"
        ));
    }
    if unexpected_pages > 0 {
        failures.push(format!("{unexpected_pages} unexpected URL(s) delivered"));
    }
    if unexecuted_script_pages > 0 {
        failures.push(format!(
            "unexecuted script detected on {unexecuted_script_pages} page(s) ({leaf_pages_unexecuted}/{leaf_pages_expected} leaves)"
        ));
    }
    if wrong_account_pages > 0 {
        failures.push(format!(
            "wrong or missing account on {wrong_account_pages} page(s)"
        ));
    }
    if fixed_viewport && wrong_viewport_pages == expected_pages && verified_pages == expected_pages
    {
        profile_differences
            .push("fixed service viewport 1280x800 differs from requested 1280x720".to_owned());
    } else if wrong_viewport_pages > 0 {
        failures.push(format!(
            "wrong or missing viewport on {wrong_viewport_pages} page(s)"
        ));
    }
    if incompatible_sandbox_pages > 0 && !known_sandbox_difference {
        failures.push(format!(
            "incompatible or disabled sandbox on {incompatible_sandbox_pages} page(s)"
        ));
    }
    if let Some(detail) = first_page_failure {
        failures.push(format!("first mismatch: {detail}"));
    }

    match public_session {
        Some(PublicSessionEvidence::Contradicted(reason)) => {
            lending_isolation_ok = false;
            failures.push(reason.to_owned());
        }
        Some(PublicSessionEvidence::Unobserved) => {
            const REASON: &str = "unproved shared public Session: missing rendered context marker";
            if failures.is_empty() && input.adapter_ok {
                eligibility = WitnessEligibility::Ineligible {
                    reason: REASON.to_owned(),
                };
            }
            lending_isolation_ok = false;
            failures.push(REASON.to_owned());
        }
        Some(PublicSessionEvidence::SeparateServicePages) => {
            profile_differences
                .push("service does not provide one shared public Session per job".to_owned());
        }
        Some(PublicSessionEvidence::Shared) | None => {}
    }

    let delivery_ok = input.adapter_ok
        && failures.is_empty()
        && input.browser_launched
        && server_ok
        && lending_isolation_ok
        && cache_condition_ok
        && missing_pages == 0
        && duplicate_pages == 0
        && unexpected_pages == 0
        && unexecuted_script_pages == 0
        && wrong_account_pages == 0
        && verified_pages == expected_pages;
    if delivery_ok && !profile_differences.is_empty() {
        eligibility = WitnessEligibility::Ineligible {
            reason: profile_differences.join("; "),
        };
    }
    failures.extend(profile_differences);

    let false_success_count = if input.adapter_ok {
        input.reported_pages.saturating_sub(verified_pages)
    } else {
        0
    };

    let verdict = RenderedTrialVerdict {
        delivery_ok,
        eligibility,
        verified_pages,
        false_success_count,
        leaf_pages_expected,
        leaf_pages_unexecuted,
        unexecuted_script_pages,
        wrong_account_pages,
        wrong_viewport_pages,
        incompatible_sandbox_pages,
        missing_pages,
        duplicate_pages,
        unexpected_pages,
        lending_isolation_ok,
        cache_condition_ok,
        failure_reason: (!failures.is_empty()).then(|| failures.join("; ")),
    };
    VisitAssessment {
        verdict,
        site_failure,
    }
}

/// Browser lifetime contract checked across consecutive `warm` trials (`#4778`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BrowserLifetimeCondition {
    /// Warm reuse requires at least one browser process / instance to persist
    /// across consecutive jobs in addition to the persistent driver and engine.
    #[default]
    PersistentAcrossJobs,
    /// Warm engine persists across jobs while each Run opens fresh browsers
    /// (must be explicitly disclosed as `BrowserLifetimeScope::FreshPerJob`,
    /// never mislabeled as `ReusedAcrossJobs`).
    EngineWarmFreshBrowserPerJob,
    /// Only the wrapper persists. Every job creates a new tool or linked
    /// engine instance and launches its own browser.
    DriverWarmFreshEnginePerJob,
}

/// Expected warm boundary for each adapter. Cold trials always require a
/// fresh driver, engine and browser regardless of the adapter.
#[must_use]
pub fn expected_lifetime_condition(
    arm: &str,
    lifecycle: LifecycleKind,
) -> BrowserLifetimeCondition {
    match (lifecycle, arm) {
        (LifecycleKind::Warm, "firecrawl" | "lightpanda") => {
            BrowserLifetimeCondition::PersistentAcrossJobs
        }
        (
            LifecycleKind::Warm,
            "collie"
            | "scrapy"
            | "stagehand"
            | "agent-browser"
            | "playwright-cli"
            | "playwright-mcp"
            | "chrome-devtools-mcp"
            | "browser-use"
            | "camoufox"
            | "patchright",
        ) => BrowserLifetimeCondition::DriverWarmFreshEnginePerJob,
        _ => BrowserLifetimeCondition::EngineWarmFreshBrowserPerJob,
    }
}

/// Verdict returned by [`verify_lifecycle_sequence`] across a block/cell's
/// consecutive `warm` or `cold` trials (`#4778`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleSequenceVerdict {
    /// Whether the lifecycle sequence satisfied every process, engine,
    /// browser, and cache boundary invariant.
    pub ok: bool,
    /// Specific violations invalidating a mislabeled warm or cold run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub violations: Vec<String>,
}

/// Verifies process start identity, engine lifetime, browser lifetime, and
/// requested cache condition across a sequence of `warm` or `cold` trials (`#4778`).
///
/// - **Warm:** Require the adapter's declared driver, engine and browser
///   boundaries. A warm wrapper cannot prove engine or browser reuse.
/// - **Cold:** Every required boundary (driver process, engine instance/process,
///   and browser processes/instances) must be strictly new across trials, and
///   requested cache condition must match applied cache condition.
#[must_use]
pub fn verify_lifecycle_sequence(
    lifecycle: LifecycleKind,
    trials: &[&RenderedLifetimeEvidence],
    browser_condition: BrowserLifetimeCondition,
) -> LifecycleSequenceVerdict {
    let issues = lifecycle_issues(lifecycle, trials, browser_condition);
    let mut violations = issues.unavailable;
    violations.extend(issues.mismatches);
    LifecycleSequenceVerdict {
        ok: violations.is_empty(),
        violations,
    }
}

/// Both invalidate a sequence, but only an observed mismatch refutes a claim.
pub(super) struct LifecycleIssues {
    pub(super) unavailable: Vec<String>,
    pub(super) mismatches: Vec<String>,
}

pub(super) fn lifecycle_issues(
    lifecycle: LifecycleKind,
    trials: &[&RenderedLifetimeEvidence],
    browser_condition: BrowserLifetimeCondition,
) -> LifecycleIssues {
    let mut unavailable = Vec::new();
    let mut mismatches = Vec::new();

    if trials.is_empty() {
        unavailable.push("no browser lifetime evidence".to_owned());
    }
    for (idx, trial) in trials.iter().enumerate() {
        let observed = |process: &ProcessStartIdentity| {
            process.pid > 0
                && process.start_time_ticks.is_some()
                && process
                    .boot_id
                    .as_deref()
                    .is_some_and(|id| !id.trim().is_empty())
        };
        if !observed(&trial.driver_process) {
            unavailable.push(format!(
                "trial #{idx}: missing driver process start identity"
            ));
        }
        if !trial.engine_process.as_ref().is_some_and(observed) {
            unavailable.push(format!(
                "trial #{idx}: missing engine process start identity"
            ));
        }
        if trial.browser_processes.is_empty() || !trial.browser_processes.iter().all(observed) {
            unavailable.push(format!(
                "trial #{idx}: missing browser process start identity"
            ));
        }
        if trial.engine_instance_id.trim().is_empty() {
            unavailable.push(format!("trial #{idx}: missing engine_instance_id"));
        }
        if trial.browser_lifetime == BrowserLifetimeScope::None {
            mismatches.push(format!("trial #{idx}: declared no browser launch"));
        }
        if trial.requested_page_cache != trial.applied_page_cache {
            mismatches.push(format!(
                "trial #{idx}: requested page_cache `{}` was not satisfied (applied `{}`)",
                trial.requested_page_cache.label(),
                trial.applied_page_cache.label()
            ));
        }
        if trial.requested_browser_cache_verify != trial.applied_browser_cache_verify {
            mismatches.push(format!(
                "trial #{idx}: requested browser_cache.verify `{}` was not satisfied (applied `{}`)",
                trial.requested_browser_cache_verify.as_str(),
                trial.applied_browser_cache_verify.as_str()
            ));
        }
        if let Err(reason) = verify_opening_cache_mode(trial) {
            mismatches.push(format!("trial #{idx}: {reason}"));
        }
    }

    match lifecycle {
        LifecycleKind::Warm => verify_warm_transitions(trials, browser_condition, &mut mismatches),
        LifecycleKind::Cold => verify_cold_boundaries(trials, &mut mismatches),
    }

    LifecycleIssues {
        unavailable,
        mismatches,
    }
}

fn verify_warm_transitions(
    trials: &[&RenderedLifetimeEvidence],
    browser_condition: BrowserLifetimeCondition,
    violations: &mut Vec<String>,
) {
    let persistent_browser = browser_condition == BrowserLifetimeCondition::PersistentAcrossJobs;
    let fresh_engine = browser_condition == BrowserLifetimeCondition::DriverWarmFreshEnginePerJob;
    for (idx, curr) in trials.iter().enumerate() {
        if !persistent_browser && curr.browser_lifetime != BrowserLifetimeScope::FreshPerJob {
            violations.push(format!(
                "warm trial #{idx}: expected a fresh browser per job"
            ));
        }
        for (prior, prev) in trials[..idx].iter().enumerate() {
            let step = format!("warm transition #{prior}->#{idx}");
            if !prev.driver_process.same_instance(&curr.driver_process) {
                violations.push(format!("{step}: warm driver process changed"));
            }
            let same_engine = prev.engine_instance_id == curr.engine_instance_id;
            let same_process = prev.engine_process == curr.engine_process;
            if fresh_engine {
                // Linked engines live inside the driver. Their fresh instances
                // share a PID, unlike a separate CLI or MCP tool process.
                let linked = prev.engine_process.as_ref() == Some(&prev.driver_process)
                    && curr.engine_process.as_ref() == Some(&curr.driver_process);
                if same_engine || (same_process && !linked) {
                    violations.push(format!("{step}: expected a fresh engine per job"));
                }
            } else if !same_engine {
                violations.push(format!(
                    "{step}: persistent driver spawned a new engine per job"
                ));
            } else if !same_process {
                violations.push(format!("{step}: engine process start identity changed"));
            }
            let reused = prev
                .browser_processes
                .iter()
                .any(|p| curr.browser_processes.contains(p));
            if persistent_browser {
                if !reused || curr.browser_lifetime != BrowserLifetimeScope::ReusedAcrossJobs {
                    violations.push(format!("{step}: warm browser reuse not satisfied"));
                }
            } else if reused
                || prev
                    .browser_instance_ids
                    .iter()
                    .any(|id| curr.browser_instance_ids.contains(id))
            {
                violations.push(format!("{step}: warm job reused a browser declared fresh"));
            }
        }
    }
}

fn verify_cold_boundaries(trials: &[&RenderedLifetimeEvidence], violations: &mut Vec<String>) {
    for (idx, trial) in trials.iter().enumerate() {
        if trial.browser_lifetime == BrowserLifetimeScope::ReusedAcrossJobs {
            violations.push(format!(
                "cold trial #{idx}: cold lifecycle cannot claim `browser_lifetime = reused_across_jobs`"
            ));
        }
    }

    for i in 0..trials.len() {
        for j in (i + 1)..trials.len() {
            let earlier = trials[i];
            let later = trials[j];
            let pair = format!("cold boundary #{i}/#{j}");

            if earlier.driver_process.same_instance(&later.driver_process) {
                violations.push(format!(
                    "{pair}: cold run reused driver process {:?}",
                    later.driver_process
                ));
            }
            if earlier.engine_instance_id == later.engine_instance_id {
                violations.push(format!(
                    "{pair}: cold run reused engine instance `{}`",
                    later.engine_instance_id
                ));
            }
            if let (Some(e), Some(l)) = (&earlier.engine_process, &later.engine_process)
                && e.same_instance(l)
            {
                violations.push(format!("{pair}: cold run reused engine process {l:?}"));
            }
            if earlier.browser_processes.iter().any(|eb| {
                later
                    .browser_processes
                    .iter()
                    .any(|lb| eb.same_instance(lb))
            }) {
                violations.push(format!(
                    "{pair}: cold run reused browser process across trials ({:?} vs {:?})",
                    earlier.browser_processes, later.browser_processes
                ));
            }
            if earlier
                .browser_instance_ids
                .iter()
                .any(|id| later.browser_instance_ids.contains(id))
            {
                violations.push(format!(
                    "{pair}: cold run reused browser instance ID across trials"
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::competitor::CompileAxis;
    use crate::types::{
        BrowserOpeningMetrics, LendingIsolationEvidence, Metric, RenderedPageEvidence,
        SandboxCondition, ThermalState,
    };

    fn make_spec(pages: u64, guarantee_axis: GuaranteeAxis) -> AdapterTrialSpec {
        AdapterTrialSpec {
            scenario: "rendered".to_owned(),
            seed_url: format!("http://rendered.localhost:18080/sites/{pages}/1"),
            proving_ground_addr: "127.0.0.1:18080".to_owned(),
            expected_pages: pages,
            concurrency: 16,
            compile_axis: CompileAxis::Peak,
            guarantee_axis,
            profile_name: format!("peak-{}", guarantee_axis.label()),
            respect_robots: false,
            render_js: true,
            extract_main_content: false,
            timeout_ms: 30_000,
            extra: BTreeMap::new(),
        }
    }

    fn make_observations(pages: u64) -> Value {
        let requests: Vec<Value> = (1..=pages)
            .map(|p| {
                crate::witness::raw_visit::tests::test_obs_req(
                    p,
                    "rendered.localhost",
                    &format!("/sites/{pages}/{p}"),
                    200,
                )
            })
            .collect();
        json!({ "requests": requests, "unrecorded_requests": 0 })
    }

    fn make_rendered_items(pages: u64) -> Vec<AdapterItem> {
        (1..=pages)
            .map(|p| AdapterItem {
                url: format!("http://rendered.localhost:18080/sites/{pages}/{p}"),
                status: 200,
                title: None,
                main_text: None,
                format: None,
                fields: None,
                script_marker: Some(expected_rendered_script_marker(pages, p)),
                rendered_page: Some(RenderedPageEvidence {
                    account: Some(DEFAULT_RENDERED_ACCOUNT.to_owned()),
                    viewport: Some(DEFAULT_RENDERED_VIEWPORT),
                    sandbox: Some(SandboxCondition::Full),
                    session_id: Some(format!("sess-{}", (p - 1) % 16 + 1)),
                    browser_context_id: Some(format!("ctx-{}", (p - 1) % 16 + 1)),
                    public_context_marker: Some("public-fixture".into()),
                    browser_pid: Some(300),
                }),
                bytes: 640,
            })
            .collect()
    }

    fn make_lifetime(
        driver: (u32, u64),
        engine: (u32, u64),
        engine_label: &str,
        browser: (u32, u64),
        browser_lifetime: BrowserLifetimeScope,
    ) -> RenderedLifetimeEvidence {
        let (driver_pid, driver_start) = driver;
        let (engine_pid, engine_start) = engine;
        let (browser_pid, browser_start) = browser;
        RenderedLifetimeEvidence {
            driver_process: ProcessStartIdentity {
                pid: driver_pid,
                start_time_ticks: Some(driver_start),
                boot_id: Some("boot-1".to_owned()),
            },
            engine_process: Some(ProcessStartIdentity {
                pid: engine_pid,
                start_time_ticks: Some(engine_start),
                boot_id: Some("boot-1".to_owned()),
            }),
            engine_instance_id: engine_label.to_owned(),
            browser_processes: vec![ProcessStartIdentity {
                pid: browser_pid,
                start_time_ticks: Some(browser_start),
                boot_id: Some("boot-1".to_owned()),
            }],
            browser_instance_ids: vec![format!("browser-{browser_pid}-{browser_start}")],
            browser_lifetime,
            session_reuse: SessionReuseScope::FreshPerJob,
            requested_page_cache: PageCacheMode::Warm,
            applied_page_cache: PageCacheMode::Warm,
            requested_browser_cache_verify: BrowserCacheVerifyMode::Changed,
            applied_browser_cache_verify: BrowserCacheVerifyMode::Changed,
            opening_metrics: BrowserOpeningMetrics {
                cpu_seconds: Metric::Measured(0.012),
                bytes_read: Metric::Measured(65_536),
                elapsed_opening_ms: Metric::Measured(42.5),
                cache_verify_mode: BrowserCacheVerifyMode::Changed,
                cache_digests: Some(0),
            },
            identity_settings: Some(
                build_rendered_identity_settings(
                    RenderedIdentityProfile::SixteenSeparateIdentities,
                    16,
                    Some(8),
                    SessionRotationSettings::default(),
                    true,
                    "live",
                    BrowserCacheVerifyMode::Changed,
                    true,
                )
                .expect("build identity settings"),
            ),
            lending_isolation: LendingIsolationEvidence::all_preserved(),
            sandbox: SandboxCondition::Full,
            chrome_version: Some("Google Chrome for Testing 135.0.7049.84".to_owned()),
        }
    }

    #[test]
    fn proc_stat_parser_handles_spaces_and_parentheses_in_comm() {
        let line = "12345 (chrome (GPU) main) S 1 12345 12345 0 -1 4194304 10 0 0 0 1 2 0 0 20 0 8 0 987654321 123456 789";
        assert_eq!(parse_linux_proc_stat_start_time(line), Some(987_654_321));
    }

    #[rstest::rstest]
    #[case::only_self_ticks("17 23", Some(40))]
    #[case::excludes_waited_children("17 23 10 5 0 0 0 0 700", Some(40))]
    #[case::saturates("18446744073709551615 1", Some(u64::MAX))]
    #[case::missing_system_ticks("17", None)]
    fn opening_cpu_uses_only_the_process_ticks(#[case] ticks: &str, #[case] expected: Option<u64>) {
        let stat = format!("42 (a) (b)) S 1 1 1 0 -1 0 0 0 0 0 {ticks}");

        assert_eq!(parse_linux_proc_stat_cpu_ticks(&stat), expected);
    }

    #[rstest::rstest]
    #[case::physical_exceeds_cached("read_bytes: 4096\nrchar: 500\n", Some(4096))]
    #[case::malformed_physical("rchar: 500\nread_bytes: ?\n", Some(500))]
    #[case::zero_is_measured("read_bytes: 0\n", Some(0))]
    #[case::no_read_counter("wchar: 1\nwrite_bytes: 4096\n", None)]
    fn opening_io_uses_the_larger_available_read_counter(
        #[case] raw: &str,
        #[case] expected: Option<u64>,
    ) {
        assert_eq!(parse_linux_proc_io_bytes_read(raw), expected);
    }

    #[test]
    fn proc_io_parser_extracts_bytes_read() {
        let io = "rchar: 403000000\nwchar: 1024\nsyscr: 500\nsyscw: 10\nread_bytes: 4096\nwrite_bytes: 0\n";
        assert_eq!(parse_linux_proc_io_bytes_read(io), Some(403_000_000));
    }

    struct RenderedJob {
        spec: AdapterTrialSpec,
        observations: Value,
        items: Vec<AdapterItem>,
        lifetime: RenderedLifetimeEvidence,
        contract: RenderedExpectedContract,
    }

    impl RenderedJob {
        fn new(pages: u64, axis: GuaranteeAxis) -> Self {
            Self {
                spec: make_spec(pages, axis),
                observations: make_observations(pages),
                items: make_rendered_items(pages),
                lifetime: make_lifetime(
                    (100, 1000),
                    (200, 1005),
                    "eng-1",
                    (300, 1010),
                    BrowserLifetimeScope::FreshPerJob,
                ),
                contract: RenderedExpectedContract::default(),
            }
        }

        fn shared() -> Self {
            let mut job = Self::new(3, GuaranteeAxis::Matched);
            job.contract = RenderedExpectedContract::from_spec(&job.spec);
            job.lifetime.session_reuse = SessionReuseScope::SharedWithinJob;
            job.lifetime.identity_settings = Some(
                build_rendered_identity_settings(
                    RenderedIdentityProfile::SharedPublicIdentity,
                    job.spec.concurrency,
                    None,
                    SessionRotationSettings::default(),
                    true,
                    "live",
                    BrowserCacheVerifyMode::Changed,
                    true,
                )
                .expect("shared identity settings"),
            );
            for item in &mut job.items {
                let page = item.rendered_page.as_mut().expect("page evidence");
                page.session_id = Some("session".into());
                page.browser_context_id = Some("context".into());
            }
            job
        }

        fn input(&self) -> RenderedTrialInput<'_> {
            RenderedTrialInput {
                arm: "foxhound",
                spec: &self.spec,
                adapter_ok: true,
                reported_pages: self.spec.expected_pages,
                items: &self.items,
                browser_launched: true,
                observations: Some(&self.observations),
                rendered_lifetime: Some(&self.lifetime),
                contract: &self.contract,
            }
        }
    }

    #[rstest::rstest]
    #[case::fresh_per_job(SessionReuseScope::FreshPerJob)]
    #[case::no_session(SessionReuseScope::None)]
    #[case::reused_across_jobs(SessionReuseScope::ReusedAcrossJobs)]
    #[case::distinct_contexts_declared_shared(SessionReuseScope::SharedWithinJob)]
    fn matched_rendered_requires_shared_public_scope_without_product_specific_settings(
        #[case] scope: SessionReuseScope,
    ) {
        let mut job = RenderedJob::new(3, GuaranteeAxis::Matched);
        job.lifetime.identity_settings = None;
        job.lifetime.session_reuse = scope;
        job.contract = RenderedExpectedContract::from_spec(&job.spec);

        let verdict = verify_rendered_trial(&RenderedTrialInput {
            arm: "playwright",
            ..job.input()
        });

        assert_eq!(
            job.contract.expected_identity_profile,
            Some(RenderedIdentityProfile::SharedPublicIdentity)
        );
        assert!(!verdict.ok(), "{verdict:?}");
        assert!(!verdict.lending_isolation_ok);
    }

    #[rstest::rstest]
    #[case::shared("playwright", Some("public-fixture"), true, true, true)]
    #[case::undisclosed_settings("foxhound", Some("public-fixture"), false, true, true)]
    #[case::previous_undisclosed("foxhound@previous", Some("public-fixture"), false, true, true)]
    #[case::missing("playwright", None, false, false, false)]
    #[case::unavailable("playwright", Some("unavailable"), false, false, false)]
    #[case::isolated("playwright", Some("isolated"), false, true, false)]
    #[case::changed_context("playwright", Some("public-other"), false, true, false)]
    #[case::invalid("playwright", Some("invalid"), false, true, false)]
    #[case::reused("playwright", Some("reused"), false, true, false)]
    fn public_context_marker_is_required_even_without_optional_driver_ids(
        #[case] arm: &str,
        #[case] marker: Option<&str>,
        #[case] delivered: bool,
        #[case] eligible: bool,
        #[case] isolated: bool,
    ) {
        let mut job = RenderedJob::new(3, GuaranteeAxis::Matched);
        for item in &mut job.items {
            let page = item.rendered_page.as_mut().expect("page evidence");
            page.session_id = None;
            page.browser_context_id = None;
        }
        job.items[2]
            .rendered_page
            .as_mut()
            .unwrap()
            .public_context_marker = marker.map(str::to_owned);
        job.lifetime.identity_settings = None;
        job.lifetime.session_reuse = SessionReuseScope::SharedWithinJob;

        let verdict = verify_rendered_trial(&RenderedTrialInput { arm, ..job.input() });

        assert_eq!(verdict.ok(), delivered, "{verdict:?}");
        assert_eq!(verdict.delivery_ok, delivered);
        assert_eq!(verdict.eligibility.is_eligible(), eligible);
        assert_eq!(verdict.lending_isolation_ok, isolated);
        assert_eq!(verdict.false_success_count, 0);
    }

    #[rstest::rstest]
    #[case::shared(None, 16, true, true, true)]
    #[case::isolated_pool(Some(1), 16, true, false, true)]
    #[case::wrong_concurrency(None, 1, true, false, true)]
    #[case::lost_isolation(None, 16, false, false, false)]
    fn shared_profile_checks_the_disclosed_foxhound_settings(
        #[case] pool_limit: Option<u32>,
        #[case] concurrent_pages: u32,
        #[case] preserved: bool,
        #[case] ok: bool,
        #[case] isolation_ok: bool,
    ) {
        let mut job = RenderedJob::shared();
        let settings = job.lifetime.identity_settings.as_mut().expect("settings");
        settings.session_pool_concurrency = pool_limit;
        settings.concurrent_pages = concurrent_pages;
        settings.lending_isolation_preserved = preserved;

        let verdict = verify_rendered_trial(&job.input());

        assert_eq!(verdict.ok(), ok, "{verdict:?}");
        assert_eq!(verdict.lending_isolation_ok, isolation_ok);
    }

    #[test]
    fn shared_profile_rejects_an_opening_cache_mode_that_was_not_applied() {
        let mut job = RenderedJob::shared();
        job.lifetime.opening_metrics.cache_verify_mode = BrowserCacheVerifyMode::EveryLaunch;

        let verdict = verify_rendered_trial(&job.input());

        assert!(!verdict.ok());
        assert!(!verdict.cache_condition_ok);
    }

    #[rstest::rstest]
    #[case::other_session(Some("other"), "context")]
    #[case::other_context_without_session(None, "other")]
    fn shared_profile_rejects_conflicting_session_or_context_ids(
        #[case] session: Option<&str>,
        #[case] context: &str,
    ) {
        let mut job = RenderedJob::shared();
        let page = job.items[2].rendered_page.as_mut().expect("page evidence");
        page.session_id = session.map(str::to_owned);
        page.browser_context_id = Some(context.into());

        let verdict = verify_rendered_trial(&job.input());

        assert!(!verdict.ok());
        assert!(!verdict.lending_isolation_ok);
    }

    #[rstest::rstest]
    #[case::exact_count(3, true, 0)]
    #[case::overreported(4, false, 1)]
    fn rendered_witness_reconciles_reported_and_delivered_pages(
        #[case] reported_pages: u64,
        #[case] ok: bool,
        #[case] false_successes: u64,
    ) {
        let job = RenderedJob::new(3, GuaranteeAxis::Default);

        let verdict = verify_rendered_trial(&RenderedTrialInput {
            reported_pages,
            ..job.input()
        });

        assert_eq!(verdict.ok(), ok, "{verdict:?}");
        assert_eq!(verdict.verified_pages, 3);
        assert_eq!(verdict.false_success_count, false_successes);
    }

    #[test]
    fn rendered_witness_cannot_verify_pages_without_a_browser_lifetime() {
        let job = RenderedJob::new(3, GuaranteeAxis::Default);

        let verdict = verify_rendered_trial(&RenderedTrialInput {
            rendered_lifetime: None,
            ..job.input()
        });

        assert!(!verdict.ok());
        assert_eq!(verdict.verified_pages, 0);
        assert!(!verdict.lending_isolation_ok);
        assert!(!verdict.cache_condition_ok);
    }

    #[test]
    fn rendered_witness_rejects_an_unproved_public_identity_profile() {
        let mut job = RenderedJob::new(3, GuaranteeAxis::Default);
        job.contract.expected_identity_profile =
            Some(RenderedIdentityProfile::SharedPublicIdentity);

        let verdict = verify_rendered_trial(&job.input());

        assert!(!verdict.ok());
        assert!(!verdict.lending_isolation_ok);
    }

    #[test]
    fn rendered_witness_rejects_delivery_on_another_port() {
        let mut job = RenderedJob::new(3, GuaranteeAxis::Default);
        job.items[0].url = "http://rendered.localhost:18081/sites/3/1".into();

        let verdict = verify_rendered_trial(&job.input());

        assert!(!verdict.ok());
        assert_eq!(verdict.unexpected_pages, 1);
        assert_eq!(verdict.missing_pages, 1);
    }

    #[rstest::rstest]
    #[case::confirmed(0, true, true, true, 3, 0)]
    #[case::unobserved(0, false, false, false, 0, 0)]
    #[case::known_failure(503, true, false, true, 2, 1)]
    fn unknown_page_status_requires_a_verified_server_response(
        #[case] status: u16,
        #[case] observed: bool,
        #[case] ok: bool,
        #[case] eligible: bool,
        #[case] verified: u64,
        #[case] false_successes: u64,
    ) {
        let mut job = RenderedJob::new(3, GuaranteeAxis::Default);
        job.items[1].status = status;

        let verdict = verify_rendered_trial(&RenderedTrialInput {
            observations: observed.then_some(&job.observations),
            ..job.input()
        });

        assert_eq!(verdict.ok(), ok, "{verdict:?}");
        assert_eq!(verdict.eligibility.is_eligible(), eligible);
        assert_eq!(verdict.verified_pages, verified);
        assert_eq!(verdict.false_success_count, false_successes);
    }

    #[test]
    fn leaf_script_marker_missing_on_single_leaf_fails_even_when_all_urls_reached() {
        let mut job = RenderedJob::new(15, GuaranteeAxis::Default);
        assert!(is_rendered_leaf_page(15, 15));
        job.items[14].script_marker = None;

        let verdict = verify_rendered_trial(&job.input());

        assert!(!verdict.ok());
        assert_eq!(verdict.leaf_pages_unexecuted, 1);
        assert_eq!(verdict.unexecuted_script_pages, 1);
        assert_eq!(verdict.verified_pages, 14);
        assert_eq!(verdict.false_success_count, 1);
        assert_eq!(verdict.missing_pages, 0);
        assert!(verdict.failure_reason.is_some());
    }

    #[test]
    fn wrong_account_rejects_the_affected_page_even_when_all_urls_were_reached() {
        let mut job = RenderedJob::new(5, GuaranteeAxis::Default);
        job.items[2].rendered_page.as_mut().unwrap().account = Some("wrong-user".into());

        let verdict = verify_rendered_trial(&job.input());

        assert!(!verdict.ok());
        assert_eq!(verdict.wrong_account_pages, 1);
        assert_eq!(verdict.verified_pages, 4);
    }

    #[test]
    fn wrong_viewport_rejects_the_affected_page_even_when_all_urls_were_reached() {
        let mut job = RenderedJob::new(5, GuaranteeAxis::Default);
        job.items[3].rendered_page.as_mut().unwrap().viewport = Some(ViewportSize {
            width: 800,
            height: 600,
        });

        let verdict = verify_rendered_trial(&job.input());

        assert!(!verdict.ok());
        assert_eq!(verdict.wrong_viewport_pages, 1);
        assert_eq!(verdict.verified_pages, 4);
    }

    #[test]
    fn incompatible_sandbox_rejects_the_affected_page_even_when_all_urls_were_reached() {
        let mut job = RenderedJob::new(5, GuaranteeAxis::Default);
        job.items[4].rendered_page.as_mut().unwrap().sandbox =
            Some(SandboxCondition::Incompatible {
                reason: "apparmor userns blocked".into(),
            });

        let verdict = verify_rendered_trial(&job.input());

        assert!(!verdict.ok());
        assert_eq!(verdict.incompatible_sandbox_pages, 1);
        assert_eq!(verdict.verified_pages, 4);
    }

    fn warm_job() -> RenderedLifetimeEvidence {
        make_lifetime(
            (1, 10),
            (2, 20),
            "engine-1",
            (3, 30),
            BrowserLifetimeScope::FreshPerJob,
        )
    }

    #[rstest::rstest]
    #[case::recycled_pid(BrowserLifetimeScope::FreshPerJob, false, true)]
    #[case::nonconsecutive_reuse(BrowserLifetimeScope::FreshPerJob, true, false)]
    #[case::misreported_reuse(BrowserLifetimeScope::ReusedAcrossJobs, false, false)]
    fn fresh_browser_per_job_requires_distinct_processes_and_an_accurate_scope(
        #[case] scope: BrowserLifetimeScope,
        #[case] repeat_first: bool,
        #[case] ok: bool,
    ) {
        let first = warm_job();
        let second = make_lifetime((1, 10), (2, 20), "engine-1", (3, 40), scope);
        let mut jobs = vec![&first, &second];
        if repeat_first {
            jobs.push(&first);
        }

        let verdict = verify_lifecycle_sequence(
            LifecycleKind::Warm,
            &jobs,
            BrowserLifetimeCondition::EngineWarmFreshBrowserPerJob,
        );

        assert_eq!(verdict.ok, ok, "{verdict:?}");
    }

    #[rstest::rstest]
    #[case::engine(RenderedLifetimeEvidence { engine_process: None, ..warm_job() })]
    #[case::browser(RenderedLifetimeEvidence { browser_processes: Vec::new(), ..warm_job() })]
    #[case::driver({
        let mut job = warm_job();
        job.driver_process.start_time_ticks = None;
        job
    })]
    fn unobserved_processes_cannot_prove_browser_freshness(#[case] job: RenderedLifetimeEvidence) {
        let verdict = verify_lifecycle_sequence(
            LifecycleKind::Warm,
            &[&job],
            BrowserLifetimeCondition::EngineWarmFreshBrowserPerJob,
        );

        assert!(!verdict.ok);
        assert_eq!(verdict.violations.len(), 1);
    }

    #[rstest::rstest]
    #[case::stagehand("stagehand", BrowserLifetimeCondition::DriverWarmFreshEnginePerJob)]
    #[case::collie("collie", BrowserLifetimeCondition::DriverWarmFreshEnginePerJob)]
    #[case::foxhound("foxhound", BrowserLifetimeCondition::EngineWarmFreshBrowserPerJob)]
    fn warm_adapters_disclose_the_persistent_process_boundary(
        #[case] arm: &str,
        #[case] expected: BrowserLifetimeCondition,
    ) {
        assert_eq!(
            expected_lifetime_condition(arm, LifecycleKind::Warm),
            expected
        );
    }

    #[rstest::rstest]
    #[case::new_instance("engine-2", true)]
    #[case::wrapper_id("engine-1", false)]
    fn stagehand_recreates_the_linked_engine_inside_a_warm_node_process(
        #[case] second_id: &str,
        #[case] ok: bool,
    ) {
        let warm = LifecycleKind::Warm;
        let condition = expected_lifetime_condition("stagehand", warm);
        let job = |id, pid| {
            make_lifetime(
                (1, 10),
                (1, 10),
                id,
                (pid, 20),
                BrowserLifetimeScope::FreshPerJob,
            )
        };
        let first = job("engine-1", 2);
        let second = job(second_id, 3);

        let verdict = verify_lifecycle_sequence(warm, &[&first, &second], condition);

        assert_eq!(verdict.ok, ok, "{verdict:?}");
    }

    fn conflicting_opening_cache_mode() -> RenderedLifetimeEvidence {
        let mut job = make_lifetime(
            (1, 10),
            (1, 10),
            "engine-1",
            (2, 20),
            BrowserLifetimeScope::FreshPerJob,
        );
        job.opening_metrics.cache_verify_mode = BrowserCacheVerifyMode::EveryLaunch;
        job
    }

    #[rstest::rstest]
    #[case::warm(LifecycleKind::Warm)]
    #[case::cold(LifecycleKind::Cold)]
    fn replay_rejects_an_opening_cache_mode_that_differs_from_the_applied_mode(
        #[case] lifecycle: LifecycleKind,
    ) {
        let job = conflicting_opening_cache_mode();
        let condition = expected_lifetime_condition("foxhound", lifecycle);

        let verdict = verify_lifecycle_sequence(lifecycle, &[&job], condition);

        assert!(!verdict.ok);
        assert_eq!(verdict.violations.len(), 1);
    }

    #[rstest::rstest]
    #[case::warm(LifecycleKind::Warm)]
    #[case::cold(LifecycleKind::Cold)]
    fn conflicting_opening_cache_mode_refutes_the_browser_lifetime(
        #[case] lifecycle: LifecycleKind,
    ) {
        use crate::witness::browser::{BrowserEvidenceError, verify_browser_lifetime};

        let job = conflicting_opening_cache_mode();

        let verdict = verify_browser_lifetime("foxhound", lifecycle, &BTreeMap::new(), &job);

        assert!(matches!(verdict, Err(BrowserEvidenceError::Mismatch(_))));
    }

    #[rstest::rstest]
    #[case::agent_browser("agent-browser", true)]
    #[case::playwright_cli("playwright-cli", true)]
    #[case::playwright_mcp("playwright-mcp", true)]
    #[case::chrome_devtools_mcp("chrome-devtools-mcp", true)]
    #[case::scrapy("scrapy", true)]
    #[case::stagehand("stagehand", true)]
    #[case::browser_use("browser-use", true)]
    #[case::camoufox("camoufox", true)]
    #[case::patchright("patchright", true)]
    #[case::collie("collie", true)]
    #[case::playwright("playwright", false)]
    #[case::puppeteer("puppeteer", false)]
    #[case::foxhound("foxhound", false)]
    #[case::firecrawl("firecrawl", false)]
    #[case::lightpanda("lightpanda", false)]
    fn warm_lifecycle_checks_the_actual_adapter_boundary(#[case] arm: &str, #[case] ok: bool) {
        let first = warm_job();
        let second = make_lifetime(
            (1, 10),
            (4, 40),
            "engine-2",
            (5, 50),
            BrowserLifetimeScope::FreshPerJob,
        );
        let warm = LifecycleKind::Warm;
        let condition = expected_lifetime_condition(arm, warm);

        let verdict = verify_lifecycle_sequence(warm, &[&first, &second], condition);

        assert_eq!(verdict.ok, ok, "{verdict:?}");
    }

    #[rstest::rstest]
    #[case::agent_browser("agent-browser")]
    #[case::playwright_cli("playwright-cli")]
    #[case::playwright_mcp("playwright-mcp")]
    #[case::chrome_devtools_mcp("chrome-devtools-mcp")]
    #[case::scrapy("scrapy")]
    #[case::stagehand("stagehand")]
    #[case::browser_use("browser-use")]
    #[case::camoufox("camoufox")]
    #[case::patchright("patchright")]
    #[case::collie("collie")]
    #[case::lightpanda("lightpanda")]
    fn repeating_the_same_job_cannot_prove_a_fresh_browser(#[case] arm: &str) {
        let first = warm_job();
        let warm = LifecycleKind::Warm;
        let condition = expected_lifetime_condition(arm, warm);

        let verdict = verify_lifecycle_sequence(warm, &[&first, &first], condition);

        assert!(!verdict.ok);
    }

    #[rstest::rstest]
    #[case::new_scrapy_instance_in_the_same_process("scrapy", "engine-2", false)]
    #[case::persistent_playwright_engine("playwright", "engine-1", true)]
    #[case::fresh_firecrawl_browser("firecrawl", "engine-1", false)]
    fn warm_engine_process_and_fresh_browser_must_match_the_adapter(
        #[case] arm: &str,
        #[case] engine: &str,
        #[case] ok: bool,
    ) {
        let warm = LifecycleKind::Warm;
        let condition = expected_lifetime_condition(arm, warm);
        let first = warm_job();
        let second = make_lifetime(
            (1, 10),
            (2, 20),
            engine,
            (5, 50),
            BrowserLifetimeScope::FreshPerJob,
        );

        let verdict = verify_lifecycle_sequence(warm, &[&first, &second], condition);

        assert_eq!(verdict.ok, ok, "{verdict:?}");
    }

    #[rstest::rstest]
    #[case::firecrawl("firecrawl", true)]
    #[case::lightpanda("lightpanda", true)]
    #[case::playwright("playwright", false)]
    fn warm_browser_reuse_must_match_the_adapter(#[case] arm: &str, #[case] ok: bool) {
        let warm = LifecycleKind::Warm;
        let condition = expected_lifetime_condition(arm, warm);
        let first = warm_job();
        let mut second = first.clone();
        second.browser_lifetime = BrowserLifetimeScope::ReusedAcrossJobs;

        let verdict = verify_lifecycle_sequence(warm, &[&first, &second], condition);

        assert_eq!(verdict.ok, ok, "{verdict:?}");
    }

    #[test]
    fn persistent_driver_spawning_new_engine_per_job_fails_warm_reuse() {
        let t0 = make_lifetime(
            (500, 10_000),
            (601, 10_010),
            "engine-run-1",
            (701, 10_020),
            BrowserLifetimeScope::ReusedAcrossJobs,
        );
        let t1 = make_lifetime(
            (500, 10_000),
            (602, 10_500), // New engine spawned per job!
            "engine-run-2",
            (701, 10_020),
            BrowserLifetimeScope::ReusedAcrossJobs,
        );
        let verdict = verify_lifecycle_sequence(
            LifecycleKind::Warm,
            &[&t0, &t1],
            BrowserLifetimeCondition::PersistentAcrossJobs,
        );
        assert!(
            !verdict.ok,
            "spawning a new engine per job must fail warm reuse"
        );
        assert_eq!(verdict.violations.len(), 1);
    }

    #[test]
    fn pid_reuse_with_different_start_time_ticks_is_detected_as_new_process() {
        let t0 = make_lifetime(
            (500, 10_000),
            (601, 10_010),
            "engine-1",
            (701, 10_020),
            BrowserLifetimeScope::ReusedAcrossJobs,
        );
        // Same numeric browser PID 701, but later start_time_ticks => recycled PID!
        let t1 = make_lifetime(
            (500, 10_000),
            (601, 10_010),
            "engine-1",
            (701, 99_999),
            BrowserLifetimeScope::ReusedAcrossJobs,
        );
        let verdict = verify_lifecycle_sequence(
            LifecycleKind::Warm,
            &[&t0, &t1],
            BrowserLifetimeCondition::PersistentAcrossJobs,
        );
        assert!(!verdict.ok, "recycled PID must not spoof browser reuse");
    }

    #[rstest::rstest]
    #[case::fresh((2002, 210), true)]
    #[case::browser_reused((1002, 110), false)]
    fn cold_lifecycle_requires_new_driver_engine_and_browser_at_every_boundary(
        #[case] browser: (u32, u64),
        #[case] ok: bool,
    ) {
        let first = make_lifetime(
            (1000, 100),
            (1001, 105),
            "cold-eng-1",
            (1002, 110),
            BrowserLifetimeScope::FreshPerJob,
        );
        let second = make_lifetime(
            (2000, 200),
            (2001, 205),
            "cold-eng-2",
            browser,
            BrowserLifetimeScope::FreshPerJob,
        );

        let verdict = verify_lifecycle_sequence(
            LifecycleKind::Cold,
            &[&first, &second],
            BrowserLifetimeCondition::PersistentAcrossJobs,
        );

        assert_eq!(verdict.ok, ok, "{verdict:?}");
    }

    fn identity_settings(
        profile: RenderedIdentityProfile,
        contexts_per_process: Option<u32>,
    ) -> RenderedIdentityEffectiveSettings {
        build_rendered_identity_settings(
            profile,
            16,
            contexts_per_process,
            SessionRotationSettings::default(),
            true,
            "live",
            BrowserCacheVerifyMode::Changed,
            true,
        )
        .expect("identity settings")
    }

    #[test]
    fn default_settings_retain_the_default_identity_profile() {
        let defaults = identity_settings(RenderedIdentityProfile::ActualDefaults, None);

        assert_eq!(defaults.profile, RenderedIdentityProfile::ActualDefaults);
    }

    #[test]
    fn sixteen_shared_pages_use_one_browser_without_an_isolated_pool_limit() {
        let shared = identity_settings(
            RenderedIdentityProfile::SharedPublicIdentitySixteenPages,
            None,
        );

        assert_eq!(shared.session_pool_concurrency, None);
        assert_eq!(shared.target_browser_processes, 1);
    }

    #[test]
    fn process_count_sweep_accepts_distinct_counts_at_fixed_rotation() {
        let profile = RenderedIdentityProfile::SixteenSeparateIdentities;
        let two = identity_settings(profile, Some(8));
        let sixteen = identity_settings(profile, Some(1));

        assert_eq!(two.target_browser_processes, 2);
        assert_eq!(sixteen.target_browser_processes, 16);
        assert!(verify_process_count_sweep(&[two, sixteen]).is_ok());
    }

    #[test]
    fn process_count_sweep_rejects_a_rotation_change() {
        let profile = RenderedIdentityProfile::SixteenSeparateIdentities;
        let two = identity_settings(profile, Some(8));
        let mut four = identity_settings(profile, Some(4));
        four.rotation.max_uses = 25;

        let errors = verify_process_count_sweep(&[two, four]).expect_err("rotation changed");

        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn measurement_under_unrelated_host_activity_cannot_settle_defaults() {
        let noisy_probe = HostProbe {
            cpu_idle_percent: Some(62.0),
            cpu_psi_some_avg10: Some(4.5),
            memory_psi_some_avg10: Some(0.0),
            memory_available_percent: Some(80.0),
            memory_pressure_critical: false,
            io_psi_some_avg10: Some(0.0),
            disk_busy_percent: Some(1.0),
            thermal_state: ThermalState::Nominal,
            reserved_cores_idle_percent: Some(95.0),
            thp_state: crate::types::TransparentHugePagesState::Madvise,
            active_conflicting_processes: vec!["cargo-build".to_owned()],
        };
        let verdict = evaluate_defaults_settlement(
            ExecutionClass::StrictExclusive,
            true,
            None,
            Some(&noisy_probe),
        );
        assert!(!verdict.can_settle());

        let quiet_probe = HostProbe {
            cpu_idle_percent: Some(98.5),
            cpu_psi_some_avg10: Some(0.1),
            memory_psi_some_avg10: Some(0.0),
            memory_available_percent: Some(85.0),
            memory_pressure_critical: false,
            io_psi_some_avg10: Some(0.0),
            disk_busy_percent: Some(0.5),
            thermal_state: ThermalState::Nominal,
            reserved_cores_idle_percent: Some(99.0),
            thp_state: crate::types::TransparentHugePagesState::Madvise,
            active_conflicting_processes: Vec::new(),
        };
        assert_eq!(
            evaluate_defaults_settlement(
                ExecutionClass::StrictExclusive,
                true,
                None,
                Some(&quiet_probe),
            ),
            DefaultsSettlementVerdict::EligibleToSettle
        );
        assert!(
            !evaluate_defaults_settlement(
                ExecutionClass::DevIsolated,
                false,
                None,
                Some(&quiet_probe),
            )
            .can_settle()
        );

        let mut low_mem_probe = quiet_probe.clone();
        low_mem_probe.memory_available_percent = Some(10.0);
        let low_mem_verdict = evaluate_defaults_settlement(
            ExecutionClass::StrictExclusive,
            true,
            None,
            Some(&low_mem_probe),
        );
        assert!(
            !low_mem_verdict.can_settle(),
            "memory_available below QuietThresholds::default().min_memory_available_percent must block settlement"
        );

        // Values within QuietThresholds::default() (cpu_psi 1.5 <= 2.0, io_psi 1.5 <= 2.0, disk_busy 8.0 <= 10.0)
        // must remain eligible to settle (no drifted local constants).
        let mut boundary_probe = quiet_probe;
        boundary_probe.cpu_psi_some_avg10 = Some(1.5);
        boundary_probe.io_psi_some_avg10 = Some(1.5);
        boundary_probe.disk_busy_percent = Some(8.0);
        assert_eq!(
            evaluate_defaults_settlement(
                ExecutionClass::StrictExclusive,
                true,
                None,
                Some(&boundary_probe),
            ),
            DefaultsSettlementVerdict::EligibleToSettle
        );
    }

    #[test]
    fn rejects_unavailable_or_mismatched_required_build() {
        let missing = RenderedBuildRequirement {
            build_name: "chrome-for-testing".to_owned(),
            resolved_executable: None,
            required_version: Some("135.0.7049.84".to_owned()),
            probed_version: None,
        };
        assert!(verify_required_rendered_build(&missing).is_err());

        let non_existent = RenderedBuildRequirement {
            build_name: "chrome-for-testing".to_owned(),
            resolved_executable: Some(PathBuf::from("/nonexistent/goodfetch-chrome-test-bin")),
            required_version: Some("135.0.7049.84".to_owned()),
            probed_version: Some("Google Chrome for Testing 135.0.7049.84".to_owned()),
        };
        assert!(verify_required_rendered_build(&non_existent).is_err());

        let fake_exe = std::env::current_exe().expect("current test executable");

        let bare_pe_match = RenderedBuildRequirement {
            build_name: "canonical-chrome".to_owned(),
            resolved_executable: Some(fake_exe.clone()),
            required_version: Some("Google Chrome for Testing 159.0.8154.6".to_owned()),
            probed_version: Some("159.0.8154.6".to_owned()),
        };
        assert!(verify_required_rendered_build(&bare_pe_match).is_ok());

        let bare_pe_mismatch = RenderedBuildRequirement {
            build_name: "canonical-chrome".to_owned(),
            resolved_executable: Some(fake_exe.clone()),
            required_version: Some("Google Chrome for Testing 158.0.0.1".to_owned()),
            probed_version: Some("159.0.8154.6".to_owned()),
        };
        assert!(verify_required_rendered_build(&bare_pe_mismatch).is_err());

        let prefixed_product_mismatch = RenderedBuildRequirement {
            build_name: "canonical-chrome".to_owned(),
            resolved_executable: Some(fake_exe),
            required_version: Some("Chromium 159.0.8154.6".to_owned()),
            probed_version: Some("Google Chrome for Testing 159.0.8154.6".to_owned()),
        };
        assert!(verify_required_rendered_build(&prefixed_product_mismatch).is_err());
    }
}
