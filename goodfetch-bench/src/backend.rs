//! Cross-platform `HostBackend` trait seam implemented natively on Linux,
//! macOS, and Windows (spec #4140).

use std::collections::BTreeMap;
use std::path::Path;

use crate::types::{
    CommandSpec, CoreAssignment, ExecutionClass, HostCapabilities, HostError, HostProbe,
    NetworkShaperMode, OptimizationFlag, PageCacheMode, PgoDisclosure, WorkloadRun,
};

/// Build and run metadata supplied by the caller when assembling a
/// [`crate::HostIdentity`] card from host probes.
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
}
