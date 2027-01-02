//! Cross-platform benchmarking harness and fail-closed host metrology core for
//! Collie and Foxhound (ADRs 0025, 0071, 0087; specs #4140, #4142).
//!
//! This crate carries zero POSIX or shell assumptions in its core domain model:
//! every OS-specific isolation, accounting, and probing primitive sits behind
//! [`backend::HostBackend`] with explicit capability disclosure and fail-closed
//! error semantics.

pub mod ablation;
pub mod adapter;
pub mod antibot_w8;
pub mod backend;
pub mod baseline;
pub mod bricks;
pub mod calibrate;
pub mod calibration;
pub mod chrome;
pub mod collie_actions;
pub mod compare;
pub mod competitor;
pub mod container_pod;
pub mod extraction;
pub mod first_party;
pub mod gate;
pub mod headroom;
pub mod identity;
pub mod lock;
pub mod network;
pub mod open_loop;
pub mod pgo;
pub mod platform;
pub mod profiler;
pub mod proving_ground;
mod publication_inputs;
pub mod publish;
pub mod release_gate;
pub mod runner;
pub mod schema;
pub mod session;
pub mod stats;
pub mod telemetry;
pub mod trial_schema;
pub mod types;
pub mod valgrind;
pub mod validate;
pub mod views;
pub mod witness;
pub mod worker_freshness;
pub mod workloads;

