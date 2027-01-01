//! Layer 2 feature-by-feature ablation runner (`just bench ablation`, spec
//! #4143, tickets #4170 and #4171).
//!
//! Defaults to `strict-exclusive` via Spec 1's [`HostBackend`], supports
//! `--product foxhound|collie`, single-feature targeting via `--feature <name>`,
//! `--mode wall|counted|both`, `--allow-dev-slot`, and `--dry-run` config
//! verification without affecting `just quick` or `just merge`.
//!
//! Size: one concern, the Layer 2 ablation orchestrator (schema, marginal deltas,
//! interaction overhead, dry-run validation, and `HostBackend` dispatch) kept together
//! alongside its `foxhound` and `collie` product submodules.

pub mod collie;
pub mod foxhound;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};

use crate::ablation::collie::{
    ColliePage, CollieRow, locate_pinned_chrome_cache, run_collie_worker,
};
use crate::ablation::foxhound::{FoxhoundRow, run_foxhound_worker};
use crate::backend::HostBackend;
use crate::identity::HostIdentity;
use crate::proving_ground::{ProvingGroundHandle, ProvingGroundLaunchOptions};
use crate::schema::{
    CallgrindMetrics, CountingVfsMetrics, DhatMetrics, MeasurementMode, MicroError, ValgrindStatus,
};
use crate::session::{HostSessionParams, native_backend, open_host_session, write_pretty_json};
use crate::types::{
    CommandSpec, CoreAssignment, ExecutionClass, Metric, PageCacheMode, ProcessTreeUsage,
    RunTermination,
};
use crate::valgrind::{ValgrindConfig, ValgrindPolicy, resolve_transport, run_callgrind_and_dhat};

/// Schema version stamped on every Layer 2 ablation report.
pub const ABLATION_REPORT_SCHEMA_VERSION: &str = "goodfetch-bench.ablation.v1";

/// Default number of pre-Block-0 warmup iterations executed and discarded per
/// measured warm ablation row before recording metrics (#4693).
pub const DEFAULT_ABLATION_WARMUP_ITERATIONS: u32 = 1;

/// Transparent reference cloud-compute unit price per vCPU-second (USD).
/// Derived from Hetzner dedicated vCPU / standard cloud compute reference (~$0.0414/vCPU-hr).
pub const USD_PER_CPU_SECOND: f64 = 0.000_011_5;

/// Transparent reference memory unit price per RAM·GB·s (USD).
/// Derived from standard cloud RAM reference (~$0.00468/GB-hr).
pub const USD_PER_RAM_GB_SECOND: f64 = 0.000_001_3;

/// Product targeted by `just bench ablation --product <product>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum AblationProduct {
    /// Foxhound HTTP crawl 12-feature ablation (#4170).
    Foxhound,
    /// Collie page-load all-controls-off Row 0 + 6-control ablation (#4171).
    Collie,
}

impl AblationProduct {
    /// Stable kebab-case label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Foxhound => "foxhound",
            Self::Collie => "collie",
        }
    }
}

/// Role of a row inside an ablation table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AblationRowKind {
    /// Minimal all-features-off baseline row (`Row 0` / `core`).
    Core,
    /// Single-feature toggle flipping strictly one setting relative to `Core`.
    SingleFeatureToggle,
    /// Composite row representing the Product's full `Default` profile.
    DefaultComposite,
}

/// Status of an ablation row (active or pending an upstream Product ticket).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AblationRowStatus {
    /// Measured or ready to execute on real Product code.
    Active,
    /// Pending an upstream Product feature ticket (for example `Pending(#2440)` for Collie `Guard: off`).
    Pending {
        /// Upstream tracking issue (for example `#2440`).
        ticket: String,
        /// Actionable explanation of why this row is pending.
        reason: String,
    },
    /// Environment prerequisite unavailable (for example pinned Chrome for Testing not installed).
    Unavailable {
        /// Actionable explanation of the missing prerequisite.
        reason: String,
    },
    /// Control is implemented and disabled in `Row0`, but is not exercised by
    /// this page-load workload and is measured in a dedicated scenario (for
    /// example Collie `+guard` via `#2440`'s `collie` actionability scenario).
    MeasuredSeparately {
        /// Scenario/command that measures this control (e.g. `compare --scenario collie`).
        scenario: String,
        /// Explanation of why page-load ablation does not time this row.
        reason: String,
    },
}

/// One setting key difference between an ablation row and the minimal core.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingDiff {
    /// Canonical setting key name.
    pub key: String,
    /// Value in the minimal core baseline.
    pub baseline: Value,
    /// Value in this ablation row.
    pub active: Value,
}

/// Static configuration plan emitted by `--dry-run` for one ablation row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AblationDryRunRow {
    /// Row identifier (`core`, `+robots_txt`, `row0`, `+filter_lists`, `default`, ...).
    pub name: String,
    /// Optional page variant (for example `/plain` or `/ads` in Collie ablation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<String>,
    /// Row kind (`core`, `single-feature-toggle`, `default-composite`).
    pub kind: AblationRowKind,
    /// Active, Pending(ticket), or Unavailable status.
    pub status: AblationRowStatus,
    /// Human-readable description.
    pub description: String,
    /// Full resolved settings map for this row.
    pub resolved_settings: BTreeMap<String, Value>,
    /// Exact differences relative to the minimal core row.
    pub diff_from_core: Vec<SettingDiff>,
}

/// Internal worker output payload written by `__ablation-worker`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AblationWorkerOutput {
    /// Row identifier.
    pub row_name: String,
    /// Requested page count (`N1` or `N2`).
    pub pages_requested: u64,
    /// Verified completed results reported by the Product.
    pub verified_results: u64,
    /// Elapsed wall-clock milliseconds.
    pub wall_ms: f64,
    /// User CPU seconds.
    pub cpu_user_s: f64,
    /// System/kernel CPU seconds.
    pub cpu_sys_s: f64,
    /// Integrated memory-time (`RAM·GB·s`).
    pub ram_gb_s: f64,
    /// Peak resident memory in bytes.
    pub memory_peak_bytes: u64,
    /// Network bytes transferred (populated for Collie `/plain` vs `/ads`).
    #[serde(default)]
    pub bytes_transferred: u64,
    /// Structural `CountedWork` counters observed.
    pub counted_work: Metric<BTreeMap<String, u64>>,
    /// Deterministic `CountingVfs` sync/open counts observed.
    #[serde(default)]
    pub counting_vfs: CountingVfsMetrics,
}

/// Absolute measured metrics for one ablation row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AblationMetrics {
    /// Verified completed results in this measurement.
    pub verified_results: u64,
    /// Wall-clock duration in milliseconds.
    pub wall_ms: f64,
    /// Total CPU seconds (`cpu_user_s + cpu_sys_s`).
    pub cpu_s: f64,
    /// Memory-time integral (`RAM·GB·s`).
    pub ram_gb_s: f64,
    /// Peak whole-process-tree memory in bytes.
    pub memory_peak_bytes: u64,
    /// Network bytes transferred (used for Collie `/ads` savings).
    #[serde(default)]
    pub bytes_transferred: u64,
    /// Single-point / `N1` total instruction count `I(N1)` under Callgrind (when available).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_ir: Option<u64>,
    /// 2-point marginal instruction count `I(N2) - I(N1)` under Callgrind (only populated for 2-point runs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marginal_ir: Option<i64>,
    /// Total heap allocations under DHAT (when available).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allocs: Option<u64>,
    /// Real SQLite/file sync count via `CountingVfs`.
    pub fsyncs: u64,
    /// Normalized USD cost per 1,000 verified results (`$/1,000 verified`).
    pub usd_per_1k_verified: f64,
    /// Raw Callgrind metrics at `N1` and `N2` when counted Valgrind ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callgrind_n1: Option<CallgrindMetrics>,
    /// Raw Callgrind metrics at `N2`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callgrind_n2: Option<CallgrindMetrics>,
    /// Raw DHAT metrics when counted Valgrind ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dhat: Option<DhatMetrics>,
    /// Valgrind availability/routing status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valgrind_status: Option<ValgrindStatus>,
    /// Structural `CountedWork` snapshot.
    pub counted_work: Metric<BTreeMap<String, u64>>,
}

/// Marginal cost delta of an ablation row relative to its minimal core (`row - core`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MarginalDelta {
    /// `Δwall_ms`.
    pub delta_wall_ms: f64,
    /// `ΔCPU·s`.
    pub delta_cpu_s: f64,
    /// `ΔRAM·GB·s`.
    pub delta_ram_gb_s: f64,
    /// `Δmemory.peak` in bytes.
    pub delta_memory_peak_bytes: i64,
    /// `Δbytes` transferred (negative on `/ads` means ad-blocking byte savings!).
    #[serde(default)]
    pub delta_bytes_transferred: i64,
    /// Single-point / `N1` `Δtotal_Ir` relative to core (when Callgrind ran on both).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_total_ir: Option<i64>,
    /// 2-point marginal `Δmarginal_Ir` relative to core (when 2-point Callgrind ran on both).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_marginal_ir: Option<i64>,
    /// `Δallocs` relative to core (when DHAT ran on both).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_allocs: Option<i64>,
    /// `Δfsync` relative to core (`CountingVfs`).
    pub delta_fsyncs: i64,
    /// Normalized `Δ$/1,000 verified results`.
    pub delta_usd_per_1k_verified: f64,
}

impl MarginalDelta {
    /// Computes `row - baseline`.
    #[must_use]
    pub fn between(row: &AblationMetrics, baseline: &AblationMetrics) -> Self {
        Self {
            delta_wall_ms: row.wall_ms - baseline.wall_ms,
            delta_cpu_s: row.cpu_s - baseline.cpu_s,
            delta_ram_gb_s: row.ram_gb_s - baseline.ram_gb_s,
            delta_memory_peak_bytes: signed_diff_u64(
                row.memory_peak_bytes,
                baseline.memory_peak_bytes,
            ),
            delta_bytes_transferred: signed_diff_u64(
                row.bytes_transferred,
                baseline.bytes_transferred,
            ),
            delta_total_ir: match (row.total_ir, baseline.total_ir) {
                (Some(r), Some(b)) => Some(signed_diff_u64(r, b)),
                _ => None,
            },
            delta_marginal_ir: match (row.marginal_ir, baseline.marginal_ir) {
                (Some(r), Some(b)) => Some(r.saturating_sub(b)),
                _ => None,
            },
            delta_allocs: match (row.allocs, baseline.allocs) {
                (Some(r), Some(b)) => Some(signed_diff_u64(r, b)),
                _ => None,
            },
            delta_fsyncs: signed_diff_u64(row.fsyncs, baseline.fsyncs),
            delta_usd_per_1k_verified: row.usd_per_1k_verified - baseline.usd_per_1k_verified,
        }
    }
}

