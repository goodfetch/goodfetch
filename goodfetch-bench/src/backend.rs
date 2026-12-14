//! Cross-platform `HostBackend` trait seam implemented natively on Linux,
//! macOS, and Windows (spec #4140).

use std::collections::BTreeMap;
use std::path::Path;

use crate::chrome::CanonicalChrome;
use crate::identity::{HostIdentity, HostIdentityBuildParams};
use crate::types::{
    CommandSpec, CoreAssignment, ExecutionClass, HostCapabilities, HostError, HostProbe,
    NetworkShaperMode, OptimizationFlag, PageCacheMode, PgoDisclosure, WorkloadRun,
};

/// Build and run metadata supplied by the caller when assembling a
/// [`HostIdentity`] card from host probes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityContext {
    /// Global allocator summary.
    pub allocator: String,
    /// Cargo build profile name.
    pub build_profile: String,
    /// PGO disclosure.
    pub pgo: PgoDisclosure,
    /// Linker symbol-ordering status.
    pub symbol_ordering: OptimizationFlag,
    /// Pinned versions of Goodfetch, runtimes, and competitors.
    pub pinned_versions: BTreeMap<String, String>,
    /// Execution class for the run.
    pub execution_class: ExecutionClass,
    /// Optional disjoint core assignment applied.
    pub core_assignment: Option<CoreAssignment>,
    /// Page-cache mode requested for the run.
    pub page_cache_mode: PageCacheMode,
    /// Network shaper mode requested for the run.
    pub network_shaper_mode: NetworkShaperMode,
    /// Exact reproduction command line.
    pub reproduction_command: String,
}

impl IdentityContext {
    /// Converts this context into [`HostIdentityBuildParams`] for shared
    /// identity card assembly.
    #[must_use]
    pub fn to_build_params(&self) -> HostIdentityBuildParams {
        HostIdentityBuildParams {
            allocator: self.allocator.clone(),
            build_profile: self.build_profile.clone(),
            pgo: self.pgo.clone(),
            symbol_ordering: self.symbol_ordering,
            pinned_versions: self.pinned_versions.clone(),
            execution_class: self.execution_class,
            core_assignment: self.core_assignment.clone(),
            page_cache_mode: self.page_cache_mode,
            network_shaper_mode: self.network_shaper_mode,
            reproduction_command: self.reproduction_command.clone(),
        }
    }
}

/// Native per-OS host metrology, isolation, and process-tree execution seam.
///
/// Linux, macOS, and Windows each implement this trait using OS-native
/// mechanisms with zero shell or POSIX assumptions in the shared contract.
pub trait HostBackend: Send + Sync {
    /// Declares the exact isolation, page-cache, network-shaper, and optional
    /// capabilities supported on this host.
    fn capabilities(&self) -> HostCapabilities;

    /// Captures a point-in-time [`HostProbe`] snapshot of CPU, memory, disk I/O,
    /// thermal state, and THP state.
    ///
    /// # Errors
    ///
    /// Returns [`HostError`] if critical host telemetry cannot be read.
    fn probe(&self) -> Result<HostProbe, HostError>;

    /// Captures a [`HostProbe`] snapshot measuring CPU idle specifically across
    /// `reserved_cores` (when non-empty and supported by the OS) alongside
    /// host memory, disk I/O, and thermal telemetry.
    ///
    /// # Errors
    ///
    /// Returns [`HostError`] if critical host telemetry cannot be read.
    fn probe_reserved_cores(&self, _reserved_cores: &[u32]) -> Result<HostProbe, HostError> {
        self.probe()
    }

    /// Captures a mid-block or post-block [`HostProbe`] snapshot where
    /// OS-supported cgroup-scoped telemetry (Linux CPU and I/O PSI) measures
    /// external host cgroups outside the harness's own `goodfetch-{bench,warm}-*`
    /// SUT scopes so SUT-induced pressure passes while external host contention
    /// remains strictly enforced (#4743).
    ///
    /// Defaults to [`HostBackend::probe`] when `reserved_cores` is empty and
    /// [`HostBackend::probe_reserved_cores`] otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`HostError`] if critical host telemetry cannot be read.
    fn probe_mid_block(&self, reserved_cores: &[u32]) -> Result<HostProbe, HostError> {
        if reserved_cores.is_empty() {
            self.probe()
        } else {
            self.probe_reserved_cores(reserved_cores)
        }
    }

    /// Opportunistically advances the sliding mid-block external PSI baseline
    /// during long blocks (e.g. between trials or during long warm trials)
    /// without re-anchoring block start or blocking on a full `/proc/stat`
    /// sample, latching any observed external PSI peak for the block (#4743).
    ///
    /// Default implementation is a no-op on OSes without cgroup v2 PSI tracking.
    fn refresh_mid_block_baseline(&self) {}

    /// Records final cumulative PSI `some total=<usec>` counters for a
    /// completed or force-killed own SUT cgroup (such as a warm adapter scope
    /// or own rootless container) before reaping so shared-ancestor `total_usec`
    /// deltas stay accurate without false-triggering (#4743).
    ///
    /// Default implementation is a no-op on OSes without cgroup v2 PSI tracking.
    fn record_completed_sut_cgroup(
        &self,
        _cgroup_dir: &Path,
        _cpu_total_usec: u64,
        _io_total_usec: u64,
    ) {
    }

    /// Builds a complete [`HostIdentity`] card from live OS metadata,
    /// capabilities, host probe, and caller run context.
    ///
    /// # Errors
    ///
    /// Returns [`HostError`] if probing fails.
    fn build_identity(&self, ctx: &IdentityContext) -> Result<HostIdentity, HostError>;

    /// Conditions the OS page cache for `executable` according to `mode`,
    /// failing closed with [`HostError::UnsupportedOnOs`] if [`PageCacheMode::Cold`]
    /// is demanded on an OS that cannot evict executable pages without elevation.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::UnsupportedOnOs`] or [`HostError::Io`].
    fn prepare_page_cache(&self, executable: &Path, mode: PageCacheMode) -> Result<(), HostError>;

    /// Executes `spec` inside an OS-isolated process-tree container, samples
    /// whole-tree memory periodically for `RAM·GB·s`, collects external whole-tree
    /// `CPU·s` and peak memory, and guarantees atomic whole-tree teardown on exit,
    /// timeout, cancellation, or drop.
    ///
    /// # Errors
    ///
    /// Returns [`HostError`] on launch, isolation, or accounting failure.
    fn run_workload(&self, spec: &CommandSpec) -> Result<WorkloadRun, HostError>;

    /// Resolves the canonical Chromium/Chrome for Testing executable for
    /// browser-backed workloads on this host.
    ///
    /// Production OS backends inherit this default implementation, which
    /// delegates to [`crate::chrome::resolve_canonical_chrome`].
    ///
    /// # Errors
    ///
    /// Returns a diagnostic message if no canonical Chromium binary is
    /// available, fails `--version`, or mismatches the expected version pin.
    fn resolve_canonical_chrome(&self) -> Result<CanonicalChrome, String> {
        crate::chrome::resolve_canonical_chrome(None, None)
    }
}