pub use ablation::{
    ABLATION_REPORT_SCHEMA_VERSION, AblationDryRunRow, AblationMetrics, AblationProduct,
    AblationReport, AblationRequest, AblationRowKind, AblationRowResult, AblationRowStatus,
    AblationWorkerOutput, CostModel, InteractionOverhead, MarginalDelta, SettingDiff, run_ablation,
    run_ablation_with_backend, run_ablation_worker,
};
pub use backend::{HostBackend, IdentityContext};
pub use bricks::{BrickRunOptions, BrickSpec, all_bricks, resolve_target};
pub use extraction::{
    ARTICLE_HOST, CORPUS_HOST, DEFAULT_CORPUS_SEED, DEFAULT_PAGES_PER_TEMPLATE,
    DatasetExclusionNote, DatasetLicenseManifest, EXTRACTION_REPORT_SCHEMA_VERSION,
    ExtractionCorpusPage, ExtractionReport, ExtractionRequest, ExtractorEvaluation, ExtractorKind,
    LicenseExclusionReason, MIN_ARTICLE_EXTRACTION_F1, MIN_ARTICLE_EXTRACTION_RECALL,
    MIN_ARTICLE_PARAGRAPH_COVERAGE, MIN_PARAGRAPH_TOKEN_RECALL, MultiParagraphOracleReport,
    MultiParagraphPageVerdict, PROVING_GROUND_ARTICLES_DATASET_ID,
    PROVING_GROUND_CORPUS_DATASET_ID, PageQualityScore, SpdxGateDecision, TemplateScore,
    WCXB_DATASET_ID, WEBMAINBENCH_DATASET_ID, WcxbCandidate, approved_osi_dataset_licenses,
    compute_pareto_frontier, compute_rouge_lsum, evaluate_corpus, gate_optional_wcxb_ingestion,
    load_dataset_license_manifest, load_local_corpus, load_proving_ground_article_corpus,
    load_proving_ground_corpus, load_webmainbench_corpus, naive_main_selector_text,
    proving_ground_dataset_manifest, run_extraction, run_extraction_with_backend,
    score_article_page, score_page, score_webmainbench_page, split_markdown_paragraphs, tokenize,
    verify_dataset_license_manifest, verify_multi_paragraph_dataset,
    verify_spdx_expression_osi_commercial,
};
pub use gate::{
    DerivedViewEnvelope, GateDecision, GateRequest, QuietThresholds, evaluate_block_start,
    evaluate_block_start_with_topology, evaluate_mid_block_breach, evaluate_probe,
    plan_disjoint_cores, plan_three_way_cores, validate_capabilities,
};
pub use headroom::{
    DEFAULT_HEADROOM_CONCURRENCY, DEFAULT_HEADROOM_DURATION_SECS, DEFAULT_HEADROOM_HOST,
    DEFAULT_HEADROOM_PATH, DEFAULT_HEADROOM_SEED, DEFAULT_MAX_PG_CPU_PERCENT,
    DEFAULT_MIN_HEADROOM_RATIO, DEFAULT_MIN_SUCCESS_RATE, HEADROOM_RATE_CAP_MARGIN_PERCENT,
    HEADROOM_REPORT_SCHEMA_VERSION, HeadroomBreach, HeadroomMeasurements, HeadroomReport,
    HeadroomRequest, HeadroomTelemetrySource, HeadroomThresholds, HeadroomVerdict,
    NativeHeadroomTelemetry, OhaSummary, build_oha_command_args, certify_headroom,
    certify_headroom_with_backend, certify_headroom_with_backend_and_telemetry,
    compute_oha_rate_cap_qps, evaluate_headroom, parse_oha_json, resolve_oha_binary,
};
pub use identity::{
    BuildMetadata, HostIdentity, HostIdentityBuildParams, HostIdentityHard, HostIdentitySoft,
    HostSystemMetadata,
};
pub use lock::{HostLockGuard, HostLockManager};
pub use network::{
    ActiveNetworkLink, ETHERNET_MTU, NetAdminPrivilege, NetCommand, NetworkShapingCapabilities,
    ResolvedNetworkPlan, SharedFixtureDnsResolver, VethIfbPlan, VethIfbShaper, VethIfbTopology,
    WanProfileSpec, validate_wan_shaping_capability, validate_wan_shaping_for_host_capabilities,
};
pub use open_loop::{
    ArrivalSample, ArrivalSchedule, OPEN_LOOP_REPORT_SCHEMA_VERSION, OpenLoopReport,
    OpenLoopRequest, OpenLoopTarget, OpenLoopTrialRecord, SimulatedTrial, TargetOpenLoopReport,
    generate_arrival_offsets_ns, run_open_loop, run_open_loop_with_backend, simulate_open_loop,
};
#[cfg(target_os = "linux")]
pub use platform::linux::LinuxHostBackend;
#[cfg(target_os = "macos")]
pub use platform::macos::MacOsHostBackend;
#[cfg(target_os = "windows")]
pub use platform::windows::WindowsHostBackend;
pub use runner::{MicroRunRequest, run_micro, run_micro_with_backend};
pub use schema::{
    BenchmarkLayer, BrickTrialRecord, CallgrindAggregation, CallgrindMetrics, CountedMetrics,
    CountingVfsMetrics, DhatMetrics, MeasurementMode, MicroError, ProfileArtifact, ProfileStatus,
    TRIAL_SCHEMA_VERSION, TokioRuntimeMetrics, TrialArtifact, TrialMode, ValgrindStatus,
    WallMetrics, WorkerOutput, WorkloadDescriptor,
};
pub use types::{
    CommandSpec, CoreAssignment, CoreIsolationMode, CpuTopology, CpuUsage, ExecutionClass,
    HostCapabilities, HostError, HostFailureStatus, HostProbe, ListenOverflowCounters,
    MemorySample, Metric, MissingReason, NetworkLatencyProfile, NetworkShaperMode,
    OptimizationFlag, OptionalCapabilities, OptionalCapabilityState, PageCacheMode, PgoDisclosure,
    PhysicalCore, ProcessTreeUsage, RunTermination, ThermalState, TransparentHugePagesState,
    WorkloadKind, WorkloadRun,
};
pub use worker_freshness::{
    COUNTED_WORKER_PROFILE, CountedWorkerFreshnessInputs, CountedWorkerFreshnessStamp,
    WORKER_FRESHNESS_SCHEMA_VERSION, WorkerFreshnessStatus, WorkerRebuildPolicy, WorkerStaleReason,
};