/// Cross-feature interaction overhead: `Default - (Core + sum(marginals))`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InteractionOverhead {
    /// Names of the single-feature toggles summed into the additive prediction.
    pub summed_features: Vec<String>,
    /// `Default - (Core + sum(Δwall_ms))`.
    pub wall_ms: f64,
    /// `Default - (Core + sum(ΔCPU·s))`.
    pub cpu_s: f64,
    /// `Default - (Core + sum(ΔRAM·GB·s))`.
    pub ram_gb_s: f64,
    /// `Default - (Core + sum(Δmemory.peak))`.
    pub memory_peak_bytes: i64,
    /// `Default - (Core + sum(Δtotal_Ir))`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_ir: Option<i64>,
    /// `Default - (Core + sum(Δmarginal_Ir))`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marginal_ir: Option<i64>,
    /// `Default - (Core + sum(Δallocs))`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allocs: Option<i64>,
    /// `Default - (Core + sum(Δfsync))`.
    pub fsyncs: i64,
    /// `Default - (Core + sum(Δ$/1,000 verified))`.
    pub usd_per_1k_verified: f64,
}

/// Complete record for one row in an [`AblationReport`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AblationRowResult {
    /// Dry-run configuration plan and settings diff for this row.
    pub plan: AblationDryRunRow,
    /// Measured metrics (absent on `--dry-run`, `Pending`, or `Unavailable` rows).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<AblationMetrics>,
    /// Marginal delta relative to this product/page's minimal core row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marginal: Option<MarginalDelta>,
}

/// Transparent cost-model disclosure stamped into every [`AblationReport`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CostModel {
    /// Reference USD per vCPU-second.
    pub usd_per_cpu_second: f64,
    /// Reference USD per RAM·GB·s.
    pub usd_per_ram_gb_second: f64,
}

impl Default for CostModel {
    fn default() -> Self {
        Self {
            usd_per_cpu_second: USD_PER_CPU_SECOND,
            usd_per_ram_gb_second: USD_PER_RAM_GB_SECOND,
        }
    }
}

/// Structured Layer 2 ablation report emitted by `just bench ablation`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AblationReport {
    /// Schema version (`goodfetch-bench.ablation.v1`).
    pub schema_version: String,
    /// Product ablated (`foxhound` or `collie`).
    pub product: AblationProduct,
    /// Measurement mode (`wall`, `counted`, or `both`).
    pub mode: MeasurementMode,
    /// Whether this report was produced by `--dry-run` config verification.
    pub dry_run: bool,
    /// Execution class (`strict-exclusive` default; `dev-isolated` under `--allow-dev-slot`).
    pub execution_class: ExecutionClass,
    /// Whether this report is publishable (`true` only on valid `strict-exclusive` non-dry-run runs).
    pub publishable: bool,
    /// Optional `HostIdentity` stamped for non-dry-run executions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_identity: Option<HostIdentity>,
    /// Host warnings recorded when running under `--allow-invalidated-artifact`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_warnings: Vec<String>,
    /// Cost normalization parameters.
    pub cost_model: CostModel,
    /// Per-row plans, absolute metrics, and marginal deltas.
    pub rows: Vec<AblationRowResult>,
    /// Interaction overhead `Default - (Core + sum(marginals))` when both `Core`,
    /// all default-active single toggles, and `Default` were measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interaction_overhead: Option<InteractionOverhead>,
    /// Configured pre-Block-0 warmup iterations per measured warm row (#4693).
    pub warmup_iterations_configured: u32,
    /// Total pre-Block-0 warmup iterations executed and discarded before measured rows (#4693).
    pub warmup_iterations_discarded: u64,
}

impl AblationReport {
    /// Renders a human-readable Markdown ablation table including marginal
    /// deltas and interaction overhead.
    #[must_use]
    pub fn format_markdown_table(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "# Layer 2 {} Ablation Report (mode={}, class={}, dry_run={})\n",
            self.product.label(),
            self.mode.label(),
            self.execution_class.label(),
            self.dry_run
        );
        out.push_str(
            "| Row | Page | Status | Δwall_ms | ΔCPU·s | ΔRAM·GB·s | Δpeak_KB | Δbytes | Δtotal_Ir | Δmarginal_Ir | Δallocs | Δfsync | Δ$/1k |\n",
        );
        out.push_str("|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n");
        for row in &self.rows {
            format_ablation_markdown_row(&mut out, row);
        }
        if let Some(io) = &self.interaction_overhead {
            let total_ir = io
                .total_ir
                .map_or_else(|| "n/a".to_owned(), |v| format!("{v:+}"));
            let marginal_ir = io
                .marginal_ir
                .map_or_else(|| "n/a".to_owned(), |v| format!("{v:+}"));
            let allocs = io
                .allocs
                .map_or_else(|| "n/a".to_owned(), |v| format!("{v:+}"));
            let _ = writeln!(
                out,
                "| **interaction (`Default - (Core + sum)`)** | - | active | {:+.2} | {:+.5} | {:+.6} | {:+} | - | {} | {} | {} | {:+} | {:+.6} |",
                io.wall_ms,
                io.cpu_s,
                io.ram_gb_s,
                io.memory_peak_bytes / 1024,
                total_ir,
                marginal_ir,
                allocs,
                io.fsyncs,
                io.usd_per_1k_verified,
            );
        }
        out
    }
}

fn format_ablation_markdown_row(out: &mut String, row: &AblationRowResult) {
    let page = row.plan.page.as_deref().unwrap_or("-");
    let status = match &row.plan.status {
        AblationRowStatus::Active => "active".to_owned(),
        AblationRowStatus::Pending { ticket, .. } => format!("Pending({ticket})"),
        AblationRowStatus::Unavailable { .. } => "unavailable".to_owned(),
        AblationRowStatus::MeasuredSeparately { scenario, .. } => {
            format!("measured via `{scenario}`")
        }
    };
    if let Some(d) = &row.marginal {
        let total_ir = d
            .delta_total_ir
            .map_or_else(|| "n/a".to_owned(), |v| format!("{v:+}"));
        let marginal_ir = d
            .delta_marginal_ir
            .map_or_else(|| "n/a".to_owned(), |v| format!("{v:+}"));
        let allocs = d
            .delta_allocs
            .map_or_else(|| "n/a".to_owned(), |v| format!("{v:+}"));
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | {:+.2} | {:+.5} | {:+.6} | {:+} | {:+} | {} | {} | {} | {:+} | {:+.6} |",
            row.plan.name,
            page,
            status,
            d.delta_wall_ms,
            d.delta_cpu_s,
            d.delta_ram_gb_s,
            d.delta_memory_peak_bytes / 1024,
            d.delta_bytes_transferred,
            total_ir,
            marginal_ir,
            allocs,
            d.delta_fsyncs,
            d.delta_usd_per_1k_verified,
        );
    } else if let Some(m) = &row.metrics {
        let total_ir = m
            .total_ir
            .map_or_else(|| "n/a".to_owned(), |v| v.to_string());
        let marginal_ir = m
            .marginal_ir
            .map_or_else(|| "n/a".to_owned(), |v| v.to_string());
        let allocs = m.allocs.map_or_else(|| "n/a".to_owned(), |v| v.to_string());
        let _ = writeln!(
            out,
            "| `{}` | {} | {} (base) | {:.2} | {:.5} | {:.6} | {} | {} | {} | {} | {} | {} | {:.6} |",
            row.plan.name,
            page,
            status,
            m.wall_ms,
            m.cpu_s,
            m.ram_gb_s,
            m.memory_peak_bytes / 1024,
            m.bytes_transferred,
            total_ir,
            marginal_ir,
            allocs,
            m.fsyncs,
            m.usd_per_1k_verified,
        );
    } else {
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | - | - | - | - | - | - | - | - | - | - |",
            row.plan.name, page, status
        );
    }
}

/// Request parameters for `goodfetch-bench ablation`.
#[derive(Clone, Debug)]
pub struct AblationRequest {
    /// Product to ablate (`foxhound` or `collie`).
    pub product: AblationProduct,
    /// Optional single-feature selector (for example `+durability:batch` or `filter_lists`).
    pub feature: Option<String>,
    /// Measurement mode (`wall`, `counted`, or `both`).
    pub mode: MeasurementMode,
    /// Verify resolved settings and single-feature diffs without executing workloads.
    pub dry_run: bool,
    /// Opt into `dev-isolated` execution class (`publishable = false`).
    pub allow_dev_slot: bool,
    /// Allow `dev-isolated` wall runs to proceed with `invalidated_host` on quiet-host breach.
    pub allow_invalidated_artifact: bool,
    /// OS page-cache conditioning mode (`cold`, `warm`, or `unchanged`).
    pub page_cache: PageCacheMode,
    /// Policy governing Valgrind Callgrind/DHAT on counted runs.
    pub valgrind_policy: ValgrindPolicy,
    /// Base page count `N1` for Foxhound crawls (`N2 = 2 * N1` for 2-point marginal `ΔIr`).
    pub pages: u64,
    /// Number of pre-Block-0 warmup iterations executed and discarded per warm
    /// row before timing (`0` disables warmup; skipped under `PageCacheMode::Cold`
    /// and pure `MeasurementMode::Counted`; `#4693`).
    pub warmup_iterations: u32,
    /// Deterministic Proving ground seed.
    pub seed: u64,
    /// Explicit quiet-share cores for `dev-isolated` wall runs.
    pub quiet_cores: Vec<u32>,
    /// Optional exclusive host lock file path override.
    pub lock_path: Option<PathBuf>,
    /// Optional path to `goodfetch-proving-ground` binary.
    pub proving_ground_bin: Option<PathBuf>,
    /// Optional already-running Proving ground address.
    pub proving_ground_addr: Option<SocketAddr>,
    /// Optional Valgrind executable override.
    pub valgrind_bin: Option<PathBuf>,
    /// Optional Linux container image for off-Linux Valgrind routing.
    pub valgrind_container_image: Option<String>,
    /// Optional `GOODFETCH_BROWSERS_PATH` resolved in `main` for Collie pinned Chrome lookup.
    pub browsers_path: Option<PathBuf>,
    /// Optional `GOODFETCH_HOME` resolved in `main` for Collie pinned Chrome lookup.
    pub goodfetch_home: Option<PathBuf>,
    /// Optional OS default Goodfetch home dir (e.g. `$XDG_DATA_HOME/goodfetch`,
    /// `~/Library/Application Support/goodfetch`, `%APPDATA%\goodfetch`) resolved in `main`.
    pub default_goodfetch_home: Option<PathBuf>,
    /// Optional JSON output path.
    pub json_out: Option<PathBuf>,
    /// Exact reproduction command line.
    pub reproduction_command: String,
}

