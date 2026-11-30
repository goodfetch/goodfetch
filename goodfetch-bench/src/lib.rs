//! Cross-platform benchmarking harness and fail-closed host metrology core for
//! Collie and Foxhound (ADRs 0025, 0071, 0087; spec #4140).
//!
//! This crate carries zero POSIX or shell assumptions in its core domain model:
//! every OS-specific isolation, accounting, and probing primitive sits behind
//! [`backend::HostBackend`] with explicit capability disclosure and fail-closed
//! error semantics.

pub mod backend;
pub mod gate;
pub mod identity;
pub mod lock;
pub mod platform;
pub mod types;

pub use backend::{HostBackend, IdentityContext};
pub use gate::{
    DerivedViewEnvelope, GateDecision, GateRequest, QuietThresholds, evaluate_block_start,
    evaluate_mid_block_breach, evaluate_probe, plan_disjoint_cores, validate_capabilities,
};
pub use identity::{HostIdentity, HostIdentityBuildParams, HostSystemMetadata};
pub use lock::{HostLockGuard, HostLockManager};
#[cfg(target_os = "linux")]
pub use platform::linux::LinuxHostBackend;
#[cfg(target_os = "macos")]
pub use platform::macos::MacOsHostBackend;
#[cfg(target_os = "windows")]
pub use platform::windows::WindowsHostBackend;
pub use types::{
    CommandSpec, CoreAssignment, CoreIsolationMode, CpuUsage, ExecutionClass, HostCapabilities,
    HostError, HostFailureStatus, HostProbe, MemoryBreakdown, NetworkShaperMode, OptimizationFlag,
    OptionalCapabilities, OptionalCapabilityState, PageCacheMode, PgoDisclosure, ProcessTreeUsage,
    RunTermination, ThermalState, TransparentHugePagesState, WorkloadKind, WorkloadRun,
};