impl Default for AblationRequest {
    fn default() -> Self {
        Self {
            product: AblationProduct::Foxhound,
            feature: None,
            mode: MeasurementMode::Wall,
            dry_run: false,
            allow_dev_slot: false,
            allow_invalidated_artifact: false,
            page_cache: PageCacheMode::Unchanged,
            valgrind_policy: ValgrindPolicy::Auto,
            pages: 10,
            warmup_iterations: DEFAULT_ABLATION_WARMUP_ITERATIONS,
            seed: 4170,
            quiet_cores: Vec::new(),
            lock_path: None,
            proving_ground_bin: None,
            proving_ground_addr: None,
            valgrind_bin: None,
            valgrind_container_image: None,
            browsers_path: None,
            goodfetch_home: None,
            default_goodfetch_home: None,
            json_out: None,
            reproduction_command: "goodfetch-bench ablation".to_owned(),
        }
    }
}

/// Runs Layer 2 ablation using the active OS's native [`HostBackend`].
///
/// # Errors
///
/// Returns [`MicroError`] on invalid targets, host-gate failure, or worker errors.
pub fn run_ablation(request: &AblationRequest) -> Result<AblationReport, MicroError> {
    let backend = native_backend();
    run_ablation_with_backend(request, backend.as_ref())
}

/// Runs Layer 2 ablation against an injected [`HostBackend`].
///
/// # Errors
///
/// Returns [`MicroError`] on invalid targets, host-gate refusal, or execution failure.
pub fn run_ablation_with_backend(
    request: &AblationRequest,
    backend: &dyn HostBackend,
) -> Result<AblationReport, MicroError> {
    run_ablation_with_backend_locked(request, backend, false)
}

pub(crate) fn run_ablation_with_backend_locked(
    request: &AblationRequest,
    backend: &dyn HostBackend,
    lock_already_held: bool,
) -> Result<AblationReport, MicroError> {
    let execution_class = if request.allow_dev_slot {
        ExecutionClass::DevIsolated
    } else {
        ExecutionClass::StrictExclusive
    };

    match request.product {
        AblationProduct::Foxhound => {
            run_foxhound_ablation(request, backend, execution_class, lock_already_held)
        }
        AblationProduct::Collie => {
            run_collie_ablation(request, backend, execution_class, lock_already_held)
        }
    }
}

/// Builds the selected Collie rows for `feature_filter` (always including `Row0`
/// first so marginal deltas can be computed on both `/plain` and `/ads`).
///
/// # Errors
///
/// Returns [`MicroError::UnknownTarget`] if `feature_filter` is unrecognized.
pub fn select_collie_rows(feature_filter: Option<&str>) -> Result<Vec<CollieRow>, MicroError> {
    match feature_filter {
        None => Ok(CollieRow::all().to_vec()),
        Some(raw) => {
            let row = CollieRow::parse(raw)?;
            if row == CollieRow::Row0 {
                Ok(vec![CollieRow::Row0])
            } else {
                Ok(vec![CollieRow::Row0, row])
            }
        }
    }
}

fn collie_dry_run_row(row: CollieRow, page: ColliePage) -> AblationDryRunRow {
    AblationDryRunRow {
        name: row.name().to_owned(),
        page: Some(page.path().to_owned()),
        kind: row.kind(),
        status: row.status(),
        description: row.description().to_owned(),
        resolved_settings: row.resolved_settings(),
        diff_from_core: row.diff_from_row0(),
    }
}

fn ablation_build_profile(mode: MeasurementMode) -> &'static str {
    if cfg!(debug_assertions) {
        "dev"
    } else if mode == MeasurementMode::Counted {
        "bench"
    } else {
        "release"
    }
}

fn run_collie_ablation(
    request: &AblationRequest,
    backend: &dyn HostBackend,
    execution_class: ExecutionClass,
    lock_already_held: bool,
) -> Result<AblationReport, MicroError> {
    let selected = select_collie_rows(request.feature.as_deref())?;
    let cost_model = CostModel::default();

    if request.dry_run {
        let mut plans = Vec::with_capacity(selected.len() * 2);
        for page in ColliePage::all() {
            for &row in &selected {
                plans.push(collie_dry_run_row(row, page));
            }
        }
        return build_dry_run_report(
            AblationProduct::Collie,
            request,
            execution_class,
            plans,
            cost_model,
        );
    }

    let needs_wall = matches!(request.mode, MeasurementMode::Wall | MeasurementMode::Both);
    let needs_counted = matches!(
        request.mode,
        MeasurementMode::Counted | MeasurementMode::Both
    );

    if needs_counted && request.valgrind_policy == ValgrindPolicy::Require {
        let _ = resolve_transport(&ValgrindConfig {
            policy: request.valgrind_policy,
            valgrind_bin: request.valgrind_bin.clone(),
            container_image: request.valgrind_container_image.clone(),
            build_profile: ablation_build_profile(request.mode).to_owned(),
            adblock_seeded: false,
            trace_children: true,
        })?;
    }

    let session = open_host_session(
        &HostSessionParams {
            lock_label: "ablation:collie",
            execution_class,
            allow_invalidated_artifact: request.allow_invalidated_artifact,
            requires_timed_gate: needs_wall,
            lock_already_held,
            page_cache: request.page_cache,
            network_shaper: crate::types::NetworkShaperMode::None,
            quiet_cores: &request.quiet_cores,
            lock_path: request.lock_path.as_deref(),
            build_profile: ablation_build_profile(request.mode),
            reproduction_command: &request.reproduction_command,
        },
        backend,
    )?;

    let chrome_cache = locate_pinned_chrome_cache(
        request.browsers_path.as_deref(),
        request.goodfetch_home.as_deref(),
        request.default_goodfetch_home.as_deref(),
    );

    let (rows, warmup_iterations_discarded) = match chrome_cache {
        Err(reason) => (build_unavailable_collie_rows(&selected, &reason), 0),
        Ok(browsers_root) => execute_collie_rows(
            &selected,
            &browsers_root,
            backend,
            request,
            session.core_assignment.as_ref(),
            &cost_model,
        )?,
    };

    let any_measured = rows.iter().any(|r| r.metrics.is_some());
    let report = AblationReport {
        schema_version: ABLATION_REPORT_SCHEMA_VERSION.to_owned(),
        product: AblationProduct::Collie,
        mode: request.mode,
        dry_run: false,
        execution_class,
        publishable: session.host_identity.is_publishable() && any_measured,
        host_identity: Some(session.host_identity),
        host_warnings: session.host_warnings,
        cost_model,
        rows,
        interaction_overhead: None,
        warmup_iterations_configured: request.warmup_iterations,
        warmup_iterations_discarded,
    };
    write_pretty_json(request.json_out.as_deref(), &report, "AblationReport")?;
    Ok(report)
}

fn build_unavailable_collie_rows(selected: &[CollieRow], reason: &str) -> Vec<AblationRowResult> {
    let mut rows = Vec::with_capacity(selected.len() * 2);
    for page in ColliePage::all() {
        for &row in selected {
            let mut plan = collie_dry_run_row(row, page);
            if matches!(plan.status, AblationRowStatus::Active) {
                plan.status = AblationRowStatus::Unavailable {
                    reason: reason.to_owned(),
                };
            }
            rows.push(AblationRowResult {
                plan,
                metrics: None,
                marginal: None,
            });
        }
    }
    rows
}

fn start_ablation_proving_ground(
    request: &AblationRequest,
    core_assignment: Option<&CoreAssignment>,
) -> Result<ProvingGroundHandle, MicroError> {
    match request.proving_ground_addr {
        Some(addr) => Ok(ProvingGroundHandle::connect(addr)),
        None => ProvingGroundHandle::start_with_options(
            request.seed,
            request.proving_ground_bin.as_deref(),
            &ProvingGroundLaunchOptions {
                workers: core_assignment.and_then(CoreAssignment::proving_ground_workers),
                pinned_cores: core_assignment
                    .map_or_else(Vec::new, |a| a.proving_ground_cores.clone()),
                ..ProvingGroundLaunchOptions::default()
            },
        ),
    }
}

fn execute_collie_rows(
    selected: &[CollieRow],
    browsers_root: &Path,
    backend: &dyn HostBackend,
    request: &AblationRequest,
    core_assignment: Option<&CoreAssignment>,
    cost_model: &CostModel,
) -> Result<(Vec<AblationRowResult>, u64), MicroError> {
    let pg = start_ablation_proving_ground(request, core_assignment)?;
    let current_exe = std::env::current_exe().map_err(|source| MicroError::Io {
        context: "resolving current goodfetch-bench executable".to_owned(),
        source,
    })?;
    let pinned_cores = core_assignment
        .map(|a| a.tool_cores.clone())
        .unwrap_or_default();

    let mut rows = Vec::with_capacity(selected.len() * 2);
    let mut warmup_discarded_total: u64 = 0;
    for page in ColliePage::all() {
        let mut baseline: Option<AblationMetrics> = None;
        for &row in selected {
            let plan = collie_dry_run_row(row, page);
            if !matches!(plan.status, AblationRowStatus::Active) {
                rows.push(AblationRowResult {
                    plan,
                    metrics: None,
                    marginal: None,
                });
                continue;
            }
            let (metrics, discarded) = measure_collie_row(
                row,
                page,
                pg.address(),
                browsers_root,
                &current_exe,
                backend,
                request,
                &pinned_cores,
                cost_model,
            )?;
            warmup_discarded_total = warmup_discarded_total.saturating_add(discarded);
            let marginal = if row == CollieRow::Row0 {
                baseline = Some(metrics.clone());
                None
            } else {
                baseline
                    .as_ref()
                    .map(|base| MarginalDelta::between(&metrics, base))
            };
            rows.push(AblationRowResult {
                plan,
                metrics: Some(metrics),
                marginal,
            });
        }
    }
    Ok((rows, warmup_discarded_total))
}

#[expect(
    clippy::too_many_arguments,
    reason = "measuring one Collie (row, page) needs explicit host, browser cache, and request context"
)]
fn measure_collie_row(
    row: CollieRow,
    page: ColliePage,
    pg_addr: SocketAddr,
    browsers_root: &Path,
    worker_bin: &Path,
    backend: &dyn HostBackend,
    request: &AblationRequest,
    pinned_cores: &[u32],
    cost_model: &CostModel,
) -> Result<(AblationMetrics, u64), MicroError> {
    let needs_counted = matches!(
        request.mode,
        MeasurementMode::Counted | MeasurementMode::Both
    );
    let tmp = create_ablation_temp_dir(&format!("Collie row `{}`", row.name()))?;
    let args_without_out = vec![
        "__ablation-worker".to_owned(),
        "--product".to_owned(),
        "collie".to_owned(),
        "--row".to_owned(),
        row.name().to_owned(),
        "--page".to_owned(),
        page.path().to_owned(),
        "--proving-ground-addr".to_owned(),
        pg_addr.to_string(),
        "--browsers-root".to_owned(),
        browsers_root.display().to_string(),
    ];
    let brick = format!("ablation/collie/{}{}", row.name(), page.path());
    let (worker, usage, discarded) = run_ablation_worker_with_warmup(
        backend,
        worker_bin,
        &args_without_out,
        tmp.path(),
        row.name(),
        &brick,
        request,
        pinned_cores,
    )?;

    let vg = if needs_counted {
        let vg_config = ValgrindConfig {
            policy: request.valgrind_policy,
            valgrind_bin: request.valgrind_bin.clone(),
            container_image: request.valgrind_container_image.clone(),
            build_profile: ablation_build_profile(request.mode).to_owned(),
            adblock_seeded: matches!(row, CollieRow::FilterLists | CollieRow::Default),
            trace_children: true,
        };
        let outcome = run_callgrind_and_dhat(&brick, worker_bin, &args_without_out, 1, &vg_config)?;
        TwoPointValgrind::from_single_point(outcome)
    } else {
        TwoPointValgrind::default()
    };

    Ok((
        assemble_ablation_metrics(worker, &usage, vg, cost_model),
        discarded,
    ))
}

/// Builds the selected Foxhound rows for `feature_filter` (always including
/// `Core` as the first row so marginal deltas can be computed).
///
/// # Errors
///
/// Returns [`MicroError::UnknownTarget`] if `feature_filter` is unrecognized.
pub fn select_foxhound_rows(feature_filter: Option<&str>) -> Result<Vec<FoxhoundRow>, MicroError> {
    match feature_filter {
        None => Ok(FoxhoundRow::all().to_vec()),
        Some(raw) => {
            let row = FoxhoundRow::parse(raw)?;
            if row == FoxhoundRow::Core {
                Ok(vec![FoxhoundRow::Core])
            } else {
                Ok(vec![FoxhoundRow::Core, row])
            }
        }
    }
}

fn foxhound_dry_run_row(row: FoxhoundRow) -> AblationDryRunRow {
    AblationDryRunRow {
        name: row.name().to_owned(),
        page: None,
        kind: row.kind(),
        status: AblationRowStatus::Active,
        description: row.description().to_owned(),
        resolved_settings: row.resolved_settings(),
        diff_from_core: row.diff_from_core(),
    }
}

fn build_dry_run_report(
    product: AblationProduct,
    request: &AblationRequest,
    execution_class: ExecutionClass,
    plans: Vec<AblationDryRunRow>,
    cost_model: CostModel,
) -> Result<AblationReport, MicroError> {
    let rows = plans
        .into_iter()
        .map(|plan| AblationRowResult {
            plan,
            metrics: None,
            marginal: None,
        })
        .collect();
    let report = AblationReport {
        schema_version: ABLATION_REPORT_SCHEMA_VERSION.to_owned(),
        product,
        mode: request.mode,
        dry_run: true,
        execution_class,
        publishable: false,
        host_identity: None,
        host_warnings: Vec::new(),
        cost_model,
        rows,
        interaction_overhead: None,
        warmup_iterations_configured: request.warmup_iterations,
        warmup_iterations_discarded: 0,
    };
    write_pretty_json(request.json_out.as_deref(), &report, "AblationReport")?;
    Ok(report)
}

fn run_foxhound_ablation(
    request: &AblationRequest,
    backend: &dyn HostBackend,
    execution_class: ExecutionClass,
    lock_already_held: bool,
) -> Result<AblationReport, MicroError> {
    let selected = select_foxhound_rows(request.feature.as_deref())?;
    let cost_model = CostModel::default();

    if request.dry_run {
        let plans = selected.into_iter().map(foxhound_dry_run_row).collect();
        return build_dry_run_report(
            AblationProduct::Foxhound,
            request,
            execution_class,
            plans,
            cost_model,
        );
    }

    if request.pages == 0 || request.pages > 5_000 {
        return Err(MicroError::InvalidArgument(format!(
            "--pages must be in 1..=5000 for Foxhound ablation, got {}",
            request.pages
        )));
    }

    let needs_wall = matches!(request.mode, MeasurementMode::Wall | MeasurementMode::Both);
    let session = open_host_session(
        &HostSessionParams {
            lock_label: "ablation:foxhound",
            execution_class,
            allow_invalidated_artifact: request.allow_invalidated_artifact,
            requires_timed_gate: needs_wall,
            lock_already_held,
            page_cache: request.page_cache,
            network_shaper: crate::types::NetworkShaperMode::None,
            quiet_cores: &request.quiet_cores,
            lock_path: request.lock_path.as_deref(),
            build_profile: ablation_build_profile(request.mode),
            reproduction_command: &request.reproduction_command,
        },
        backend,
    )?;

    let pg = start_ablation_proving_ground(request, session.core_assignment.as_ref())?;
    let current_exe = std::env::current_exe().map_err(|source| MicroError::Io {
        context: "resolving current goodfetch-bench executable".to_owned(),
        source,
    })?;
    let pinned_cores = session
        .core_assignment
        .as_ref()
        .map(|a| a.tool_cores.clone())
        .unwrap_or_default();

    let mut measured_by_row: BTreeMap<FoxhoundRow, AblationMetrics> = BTreeMap::new();
    let mut warmup_iterations_discarded: u64 = 0;
    for &row in &selected {
        let (metrics, discarded) = measure_foxhound_row(
            row,
            pg.address(),
            &current_exe,
            backend,
            request,
            &pinned_cores,
            &cost_model,
        )?;
        warmup_iterations_discarded = warmup_iterations_discarded.saturating_add(discarded);
        measured_by_row.insert(row, metrics);
    }

    let core_metrics = measured_by_row.get(&FoxhoundRow::Core).cloned();
    let mut rows = Vec::with_capacity(selected.len());
    for &row in &selected {
        let metrics = measured_by_row.get(&row).cloned();
        let marginal = match (&metrics, &core_metrics) {
            (Some(m), Some(core)) if row != FoxhoundRow::Core => {
                Some(MarginalDelta::between(m, core))
            }
            _ => None,
        };
        rows.push(AblationRowResult {
            plan: foxhound_dry_run_row(row),
            metrics,
            marginal,
        });
    }

    let interaction_overhead = compute_foxhound_interaction_overhead(&measured_by_row);
    let any_measured = rows.iter().any(|r| r.metrics.is_some());

    let report = AblationReport {
        schema_version: ABLATION_REPORT_SCHEMA_VERSION.to_owned(),
        product: AblationProduct::Foxhound,
        mode: request.mode,
        dry_run: false,
        execution_class,
        publishable: session.host_identity.is_publishable() && any_measured,
        host_identity: Some(session.host_identity),
        host_warnings: session.host_warnings,
        cost_model,
        rows,
        interaction_overhead,
        warmup_iterations_configured: request.warmup_iterations,
        warmup_iterations_discarded,
    };
    write_pretty_json(request.json_out.as_deref(), &report, "AblationReport")?;
    Ok(report)
}

#[derive(Default)]
struct TwoPointValgrind {
    total_ir: Option<u64>,
    marginal_ir: Option<i64>,
    allocs: Option<u64>,
    callgrind_n1: Option<CallgrindMetrics>,
    callgrind_n2: Option<CallgrindMetrics>,
    dhat: Option<DhatMetrics>,
    valgrind_status: Option<ValgrindStatus>,
}

impl TwoPointValgrind {
    fn from_single_point(outcome: crate::valgrind::ValgrindOutcome) -> Self {
        Self {
            total_ir: outcome.callgrind.as_ref().map(|cg| cg.ir),
            marginal_ir: None,
            allocs: outcome.dhat.as_ref().map(|d| d.allocs),
            callgrind_n1: outcome.callgrind,
            callgrind_n2: None,
            dhat: outcome.dhat,
            valgrind_status: Some(outcome.status),
        }
    }

    fn from_two_point(
        outcome_n1: crate::valgrind::ValgrindOutcome,
        callgrind_n2: Option<CallgrindMetrics>,
    ) -> Self {
        let total_ir = outcome_n1.callgrind.as_ref().map(|cg| cg.ir);
        let marginal_ir = match (&outcome_n1.callgrind, &callgrind_n2) {
            (Some(c1), Some(c2)) => Some(signed_diff_u64(c2.ir, c1.ir)),
            _ => None,
        };
        Self {
            total_ir,
            marginal_ir,
            allocs: outcome_n1.dhat.as_ref().map(|d| d.allocs),
            callgrind_n1: outcome_n1.callgrind,
            callgrind_n2,
            dhat: outcome_n1.dhat,
            valgrind_status: Some(outcome_n1.status),
        }
    }
}

fn run_foxhound_two_point_valgrind(
    row: FoxhoundRow,
    pg_addr: SocketAddr,
    worker_bin: &Path,
    request: &AblationRequest,
) -> Result<TwoPointValgrind, MicroError> {
    let n1 = request.pages;
    let n2 = (request.pages * 2).min(10_000);
    let vg_config = ValgrindConfig {
        policy: request.valgrind_policy,
        valgrind_bin: request.valgrind_bin.clone(),
        container_image: request.valgrind_container_image.clone(),
        build_profile: if cfg!(debug_assertions) {
            "dev".to_owned()
        } else {
            "bench".to_owned()
        },
        adblock_seeded: matches!(row, FoxhoundRow::FilterLists | FoxhoundRow::Default),
        trace_children: row.uses_attached_ipc(),
    };
    let args_n1 = ablation_worker_args(row, pg_addr, n1, None);
    let outcome_n1 = run_callgrind_and_dhat(
        &format!("ablation/foxhound/{}/n1", row.name()),
        worker_bin,
        &args_n1,
        n1,
        &vg_config,
    )?;
    let callgrind_n2 = if outcome_n1.callgrind.is_some() {
        let args_n2 = ablation_worker_args(row, pg_addr, n2, None);
        let outcome_n2 = run_callgrind_and_dhat(
            &format!("ablation/foxhound/{}/n2", row.name()),
            worker_bin,
            &args_n2,
            n2,
            &vg_config,
        )?;
        outcome_n2.callgrind
    } else {
        None
    };
    Ok(TwoPointValgrind::from_two_point(outcome_n1, callgrind_n2))
}

fn effective_ablation_warmup_iterations(request: &AblationRequest) -> u32 {
    let needs_wall = matches!(request.mode, MeasurementMode::Wall | MeasurementMode::Both);
    if needs_wall && request.page_cache != PageCacheMode::Cold {
        request.warmup_iterations
    } else {
        0
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared ablation warmup + measured execution helper eliminates duplication across Foxhound and Collie rows"
)]
fn run_ablation_worker_with_warmup(
    backend: &dyn HostBackend,
    worker_bin: &Path,
    args_without_out: &[String],
    tmp_dir: &Path,
    row_name: &str,
    brick: &str,
    request: &AblationRequest,
    pinned_cores: &[u32],
) -> Result<(AblationWorkerOutput, ProcessTreeUsage, u64), MicroError> {
    let needs_wall = matches!(request.mode, MeasurementMode::Wall | MeasurementMode::Both);
    let warmup_runs = effective_ablation_warmup_iterations(request);
    if warmup_runs > 0 {
        let warmup_out = tmp_dir.join("warmup-worker.json");
        let mut warmup_args = args_without_out.to_vec();
        warmup_args.push("--out".to_owned());
        warmup_args.push(warmup_out.display().to_string());
        for _ in 0..warmup_runs {
            let _discarded = run_ablation_worker_via_backend(
                backend,
                worker_bin,
                warmup_args.clone(),
                &warmup_out,
                row_name,
                brick,
                request.page_cache,
                pinned_cores,
            )?;
        }
    }

    let out_file = tmp_dir.join("worker.json");
    let mut worker_args = args_without_out.to_vec();
    worker_args.push("--out".to_owned());
    worker_args.push(out_file.display().to_string());
    let (worker, usage) = run_ablation_worker_via_backend(
        backend,
        worker_bin,
        worker_args,
        &out_file,
        row_name,
        brick,
        if needs_wall {
            request.page_cache
        } else {
            PageCacheMode::Unchanged
        },
        if needs_wall { pinned_cores } else { &[] },
    )?;
    Ok((worker, usage, u64::from(warmup_runs)))
}

fn measure_foxhound_row(
    row: FoxhoundRow,
    pg_addr: SocketAddr,
    worker_bin: &Path,
    backend: &dyn HostBackend,
    request: &AblationRequest,
    pinned_cores: &[u32],
    cost_model: &CostModel,
) -> Result<(AblationMetrics, u64), MicroError> {
    let needs_counted = matches!(
        request.mode,
        MeasurementMode::Counted | MeasurementMode::Both
    );

    let tmp = create_ablation_temp_dir(&format!("ablation row `{}`", row.name()))?;
    let args_without_out = ablation_worker_args(row, pg_addr, request.pages, None);
    let brick = format!("ablation/foxhound/{}", row.name());
    let (worker, usage, discarded) = run_ablation_worker_with_warmup(
        backend,
        worker_bin,
        &args_without_out,
        tmp.path(),
        row.name(),
        &brick,
        request,
        pinned_cores,
    )?;

    let vg = if needs_counted {
        run_foxhound_two_point_valgrind(row, pg_addr, worker_bin, request)?
    } else {
        TwoPointValgrind::default()
    };

    Ok((
        assemble_ablation_metrics(worker, &usage, vg, cost_model),
        discarded,
    ))
}

fn assemble_ablation_metrics(
    worker: AblationWorkerOutput,
    usage: &ProcessTreeUsage,
    vg: TwoPointValgrind,
    cost_model: &CostModel,
) -> AblationMetrics {
    let wall_ms = usage.wall_seconds * 1_000.0;
    let cpu_s = usage
        .cpu
        .copied_value()
        .map_or(0.0, |c| c.user_seconds + c.system_seconds);
    let ram_gb_s = usage.ram_gb_seconds.copied_value().unwrap_or(0.0);
    let memory_peak_bytes = usage
        .peak_memory_bytes
        .copied_value()
        .unwrap_or(0)
        .max(worker.memory_peak_bytes);
    let usd_per_1k_verified =
        normalized_usd_per_1k(cpu_s, ram_gb_s, worker.verified_results, cost_model);

    AblationMetrics {
        verified_results: worker.verified_results,
        wall_ms,
        cpu_s,
        ram_gb_s,
        memory_peak_bytes,
        bytes_transferred: worker.bytes_transferred,
        total_ir: vg.total_ir,
        marginal_ir: vg.marginal_ir,
        allocs: vg.allocs,
        fsyncs: worker.counting_vfs.syncs,
        usd_per_1k_verified,
        callgrind_n1: vg.callgrind_n1,
        callgrind_n2: vg.callgrind_n2,
        dhat: vg.dhat,
        valgrind_status: vg.valgrind_status,
        counted_work: worker.counted_work,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared ablation worker launcher routes both wall and counted runs through HostBackend"
)]
fn run_ablation_worker_via_backend(
    backend: &dyn HostBackend,
    worker_bin: &Path,
    worker_args: Vec<String>,
    out_file: &Path,
    row_name: &str,
    brick: &str,
    page_cache: PageCacheMode,
    pinned_cores: &[u32],
) -> Result<(AblationWorkerOutput, ProcessTreeUsage), MicroError> {
    let cmd = CommandSpec {
        program: worker_bin.to_path_buf(),
        args: worker_args,
        cwd: None,
        env: BTreeMap::new(),
        timeout: Duration::from_secs(120),
        page_cache,
        pinned_cores: pinned_cores.to_vec(),
        sample_interval: Duration::from_millis(25),
    };
    let run = backend.run_workload(&cmd)?;
    match run.termination {
        RunTermination::Exited { code: Some(0) } => {}
        other => {
            return Err(MicroError::WorkerFailed {
                brick: brick.to_owned(),
                detail: format!("ablation worker did not exit cleanly: {other:?}"),
            });
        }
    }
    Ok((read_ablation_worker(out_file, row_name)?, run.usage))
}

fn create_ablation_temp_dir(label: &str) -> Result<TempDir, MicroError> {
    TempDir::new().map_err(|source| MicroError::Io {
        context: format!("creating temp dir for {label}"),
        source,
    })
}

fn ablation_worker_args(
    row: FoxhoundRow,
    pg_addr: SocketAddr,
    pages: u64,
    out_file: Option<&Path>,
) -> Vec<String> {
    let mut args = vec![
        "__ablation-worker".to_owned(),
        "--product".to_owned(),
        "foxhound".to_owned(),
        "--row".to_owned(),
        row.name().to_owned(),
        "--proving-ground-addr".to_owned(),
        pg_addr.to_string(),
        "--pages".to_owned(),
        pages.to_string(),
    ];
    if let Some(path) = out_file {
        args.push("--out".to_owned());
        args.push(path.display().to_string());
    }
    args
}

#[expect(
    clippy::disallowed_methods,
    reason = "reads one ablation worker JSON output file synchronously"
)]
fn read_ablation_worker(path: &Path, row_name: &str) -> Result<AblationWorkerOutput, MicroError> {
    let raw = std::fs::read_to_string(path).map_err(|source| MicroError::WorkerFailed {
        brick: format!("ablation/{row_name}"),
        detail: format!("missing worker output `{}`: {source}", path.display()),
    })?;
    serde_json::from_str(&raw).map_err(|source| MicroError::Json {
        context: format!("parsing ablation worker output `{}`", path.display()),
        source,
    })
}

pub(crate) fn diff_settings(
    base: &BTreeMap<String, Value>,
    current: &BTreeMap<String, Value>,
) -> Vec<SettingDiff> {
    let mut diffs = Vec::new();
    for (key, value) in current {
        if base.get(key) != Some(value) {
            diffs.push(SettingDiff {
                key: key.clone(),
                baseline: base.get(key).cloned().unwrap_or(Value::Null),
                active: value.clone(),
            });
        }
    }
    diffs
}

tokio::task_local! {
    static RPC_BUDGET: (tokio::time::Instant, Duration);
}

/// The competitive driver runs all client calls inline under `block_on`.
/// Scope the clock to this job, including the first handshake on a warm
/// connection. Neither the engine's tasks nor the next job inherit it.
pub(crate) fn with_rpc_budget<T>(
    spec: &crate::adapter::AdapterTrialSpec,
    started: std::time::Instant,
    job: impl FnOnce() -> T,
) -> T {
    if spec.guarantee_axis == crate::competitor::GuaranteeAxis::Matched
        && !crate::antibot_w8::is_w8_scenario(&spec.scenario)
    {
        let limit = Duration::from_millis(spec.timeout_ms);
        RPC_BUDGET.sync_scope((started.into(), limit), job)
    } else {
        job()
    }
}

fn reply_timeout() -> Duration {
    RPC_BUDGET
        .try_with(|(started, limit)| limit.saturating_sub(started.elapsed()))
        .unwrap_or(Duration::from_secs(60))
}

pub(crate) async fn rpc_call<R, W>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
    writer: &mut W,
    id: u64,
    method: &str,
    params: &Value,
    label: &str,
) -> Result<Value, MicroError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    writer
        .write_all(format!("{req}\n").as_bytes())
        .await
        .map_err(|source| MicroError::Io {
            context: format!("{label}: writing `{method}`"),
            source,
        })?;
    writer.flush().await.map_err(|source| MicroError::Io {
        context: format!("{label}: flushing `{method}`"),
        source,
    })?;

    loop {
        let next = tokio::time::timeout(reply_timeout(), lines.next_line())
            .await
            .map_err(|_| MicroError::Io {
                context: format!("{label}: waiting for `{method}` reply"),
                source: std::io::ErrorKind::TimedOut.into(),
            })?
            .map_err(|source| MicroError::Io {
                context: format!("{label}: reading `{method}` reply"),
                source,
            })?
            .ok_or_else(|| MicroError::Io {
                context: format!("{label}: engine closed before `{method}` reply"),
                source: std::io::ErrorKind::UnexpectedEof.into(),
            })?;
        let parsed: Value = serde_json::from_str(&next).map_err(|source| MicroError::Json {
            context: format!("{label}: parsing `{method}` JSON-RPC line"),
            source,
        })?;
        let matches_id = parsed
            .get("id")
            .is_some_and(|v| v.as_u64() == Some(id) || v.as_str() == Some(&id.to_string()));
        if matches_id {
            return Ok(parsed);
        }
    }
}

pub(crate) fn check_rpc_ok(reply: &Value, method: &str, label: &str) -> Result<(), MicroError> {
    if let Some(err) = reply.get("error") {
        return Err(MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!("JSON-RPC `{method}` returned error: {err}"),
        });
    }
    Ok(())
}

/// Computes `Default - (Core + sum(marginals))` when `Core`, `Default`, and all
/// default-active single-feature rows were measured.
#[must_use]
pub fn compute_foxhound_interaction_overhead(
    measured: &BTreeMap<FoxhoundRow, AblationMetrics>,
) -> Option<InteractionOverhead> {
    let core = measured.get(&FoxhoundRow::Core)?;
    let default_row = measured.get(&FoxhoundRow::Default)?;

    let active_toggles = FoxhoundRow::default_active_toggles();
    let mut sum_wall_ms = 0.0f64;
    let mut sum_cpu_s = 0.0f64;
    let mut sum_ram_gb_s = 0.0f64;
    let mut sum_peak: i64 = 0;
    let mut sum_fsyncs: i64 = 0;
    let mut sum_usd = 0.0f64;
    let mut sum_total_ir: Option<i64> = core.total_ir.and(default_row.total_ir).map(|_| 0i64);
    let mut sum_ir: Option<i64> = core.marginal_ir.and(default_row.marginal_ir).map(|_| 0i64);
    let mut sum_allocs: Option<i64> = core.allocs.and(default_row.allocs).map(|_| 0i64);
    let mut names = Vec::with_capacity(active_toggles.len());

    for toggle in active_toggles {
        let row = measured.get(&toggle)?;
        let delta = MarginalDelta::between(row, core);
        names.push(toggle.name().to_owned());
        sum_wall_ms += delta.delta_wall_ms;
        sum_cpu_s += delta.delta_cpu_s;
        sum_ram_gb_s += delta.delta_ram_gb_s;
        sum_peak = sum_peak.saturating_add(delta.delta_memory_peak_bytes);
        sum_fsyncs = sum_fsyncs.saturating_add(delta.delta_fsyncs);
        sum_usd += delta.delta_usd_per_1k_verified;
        sum_total_ir = match (sum_total_ir, delta.delta_total_ir) {
            (Some(acc), Some(v)) => Some(acc.saturating_add(v)),
            _ => None,
        };
        sum_ir = match (sum_ir, delta.delta_marginal_ir) {
            (Some(acc), Some(v)) => Some(acc.saturating_add(v)),
            _ => None,
        };
        sum_allocs = match (sum_allocs, delta.delta_allocs) {
            (Some(acc), Some(v)) => Some(acc.saturating_add(v)),
            _ => None,
        };
    }

    let default_delta = MarginalDelta::between(default_row, core);
    Some(InteractionOverhead {
        summed_features: names,
        wall_ms: default_delta.delta_wall_ms - sum_wall_ms,
        cpu_s: default_delta.delta_cpu_s - sum_cpu_s,
        ram_gb_s: default_delta.delta_ram_gb_s - sum_ram_gb_s,
        memory_peak_bytes: default_delta
            .delta_memory_peak_bytes
            .saturating_sub(sum_peak),
        total_ir: match (default_delta.delta_total_ir, sum_total_ir) {
            (Some(def_ir), Some(s_ir)) => Some(def_ir.saturating_sub(s_ir)),
            _ => None,
        },
        marginal_ir: match (default_delta.delta_marginal_ir, sum_ir) {
            (Some(def_ir), Some(s_ir)) => Some(def_ir.saturating_sub(s_ir)),
            _ => None,
        },
        allocs: match (default_delta.delta_allocs, sum_allocs) {
            (Some(def_a), Some(s_a)) => Some(def_a.saturating_sub(s_a)),
            _ => None,
        },
        fsyncs: default_delta.delta_fsyncs.saturating_sub(sum_fsyncs),
        usd_per_1k_verified: default_delta.delta_usd_per_1k_verified - sum_usd,
    })
}

/// Computes normalized `$/1,000 verified results` from CPU-seconds and RAM-GB-seconds.
#[expect(
    clippy::cast_precision_loss,
    reason = "verified result counts fit cleanly in f64"
)]
#[must_use]
pub fn normalized_usd_per_1k(
    cpu_s: f64,
    ram_gb_s: f64,
    verified_results: u64,
    cost_model: &CostModel,
) -> f64 {
    let denom = verified_results.max(1) as f64;
    let total_usd =
        (cpu_s * cost_model.usd_per_cpu_second) + (ram_gb_s * cost_model.usd_per_ram_gb_second);
    (total_usd / denom) * 1_000.0
}

pub(crate) fn signed_diff_u64(a: u64, b: u64) -> i64 {
    if a >= b {
        i64::try_from(a - b).unwrap_or(i64::MAX)
    } else {
        let mag = i64::try_from(b - a).unwrap_or(i64::MAX);
        -mag
    }
}

/// Runs the internal `__ablation-worker` dispatch for one product row.
///
/// # Errors
///
/// Returns [`MicroError`] if the product/row is invalid or execution fails.
pub fn run_ablation_worker(
    product: AblationProduct,
    row_name: &str,
    page: Option<&str>,
    pg_addr: SocketAddr,
    pages: u64,
    browsers_root: Option<&Path>,
    attached_engine_bin: &Path,
) -> Result<AblationWorkerOutput, MicroError> {
    match product {
        AblationProduct::Foxhound => {
            let row = FoxhoundRow::parse(row_name)?;
            run_foxhound_worker(row, pg_addr, pages, attached_engine_bin)
        }
        AblationProduct::Collie => {
            let row = CollieRow::parse(row_name)?;
            let collie_page = ColliePage::parse(page.unwrap_or("/plain"))?;
            let root = browsers_root.ok_or_else(|| {
                MicroError::InvalidArgument(
                    "Collie ablation worker requires `--browsers-root <path>`".to_owned(),
                )
            })?;
            run_collie_worker(row, collie_page, pg_addr, root)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ablation::foxhound::FOXHOUND_HANDLER_CONCURRENCY;

    #[test]
    fn foxhound_ablation_defines_minimal_core_12_single_toggles_and_default() {
        assert_eq!(FoxhoundRow::single_toggles().len(), 12);
        assert_eq!(FoxhoundRow::all().len(), 14);

        let core = FoxhoundRow::Core.resolved_settings();
        assert_eq!(core["fetch.tier"], serde_json::json!("http"));
        assert_eq!(core["run_state.durability"], serde_json::json!("off"));
        assert_eq!(
            core["site_preferences.respect_robots_txt"],
            serde_json::json!(false)
        );
        assert_eq!(
            core["politeness"],
            serde_json::json!({
                "sharing": "run",
                "domain": { "delay": 0, "concurrency": Value::Null },
            })
        );
        assert_eq!(
            core["crawl.handler.concurrency"],
            serde_json::json!(FOXHOUND_HANDLER_CONCURRENCY)
        );
        assert_eq!(core["frontier.learning"], serde_json::json!(false));
        assert_eq!(core["provenance.log"], serde_json::json!(false));
        assert_eq!(core["dataset.records"], serde_json::json!(false));
        assert_eq!(core["fetch.block_classification"], serde_json::json!(false));
        assert_eq!(
            core["filter_lists"],
            serde_json::json!({ "ads": false, "trackers": false, "annoyances": false })
        );
        assert_eq!(core["engine.transport"], serde_json::json!("linked"));

        for row in FoxhoundRow::all() {
            let resolved = row.resolved_settings();
            assert_eq!(
                resolved["crawl.handler.concurrency"],
                serde_json::json!(FOXHOUND_HANDLER_CONCURRENCY),
                "handler concurrency must stay constant across all Foxhound rows (`{}`)",
                row.name()
            );
            let crawl_json = row.crawl_settings_json("127.0.0.1", "article.localhost");
            assert_eq!(
                crawl_json["crawl"]["handler"]["concurrency"],
                serde_json::json!(FOXHOUND_HANDLER_CONCURRENCY),
                "crawl.handler.concurrency must stay constant in emitted settings (`{}`)",
                row.name()
            );
        }
        let core_crawl = FoxhoundRow::Core.crawl_settings_json("127.0.0.1", "article.localhost");
        assert!(core_crawl["politeness"]["domain"]["concurrency"].is_null());
        assert_eq!(
            core_crawl["politeness"]["domain"]["delay"],
            serde_json::json!(0)
        );
        let ram_crawl =
            FoxhoundRow::PolitenessRam.crawl_settings_json("127.0.0.1", "article.localhost");
        assert_eq!(ram_crawl["politeness"]["sharing"], serde_json::json!("run"));
        assert_eq!(
            ram_crawl["politeness"]["domain"]["concurrency"],
            serde_json::json!(FOXHOUND_HANDLER_CONCURRENCY)
        );
        let shared_crawl =
            FoxhoundRow::PolitenessShared.crawl_settings_json("127.0.0.1", "article.localhost");
        assert_eq!(
            shared_crawl["politeness"]["sharing"],
            serde_json::json!("shared")
        );
        assert_eq!(
            shared_crawl["politeness"]["domain"]["concurrency"],
            serde_json::json!(FOXHOUND_HANDLER_CONCURRENCY)
        );

        for toggle in FoxhoundRow::single_toggles() {
            let diffs = toggle.diff_from_core();
            assert_eq!(
                diffs.len(),
                1,
                "Foxhound toggle `{}` must flip strictly ONE setting relative to Core, got {diffs:?}",
                toggle.name()
            );
            // Round-trip CLI parsing both with and without leading `+`.
            assert_eq!(
                FoxhoundRow::parse(toggle.name()).expect("parse with +"),
                toggle
            );
            let stripped = toggle.name().trim_start_matches('+');
            assert_eq!(
                FoxhoundRow::parse(stripped).expect("parse without +"),
                toggle
            );
        }

        let default_diffs = FoxhoundRow::Default.diff_from_core();
        assert_eq!(
            default_diffs.len(),
            FoxhoundRow::default_active_toggles().len(),
            "Default row must activate exactly its default-active feature set"
        );
    }

    #[test]
    fn interaction_overhead_equals_default_minus_core_plus_sum_of_marginals() {
        let cost = CostModel::default();
        let make = |wall: f64,
                    cpu: f64,
                    ram: f64,
                    peak: u64,
                    total_ir: u64,
                    marginal_ir: i64,
                    allocs: u64,
                    fsyncs: u64| {
            AblationMetrics {
                verified_results: 100,
                wall_ms: wall,
                cpu_s: cpu,
                ram_gb_s: ram,
                memory_peak_bytes: peak,
                bytes_transferred: 0,
                total_ir: Some(total_ir),
                marginal_ir: Some(marginal_ir),
                allocs: Some(allocs),
                fsyncs,
                usd_per_1k_verified: normalized_usd_per_1k(cpu, ram, 100, &cost),
                callgrind_n1: None,
                callgrind_n2: None,
                dhat: None,
                valgrind_status: None,
                counted_work: Metric::Measured(BTreeMap::new()),
            }
        };

        let mut measured = BTreeMap::new();
        measured.insert(
            FoxhoundRow::Core,
            make(
                100.0, 0.10, 0.01, 10_000_000, 2_000_000, 1_000_000, 1_000, 0,
            ),
        );
        // Each of the 8 default-active toggles adds +5ms, +0.01 CPU·s, +0.001 RAM·GB·s, +1MB peak, +200k total_ir, +100k marginal_ir, +100 allocs, +2 fsyncs.
        for toggle in FoxhoundRow::default_active_toggles() {
            measured.insert(
                toggle,
                make(
                    105.0, 0.11, 0.011, 11_000_000, 2_200_000, 1_100_000, 1_100, 2,
                ),
            );
        }
        // Additive prediction for 8 toggles: wall=140, cpu=0.18, ram=0.018, peak=18MB, total_ir=3.6M, marginal_ir=1.8M, allocs=1800, fsyncs=16.
        // Set Default slightly higher to verify exact interaction overhead delta (+12ms, +0.02 CPU·s, +3MB, +75k total_ir, +50k marginal_ir, +250 allocs, +4 fsyncs).
        measured.insert(
            FoxhoundRow::Default,
            make(
                152.0, 0.20, 0.020, 21_000_000, 3_675_000, 1_850_000, 2_050, 20,
            ),
        );

        let overhead =
            compute_foxhound_interaction_overhead(&measured).expect("interaction overhead");
        assert_eq!(overhead.summed_features.len(), 8);
        assert!((overhead.wall_ms - 12.0).abs() < 1e-6);
        assert!((overhead.cpu_s - 0.02).abs() < 1e-9);
        assert!((overhead.ram_gb_s - 0.002).abs() < 1e-9);
        assert_eq!(overhead.memory_peak_bytes, 3_000_000);
        assert_eq!(overhead.total_ir, Some(75_000));
        assert_eq!(overhead.marginal_ir, Some(50_000));
        assert_eq!(overhead.allocs, Some(250));
        assert_eq!(overhead.fsyncs, 4);
    }

    #[test]
    fn ablation_metrics_separate_total_ir_from_two_point_marginal_ir() {
        use crate::schema::CallgrindAggregation;
        use crate::valgrind::ValgrindOutcome;

        let cg_n1 = CallgrindMetrics {
            ir: 500_000,
            runs: 1,
            aggregation: CallgrindAggregation::Single,
            raw_ir_samples: vec![500_000],
            build_profile: "bench".to_owned(),
            toggle_collect: vec!["*run_collie_worker*".to_owned()],
        };
        let single = TwoPointValgrind::from_single_point(ValgrindOutcome {
            callgrind: Some(cg_n1.clone()),
            dhat: None,
            status: ValgrindStatus::NativeLinux {
                version: "valgrind-3.23.0".to_owned(),
            },
        });
        assert_eq!(single.total_ir, Some(500_000));
        assert_eq!(
            single.marginal_ir, None,
            "single-point Collie runs must populate total_ir and leave marginal_ir None"
        );

        let cg_n2 = CallgrindMetrics {
            ir: 820_000,
            runs: 1,
            aggregation: CallgrindAggregation::Single,
            raw_ir_samples: vec![820_000],
            build_profile: "bench".to_owned(),
            toggle_collect: vec!["*run_foxhound_worker*".to_owned()],
        };
        let two_point = TwoPointValgrind::from_two_point(
            ValgrindOutcome {
                callgrind: Some(cg_n1),
                dhat: None,
                status: ValgrindStatus::NativeLinux {
                    version: "valgrind-3.23.0".to_owned(),
                },
            },
            Some(cg_n2),
        );
        assert_eq!(two_point.total_ir, Some(500_000));
        assert_eq!(two_point.marginal_ir, Some(320_000));

        let base = AblationMetrics {
            verified_results: 10,
            wall_ms: 10.0,
            cpu_s: 0.01,
            ram_gb_s: 0.001,
            memory_peak_bytes: 1_000_000,
            bytes_transferred: 0,
            total_ir: two_point.total_ir,
            marginal_ir: two_point.marginal_ir,
            allocs: None,
            fsyncs: 0,
            usd_per_1k_verified: 0.0,
            callgrind_n1: two_point.callgrind_n1,
            callgrind_n2: two_point.callgrind_n2,
            dhat: None,
            valgrind_status: two_point.valgrind_status,
            counted_work: Metric::Measured(BTreeMap::new()),
        };
        let encoded = serde_json::to_value(&base).expect("serialize AblationMetrics");
        assert_eq!(encoded["total_ir"], serde_json::json!(500_000));
        assert_eq!(encoded["marginal_ir"], serde_json::json!(320_000));

        let mut single_metrics = base.clone();
        single_metrics.total_ir = single.total_ir;
        single_metrics.marginal_ir = single.marginal_ir;
        let single_json = serde_json::to_value(&single_metrics).expect("serialize single-point");
        assert_eq!(single_json["total_ir"], serde_json::json!(500_000));
        assert!(
            single_json.get("marginal_ir").is_none(),
            "single-point JSON must not emit marginal_ir: {single_json}"
        );

        let mut feature = base.clone();
        feature.total_ir = Some(610_000);
        feature.marginal_ir = Some(390_000);
        let delta = MarginalDelta::between(&feature, &base);
        assert_eq!(delta.delta_total_ir, Some(110_000));
        assert_eq!(delta.delta_marginal_ir, Some(70_000));
    }

    #[test]
    fn collie_ablation_row0_disables_all_six_controls_and_delegates_guard_to_collie_scenario() {
        assert_eq!(CollieRow::single_toggles().len(), 6);
        assert_eq!(CollieRow::all().len(), 8);

        let row0 = CollieRow::Row0.resolved_settings();
        assert_eq!(
            row0["filter_lists"],
            serde_json::json!({ "ads": false, "trackers": false, "annoyances": false })
        );
        assert_eq!(row0["consent.handling"], serde_json::json!("off"));
        assert_eq!(row0["live_view.hiding"], serde_json::json!("off"));
        assert_eq!(
            row0["session.page_check"],
            serde_json::json!({ "off": true })
        );
        assert_eq!(
            row0["security.raw_cdp_egress_proxy"],
            serde_json::json!(false)
        );
        assert_eq!(row0["action.force"], serde_json::json!(true));

        for toggle in CollieRow::single_toggles() {
            let diffs = toggle.diff_from_row0();
            assert_eq!(
                diffs.len(),
                1,
                "Collie toggle `{}` must flip strictly ONE control relative to Row 0, got {diffs:?}",
                toggle.name()
            );
            assert_eq!(
                CollieRow::parse(toggle.name()).expect("parse with +"),
                toggle
            );
            assert_eq!(
                CollieRow::parse(toggle.name().trim_start_matches('+')).expect("parse without +"),
                toggle
            );
        }

        assert!(matches!(
            CollieRow::Guard.status(),
            AblationRowStatus::MeasuredSeparately { ref scenario, .. }
                if scenario == "compare --scenario collie"
        ));
        assert!(matches!(
            CollieRow::FilterLists.status(),
            AblationRowStatus::Active
        ));

        let row0_json = CollieRow::Row0.run_settings_json("127.0.0.1");
        assert_eq!(row0_json["action"]["force"], serde_json::json!(true));
        let guard_on_json = CollieRow::Guard.run_settings_json("127.0.0.1");
        assert_eq!(guard_on_json["action"]["force"], serde_json::json!(false));
        assert_eq!(row0_json["consent"]["handling"], serde_json::json!("off"));
        assert_eq!(row0_json["live_view"]["hiding"], serde_json::json!("off"));
        assert_eq!(
            row0_json["session"]["page_check"],
            serde_json::json!({ "off": true })
        );
        assert_eq!(
            row0_json["security"]["raw_cdp_egress_proxy"],
            serde_json::json!(false)
        );
        assert_eq!(
            row0_json["network"]["resolve"]["page-load.test"],
            serde_json::json!(["127.0.0.1"])
        );
        assert_eq!(
            row0_json["network"]["resolve"]["ib.adnxs.com"],
            serde_json::json!(["127.0.0.1"])
        );

        let page_check_on = CollieRow::PageCheck.run_settings_json("127.0.0.1");
        assert!(page_check_on.get("session").is_none());
    }

    #[expect(
        clippy::disallowed_types,
        reason = "synchronous unit test mock HostBackend records invocation count per ablation row"
    )]
    struct WarmupRecordingBackend {
        calls_per_row: std::sync::Mutex<BTreeMap<String, u32>>,
    }

    impl WarmupRecordingBackend {
        #[expect(
            clippy::disallowed_types,
            reason = "synchronous unit test mock HostBackend constructor"
        )]
        fn new() -> Self {
            Self {
                calls_per_row: std::sync::Mutex::new(BTreeMap::new()),
            }
        }
    }

    impl HostBackend for WarmupRecordingBackend {
        fn capabilities(&self) -> crate::types::HostCapabilities {
            use crate::types::{
                CoreIsolationMode, HostCapabilities, OptionalCapabilities, OptionalCapabilityState,
            };
            HostCapabilities {
                os: "linux".to_owned(),
                core_isolation: CoreIsolationMode::LinuxCgroupCpuset,
                can_evict_executable_page_cache: true,
                can_use_tc_netem: false,
                supports_uncached_data_reads: true,
                optional: OptionalCapabilities {
                    perf_event_paranoid: OptionalCapabilityState::Available {
                        detail: "1".to_owned(),
                    },
                    cgroup_v2: OptionalCapabilityState::Available {
                        detail: "delegated".to_owned(),
                    },
                    tc_netem: OptionalCapabilityState::Unavailable {
                        reason: "test".to_owned(),
                    },
                    valgrind: OptionalCapabilityState::Unavailable {
                        reason: "test".to_owned(),
                    },
                    samply: OptionalCapabilityState::Unavailable {
                        reason: "test".to_owned(),
                    },
                },
            }
        }

        fn probe(&self) -> Result<crate::types::HostProbe, crate::types::HostError> {
            use crate::types::{HostProbe, ThermalState, TransparentHugePagesState};
            Ok(HostProbe {
                cpu_idle_percent: Some(98.0),
                cpu_psi_some_avg10: Some(0.0),
                memory_psi_some_avg10: Some(0.0),
                memory_available_percent: Some(85.0),
                memory_pressure_critical: false,
                io_psi_some_avg10: Some(0.0),
                disk_busy_percent: Some(0.1),
                thermal_state: ThermalState::Nominal,
                reserved_cores_idle_percent: Some(98.0),
                thp_state: TransparentHugePagesState::Madvise,
                active_conflicting_processes: Vec::new(),
            })
        }

        fn build_identity(
            &self,
            ctx: &crate::backend::IdentityContext,
        ) -> Result<HostIdentity, crate::types::HostError> {
            use crate::identity::HostSystemMetadata;
            use crate::types::TransparentHugePagesState;
            Ok(HostIdentity::from_parts(
                HostSystemMetadata {
                    hardware: "Test Node".to_owned(),
                    os: "Linux".to_owned(),
                    kernel: "7.0.0".to_owned(),
                    arch: "x86_64".to_owned(),
                    cpu_model: "AMD EPYC".to_owned(),
                    cpu_stepping: Some("1".to_owned()),
                    cpu_microcode: Some("0x1".to_owned()),
                    logical_cpus: 8,
                    physical_memory_bytes: Some(16 * 1024 * 1024 * 1024),
                    smt_enabled: Some(false),
                    numa_nodes: Some(1),
                    cpu_governor: Some("performance".to_owned()),
                    turbo_enabled: Some(false),
                    hostname: Some("test-node".to_owned()),
                    captured_at: None,
                    transient_notes: BTreeMap::new(),
                },
                self.capabilities(),
                TransparentHugePagesState::Madvise,
                ctx.to_build_params(),
            ))
        }

        fn prepare_page_cache(
            &self,
            _executable: &Path,
            _mode: PageCacheMode,
        ) -> Result<(), crate::types::HostError> {
            Ok(())
        }

        #[expect(
            clippy::disallowed_methods,
            reason = "synchronous unit test mock writes synthetic worker JSON to temp dir"
        )]
        fn run_workload(
            &self,
            spec: &CommandSpec,
        ) -> Result<crate::types::WorkloadRun, crate::types::HostError> {
            use crate::types::{CpuUsage, MemorySample, WorkloadRun};
            let row_name = spec
                .args
                .windows(2)
                .find_map(|w| (w[0] == "--row").then(|| w[1].clone()))
                .unwrap_or_else(|| "unknown".to_owned());
            let out_path = spec
                .args
                .windows(2)
                .find_map(|w| (w[0] == "--out").then(|| PathBuf::from(&w[1])))
                .expect("worker --out arg");
            let call_idx = {
                let mut guard = self.calls_per_row.lock().expect("lock");
                let entry = guard.entry(row_name.clone()).or_insert(0);
                *entry += 1;
                *entry
            };
            let is_cold_start = call_idx <= 2;
            let wall_s = if is_cold_start { 5.0 } else { 0.05 };
            let peak_bytes = if is_cold_start {
                500_000_000
            } else {
                10_000_000
            };
            let payload = AblationWorkerOutput {
                row_name,
                pages_requested: 10,
                verified_results: 10,
                wall_ms: wall_s * 1_000.0,
                cpu_user_s: wall_s * 0.5,
                cpu_sys_s: 0.0,
                ram_gb_s: 0.001,
                memory_peak_bytes: peak_bytes,
                bytes_transferred: 1024,
                counted_work: Metric::Measured(BTreeMap::new()),
                counting_vfs: CountingVfsMetrics::default(),
            };
            std::fs::write(
                &out_path,
                serde_json::to_vec(&payload).expect("serialize worker output"),
            )
            .expect("write worker output");
            Ok(WorkloadRun {
                launch_unix_micros: None,
                termination: RunTermination::Exited { code: Some(0) },
                usage: ProcessTreeUsage {
                    cpu: Metric::Measured(CpuUsage {
                        user_seconds: wall_s * 0.5,
                        system_seconds: 0.0,
                    }),
                    peak_memory_bytes: Metric::Measured(peak_bytes),
                    ram_gb_seconds: Metric::Measured(0.001),
                    memory_samples: 1,
                    memory_sample: MemorySample::not_applicable(),
                    processes_observed: 1,
                    wall_seconds: wall_s,
                },
                surviving_children: 0,
            })
        }
    }

    #[test]
    fn ablation_warm_executes_and_discards_pre_block_0_warmup_iterations() {
        let dir = TempDir::new().expect("tempdir");
        let backend = WarmupRecordingBackend::new();
        let req = AblationRequest {
            product: AblationProduct::Foxhound,
            feature: Some("+robots_txt".to_owned()),
            mode: MeasurementMode::Wall,
            dry_run: false,
            allow_dev_slot: true,
            allow_invalidated_artifact: true,
            page_cache: PageCacheMode::Warm,
            warmup_iterations: 2,
            pages: 10,
            lock_path: Some(dir.path().join("ablation-warmup.lock")),
            proving_ground_addr: Some("127.0.0.1:9".parse().expect("addr")),
            ..AblationRequest::default()
        };

        let report = run_ablation_with_backend(&req, &backend).expect("warm ablation succeeds");
        assert_eq!(report.warmup_iterations_configured, 2);
        assert_eq!(
            report.warmup_iterations_discarded, 4,
            "2 rows x 2 warmups = 4 discarded"
        );
        assert_eq!(report.rows.len(), 2);
        for row in &report.rows {
            let m = row.metrics.as_ref().expect("row measured");
            assert!(
                (m.wall_ms - 50.0).abs() < 1e-6,
                "cold-start 5000ms warmup must not contaminate measured row `{}`: got {}ms",
                row.plan.name,
                m.wall_ms
            );
            assert_eq!(m.memory_peak_bytes, 10_000_000);
        }
        {
            let calls = backend.calls_per_row.lock().expect("lock");
            assert_eq!(calls.get("core"), Some(&3));
            assert_eq!(calls.get("+robots_txt"), Some(&3));
        }

        // Cold page-cache mode must skip warmup discard completely.
        let cold_backend = WarmupRecordingBackend::new();
        let mut cold_req = req;
        cold_req.page_cache = PageCacheMode::Cold;
        cold_req.lock_path = Some(dir.path().join("ablation-cold-warmup.lock"));
        let cold_report =
            run_ablation_with_backend(&cold_req, &cold_backend).expect("cold ablation succeeds");
        assert_eq!(cold_report.warmup_iterations_configured, 2);
        assert_eq!(cold_report.warmup_iterations_discarded, 0);
        let cold_calls = cold_backend.calls_per_row.lock().expect("lock");
        assert_eq!(cold_calls.get("core"), Some(&1));
        assert_eq!(cold_calls.get("+robots_txt"), Some(&1));
    }
}
