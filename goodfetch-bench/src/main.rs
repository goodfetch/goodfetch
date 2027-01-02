//! Unified cross-platform `goodfetch-bench` CLI binary (ADRs 0025, 0071, 0087;
//! spec #4142, #4143, #4144).
//!
//! Size: one concern — clap argument definitions and thin CLI entry-point
//! dispatch across Layer 1, Layer 2, and Layer 3 benchmark subcommands.
#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "goodfetch-bench is a standalone CLI tool whose stdout prints benchmark summaries/JSON and stderr prints diagnostics (STYLE.md)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench CLI is the binary entry point reading environment variables and writing worker files synchronously (STYLE.md)"
)]

use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};
use goodfetch_bench::ablation::foxhound::run_foxhound_attached_engine;
use goodfetch_bench::ablation::{
    AblationProduct, AblationRequest, DEFAULT_ABLATION_WARMUP_ITERATIONS, run_ablation,
    run_ablation_worker,
};
use goodfetch_bench::baseline::{Baseline0Request, run_baseline_0};
use goodfetch_bench::bricks::all_bricks;
use goodfetch_bench::calibrate::{
    CalibrateAaRequest, DEFAULT_AA_BLOCKS, DEFAULT_AA_PROBE_BRICK, DEFAULT_DEV_QUIET_CORES,
    run_calibrate_aa,
};
use goodfetch_bench::calibration::load_builtin_calibration;
use goodfetch_bench::chrome::discover_browsers_path;
use goodfetch_bench::compare::{
    CampaignTier, CompareRequest, DEFAULT_COMPARE_REPORT, DEFAULT_COMPARE_SEED,
    DEFAULT_COMPARE_WARMUP_ITERATIONS, run_competitive_campaign,
};
use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
use goodfetch_bench::extraction::{
    DEFAULT_CORPUS_SEED, DEFAULT_PAGES_PER_TEMPLATE, ExtractionRequest, run_extraction,
};
use goodfetch_bench::first_party::{run_collie_competitor_cli, run_foxhound_competitor_cli};
use goodfetch_bench::headroom::{
    DEFAULT_HEADROOM_CONCURRENCY, DEFAULT_HEADROOM_DURATION_SECS, DEFAULT_HEADROOM_HOST,
    DEFAULT_HEADROOM_PATH, DEFAULT_HEADROOM_SEED, DEFAULT_MAX_PG_CPU_PERCENT,
    DEFAULT_MIN_HEADROOM_RATIO, DEFAULT_MIN_SUCCESS_RATE, HeadroomRequest, HeadroomThresholds,
    certify_headroom,
};
use goodfetch_bench::open_loop::{ArrivalSchedule, OpenLoopRequest, OpenLoopTarget, run_open_loop};
use goodfetch_bench::publish::{IsoDate, PublishRequest, publish_run};
use goodfetch_bench::release_gate::{ReleaseGateMode, evaluate_release_gate_path};
use goodfetch_bench::runner::{
    MicroRunRequest, WorkerRebuildPolicy, execute_worker_to_file, run_micro,
};
use goodfetch_bench::schema::{MeasurementMode, TrialMode};
use goodfetch_bench::trial_schema::RedoInvalidationReason;
use goodfetch_bench::types::{ExecutionClass, NetworkLatencyProfile, PageCacheMode};
use goodfetch_bench::valgrind::ValgrindPolicy;
use goodfetch_bench::validate::{ValidateRequest, validate_competitor};
use goodfetch_engine::heap::Counting;

/// Uses Goodfetch's shipped `MiMalloc` allocator wrapped in `Counting` so
/// wall-time benchmark workers allocate through the production allocator while
/// preserving exact `goodfetch_engine::heap::live()` tracking. Valgrind DHAT
/// heap runs invoke the dedicated `System`-allocated `goodfetch-bench-dhat-worker`
/// binary (#4717).
#[global_allocator]
static ALLOCATOR: Counting<mimalloc::MiMalloc> = Counting::new(mimalloc::MiMalloc);

const WORKER_ALLOCATOR: &str = "mimalloc";

#[derive(Parser)]
#[command(
    name = "goodfetch-bench",
    about = "Unified cross-platform benchmarking harness for Foxhound and Collie"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run one Layer 1 atomic microbenchmark family or `<family>/<case>`.
    Micro(MicroArgs),
    /// Score HTML extraction quality (F1, ROUGE-LSum) and cost Pareto frontier (Layer 2).
    Extraction(ExtractionArgs),
    /// Run coordinated-omission-free open-loop latency benchmarks with merged `HdrHistograms` (Layer 2).
    #[command(name = "open-loop")]
    OpenLoop(OpenLoopArgs),
    /// Run Layer 2 feature-by-feature ablation over Foxhound or Collie minimal cores.
    Ablation(AblationArgs),
    /// Validate a competitor manifest, build, smoke execution, oracle, and zero orphan processes (Layer 3).
    Validate(ValidateArgs),
    /// Evaluate the fail-closed ADR 0025 release-gate over a campaign JSON bundle or directory (Layer 3).
    #[command(name = "release-gate")]
    ReleaseGate(ReleaseGateArgs),
    /// Run a Layer 3 orthogonal 2-axis competitive campaign (`Base | Peak` x `Default | Matched`).
    Compare(CompareArgs),
    /// Certify >= 3x Proving ground load headroom with native Rust `oha`, low server CPU (< 50%), and zero listen overflows (`#4690`).
    #[command(name = "certify-headroom")]
    CertifyHeadroom(CertifyHeadroomArgs),
    /// Run CCX53 platform pre-check and empirical A/A variance calibration (`#4178`).
    #[command(name = "calibrate-aa")]
    CalibrateAa(CalibrateAaArgs),
    /// Run full Layers 1-3 Baseline 0 campaign, self-checks, release-gate, private archival, E-Divisive checkpoint, and Innovation Brief (`#4179`, `#4180`).
    #[command(name = "baseline-0")]
    Baseline0(Baseline0Args),
    /// Publish a validated benchmark/comparison run folder into `bench/results/` and `docs/root/benchmarks.md`.
    Publish(PublishArgs),
    /// Internal first-party Foxhound competitive adapter speaking symmetric `cold`/`warm` NDJSON.
    #[command(name = "__competitor-foxhound", hide = true)]
    CompetitorFoxhound(FirstPartyAdapterArgs),
    /// Internal first-party Collie competitive adapter speaking symmetric `cold`/`warm` NDJSON.
    #[command(name = "__competitor-collie", hide = true)]
    CompetitorCollie(FirstPartyAdapterArgs),
    /// Internal isolated worker process spawned by `HostBackend` / Valgrind / `samply`.
    #[command(name = "__worker", hide = true)]
    Worker(WorkerArgs),
    /// Internal isolated Layer 2 ablation worker subprocess.
    #[command(name = "__ablation-worker", hide = true)]
    AblationWorker(AblationWorkerArgs),
    /// Internal Attached engine JSON-RPC process for `+attached_ipc` ablation.
    #[command(name = "__ablation-attached-engine", hide = true)]
    AblationAttachedEngine(AblationAttachedEngineArgs),
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliPageCache {
    Cold,
    Warm,
    Unchanged,
}

impl From<CliPageCache> for PageCacheMode {
    fn from(value: CliPageCache) -> Self {
        match value {
            CliPageCache::Cold => Self::Cold,
            CliPageCache::Warm => Self::Warm,
            CliPageCache::Unchanged => Self::Unchanged,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliWorkerMode {
    Counted,
    Wall,
}

impl From<CliWorkerMode> for TrialMode {
    fn from(value: CliWorkerMode) -> Self {
        match value {
            CliWorkerMode::Counted => Self::Counted,
            CliWorkerMode::Wall => Self::Wall,
        }
    }
}

#[derive(Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "clap CLI flag struct exposes independent boolean CLI switches"
)]
struct MicroArgs {
    /// Target brick family or `<family>/<case>` (omit with `--list`).
    target: Option<String>,
    /// List all available Layer 1 brick families and cases.
    #[arg(long)]
    list: bool,
    /// Measurement mode (`counted`, `wall`, or `both`).
    #[arg(long, value_enum, default_value_t = MeasurementMode::Counted)]
    mode: MeasurementMode,
    /// Opt into `dev-isolated` execution class (`publishable = false`).
    #[arg(long)]
    allow_dev_slot: bool,
    /// Allow `dev-isolated` wall runs to emit an `invalidated_host` artifact
    /// instead of failing closed when quiet-host gates breach.
    #[arg(long)]
    allow_invalidated_artifact: bool,
    /// OS page-cache conditioning mode (`cold`, `warm`, or `unchanged`).
    #[arg(long, value_enum, default_value_t = CliPageCache::Unchanged)]
    page_cache: CliPageCache,
    /// Fail closed with `unsupported_on_os("valgrind")` if Valgrind is unavailable.
    #[arg(long)]
    require_valgrind: bool,
    /// Skip Valgrind Callgrind/DHAT (run native `CountedWork` + `CountingVfs` only).
    #[arg(long)]
    skip_valgrind: bool,
    /// Capture an on-demand Flame Graph (`samply` or platform profiler) in `wall` mode.
    #[arg(long)]
    profile: bool,
    /// Write the structured trial JSON artifact to this path.
    #[arg(long)]
    json: Option<PathBuf>,
    /// Optional scale parameter override (for example `10000000` for Frontier 10M).
    #[arg(long)]
    scale: Option<u64>,
    /// Explicit comma-separated quiet-share core indices for `dev-isolated` wall runs.
    #[arg(long, value_delimiter = ',')]
    quiet_cores: Vec<u32>,
    /// Override exclusive host lock file path (for isolated test invocations).
    #[arg(long, hide = true)]
    lock_path: Option<PathBuf>,
    /// Override worker executable path for `counted` mode.
    #[arg(long, hide = true)]
    counted_worker_bin: Option<PathBuf>,
    /// Override dedicated `System`-allocated worker executable path for Valgrind DHAT runs.
    #[arg(long, hide = true)]
    dhat_worker_bin: Option<PathBuf>,
    /// Fail closed instead of automatically rebuilding a missing or stale
    /// isolated `[profile.bench]` counted worker binary.
    #[arg(long)]
    no_worker_rebuild: bool,
    /// Override worker executable path for `wall` mode.
    #[arg(long, hide = true)]
    wall_worker_bin: Option<PathBuf>,
    /// Override `valgrind` executable path.
    #[arg(long, hide = true)]
    valgrind_bin: Option<PathBuf>,
    /// Linux container image for transparent off-Linux Valgrind routing.
    #[arg(long)]
    valgrind_container_image: Option<String>,
    /// Explicit Cargo build profile label recorded in `HostIdentity`.
    #[arg(long)]
    build_profile: Option<String>,
}

#[derive(Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "clap CLI flag struct exposes independent boolean CLI switches"
)]
struct ExtractionArgs {
    /// Deterministic Proving ground seed (ignored when `--local-corpus` is set).
    #[arg(long, default_value_t = DEFAULT_CORPUS_SEED)]
    seed: u64,
    /// Number of pages per template fetched from `corpus.localhost` (`1..=1000`).
    #[arg(long, default_value_t = DEFAULT_PAGES_PER_TEMPLATE)]
    pages: u64,
    /// Optional path to an out-of-Git local open-license corpus directory.
    #[arg(long)]
    local_corpus: Option<PathBuf>,
    /// Optional path to a `WebMainBench` (`Apache-2.0`) dataset directory or `.jsonl` file (`#4673`).
    #[arg(long)]
    webmainbench: Option<PathBuf>,
    /// Optional path to a `WCXB` license manifest or directory checked by the fail-closed SPDX gate prior to download/vendoring (`#4673`).
    #[arg(long)]
    wcxb_manifest: Option<PathBuf>,
    /// Exclude Proving ground `article.localhost` `answer.paragraphs` pages from the extraction run.
    #[arg(long)]
    no_article_paragraphs: bool,
    /// Optional explicit path to `goodfetch-proving-ground` binary.
    #[arg(long)]
    proving_ground_bin: Option<PathBuf>,
    /// Optional address of an already running `goodfetch-proving-ground` server.
    #[arg(long)]
    proving_ground_addr: Option<SocketAddr>,
    /// Include the naive `<main>` text selector baseline in the report.
    #[arg(long)]
    include_naive_baseline: bool,
    /// Opt into `dev-isolated` execution class (`publishable = false`).
    #[arg(long)]
    allow_dev_slot: bool,
    /// Allow `dev-isolated` runs to emit an `invalidated_host` artifact on quiet-host breach.
    #[arg(long)]
    allow_invalidated_artifact: bool,
    /// Explicit comma-separated quiet-share cores for `dev-isolated` runs.
    #[arg(long, value_delimiter = ',')]
    quiet_cores: Vec<u32>,
    /// Override exclusive host lock file path.
    #[arg(long, hide = true)]
    lock_path: Option<PathBuf>,
    /// Write the structured JSON report to this path.
    #[arg(long)]
    json: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliScheduleKind {
    ConstantRate,
    Poisson,
}

#[derive(Args)]
struct OpenLoopArgs {
    /// Target service (`daemon-rpc`, `goodfetch-mcp`, `live-view`, `collie-pool`, `politeness-jitter`); omit to run all 5.
    #[arg(long, value_enum)]
    target: Option<OpenLoopTarget>,
    /// Arrival schedule distribution (`constant-rate` or `poisson`).
    #[arg(long, value_enum, default_value_t = CliScheduleKind::ConstantRate)]
    schedule: CliScheduleKind,
    /// Target arrival rate in requests per second.
    #[arg(long, default_value_t = 100.0)]
    rate: f64,
    /// Number of scheduled arrivals per trial (defaults to 300 to satisfy NIST p99=299 floor).
    #[arg(long, default_value_t = 300)]
    requests: u64,
    /// Number of independent trials merged via `HdrHistogram::merge`.
    #[arg(long, default_value_t = 2)]
    trials: u32,
    /// Connection/session concurrency for pooled targets.
    #[arg(long, default_value_t = 4)]
    concurrency: usize,
    /// Deterministic RNG seed for Poisson arrivals.
    #[arg(long, default_value_t = 4169)]
    seed: u64,
    /// Opt into `dev-isolated` execution class (`publishable = false`).
    #[arg(long)]
    allow_dev_slot: bool,
    /// Allow `dev-isolated` runs to emit an `invalidated_host` artifact on quiet-host breach.
    #[arg(long)]
    allow_invalidated_artifact: bool,
    /// Explicit comma-separated quiet-share cores for `dev-isolated` runs.
    #[arg(long, value_delimiter = ',')]
    quiet_cores: Vec<u32>,
    /// Override exclusive host lock file path.
    #[arg(long, hide = true)]
    lock_path: Option<PathBuf>,
    /// Write the structured JSON open-loop report to this path.
    #[arg(long)]
    json: Option<PathBuf>,
}

#[derive(Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "clap CLI flag struct exposes independent boolean CLI switches"
)]
struct AblationArgs {
    /// Product to ablate (`foxhound` or `collie`).
    #[arg(long, value_enum)]
    product: AblationProduct,
    /// Optional single-feature toggle to target (runs `core` + that toggle).
    #[arg(long)]
    feature: Option<String>,
    /// Measurement mode (`wall`, `counted`, or `both`).
    #[arg(long, value_enum, default_value_t = MeasurementMode::Wall)]
    mode: MeasurementMode,
    /// Verify resolved settings and single-feature diffs without executing workloads.
    #[arg(long)]
    dry_run: bool,
    /// Opt into `dev-isolated` execution class (`publishable = false`).
    #[arg(long)]
    allow_dev_slot: bool,
    /// Allow `dev-isolated` wall runs to emit an `invalidated_host` artifact on quiet-host breach.
    #[arg(long)]
    allow_invalidated_artifact: bool,
    /// OS page-cache conditioning mode (`cold`, `warm`, or `unchanged`).
    #[arg(long, value_enum, default_value_t = CliPageCache::Unchanged)]
    page_cache: CliPageCache,
    /// Fail closed with `unsupported_on_os("valgrind")` if Valgrind is unavailable.
    #[arg(long)]
    require_valgrind: bool,
    /// Skip Valgrind Callgrind/DHAT on counted runs.
    #[arg(long)]
    skip_valgrind: bool,
    /// Base page count `N1` for Foxhound crawls (`N2 = 2 * N1` for 2-point marginal `ΔIr`).
    #[arg(long, default_value_t = 10)]
    pages: u64,
    /// Number of pre-Block-0 warmup iterations executed and discarded per measured warm row (`0` disables warmup).
    #[arg(long = "warmup", default_value_t = DEFAULT_ABLATION_WARMUP_ITERATIONS)]
    warmup: u32,
    /// Deterministic Proving ground seed.
    #[arg(long, default_value_t = 4170)]
    seed: u64,
    /// Explicit comma-separated quiet-share cores for `dev-isolated` wall runs.
    #[arg(long, value_delimiter = ',')]
    quiet_cores: Vec<u32>,
    /// Override exclusive host lock file path.
    #[arg(long, hide = true)]
    lock_path: Option<PathBuf>,
    /// Optional explicit path to `goodfetch-proving-ground` binary.
    #[arg(long)]
    proving_ground_bin: Option<PathBuf>,
    /// Optional address of an already running `goodfetch-proving-ground` server.
    #[arg(long)]
    proving_ground_addr: Option<SocketAddr>,
    /// Override `valgrind` executable path.
    #[arg(long, hide = true)]
    valgrind_bin: Option<PathBuf>,
    /// Linux container image for transparent off-Linux Valgrind routing.
    #[arg(long)]
    valgrind_container_image: Option<String>,
    /// Write the structured JSON ablation report to this path.
    #[arg(long)]
    json: Option<PathBuf>,
}

#[derive(Args)]
struct AblationWorkerArgs {
    #[arg(long, value_enum)]
    product: AblationProduct,
    #[arg(long)]
    row: String,
    #[arg(long)]
    page: Option<String>,
    #[arg(long)]
    proving_ground_addr: SocketAddr,
    #[arg(long, default_value_t = 10)]
    pages: u64,
    #[arg(long)]
    browsers_root: Option<PathBuf>,
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(Args)]
struct AblationAttachedEngineArgs {
    #[arg(long, value_enum)]
    product: AblationProduct,
    #[arg(long)]
    home: PathBuf,
    #[arg(long)]
    telemetry_out: Option<PathBuf>,
}

#[derive(Args)]
struct WorkerArgs {
    /// Full `<family>/<case>` brick identifier.
    #[arg(long)]
    brick: String,
    /// Active measurement mode (`counted` or `wall`).
    #[arg(long, value_enum)]
    mode: CliWorkerMode,
    /// Destination path for the worker JSON output payload.
    #[arg(long)]
    out: PathBuf,
    /// Optional scale override.
    #[arg(long)]
    scale: Option<u64>,
}

#[derive(Args)]
struct ValidateArgs {
    /// Competitor slug (or ecosystem scaffold name: rust, node, python, go, http).
    target: String,
    /// Optional explicit directory containing `competitor.toml`.
    #[arg(long)]
    dir: Option<PathBuf>,
    /// Optional registry directory override.
    #[arg(long)]
    registry: Option<PathBuf>,
    /// Number of smoke pages per crawl scenario.
    #[arg(long, default_value_t = 5)]
    smoke_pages: u64,
    /// Requested worker limit, capped by the scenario and adapter.
    #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u32).range(1..))]
    concurrency: u32,
    /// Per-trial timeout in seconds.
    #[arg(long, default_value_t = 30)]
    timeout_secs: u64,
    /// Validate every build variant scheduled on this axis (`base` or `peak`).
    #[arg(long, value_enum, default_value_t = CompileAxis::Base)]
    compile_axis: CompileAxis,
    /// Guarantee axis profile to validate (`default` or `matched`).
    #[arg(long, value_enum, default_value_t = GuaranteeAxis::Matched)]
    guarantee_axis: GuaranteeAxis,
    /// Restrict validation to a single scenario name.
    #[arg(long)]
    scenario: Option<String>,
    /// Optional explicit `goodfetch-proving-ground` binary path.
    #[arg(long, hide = true)]
    proving_ground_bin: Option<PathBuf>,
    /// Write the JSON validation report to this path.
    #[arg(long)]
    json: Option<PathBuf>,
}

#[derive(Args)]
struct ReleaseGateArgs {
    /// Path to a release-gate JSON input manifest or campaign directory.
    input: PathBuf,
    /// Evaluation mode (`release` or `patch-correctness-only`).
    #[arg(long, value_enum, default_value_t = ReleaseGateMode::Release)]
    mode: ReleaseGateMode,
    /// Optional path to write the JSON decision (also printed to stdout when omitted).
    #[arg(long)]
    json: Option<PathBuf>,
}

#[derive(Args)]
struct FirstPartyAdapterArgs {
    /// Input `AdapterTrialSpec` JSON path (`cold` lifecycle).
    #[arg(long)]
    spec: Option<PathBuf>,
    /// Output `AdapterTrialOutput` JSON path (`cold` lifecycle).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Run persistent stdin/stdout NDJSON loop (`warm` lifecycle).
    #[arg(long)]
    warm: bool,
}

#[derive(Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "clap CLI flag struct exposes independent boolean switches (include_base_default, allow_dev_slot, allow_invalidated_artifact, netem)"
)]
struct CompareArgs {
    /// Campaign name stamped onto every NDJSON trial record.
    #[arg(long, default_value = "layer3-compare")]
    campaign: String,
    /// Competitor roster tier (`core` or `full`).
    #[arg(long, value_enum, default_value_t = CampaignTier::Core)]
    tier: CampaignTier,
    /// Optional explicit competitor slugs (repeatable).
    #[arg(long = "competitor")]
    competitors: Vec<String>,
    /// Repeat to select scenarios. Defaults to raw, polite, extraction and browser.
    /// Selecting both raw and realistic runs one graph at seven or more pages.
    #[arg(long = "scenario")]
    scenarios: Vec<String>,
    /// Number of interleaved paired blocks `B` (defaults to `calibration.toml`).
    #[arg(long)]
    blocks: Option<u32>,
    /// Discarded jobs per warm arm before Block 0. With 0, warm results are descriptive only.
    #[arg(long = "warmup", default_value_t = DEFAULT_COMPARE_WARMUP_ITERATIONS)]
    warmup: u32,
    /// Pages per crawl scenario trial.
    #[arg(long, default_value_t = 10)]
    pages: u64,
    /// Requested maximum concurrency. Peers run at their common supported limit.
    #[arg(long, default_value_t = 4)]
    concurrency: u32,
    /// Symmetric lifecycle (`cold` or `warm`).
    #[arg(long, default_value = "warm")]
    lifecycle: String,
    /// Opt in to `Base x Default` alongside the 3 default orthogonal axis cells.
    #[arg(long)]
    include_base_default: bool,
    /// Opt into `dev-isolated` execution class (`publishable = false`).
    #[arg(long)]
    allow_dev_slot: bool,
    /// Reserved quiet-share core indices for `dev-isolated` runs.
    #[arg(long, value_delimiter = ',')]
    quiet_cores: Vec<u32>,
    /// Allow invalidated artifact emission on dev host noise.
    #[arg(long)]
    allow_invalidated_artifact: bool,
    /// Network latency profile (`none`, `rtt-0`, `rtt-20`, `rtt-100`, `rtt-300`).
    #[arg(long, value_enum, default_value_t = NetworkLatencyProfile::None)]
    network_profile: NetworkLatencyProfile,
    /// Require Linux kernel `tc netem` shaper (fails closed with `unsupported_on_os` if unavailable).
    #[arg(long)]
    netem: bool,
    /// Site and initial shuffle seed. Each redo keeps the site seed and varies the shuffle.
    #[arg(long, default_value_t = DEFAULT_COMPARE_SEED)]
    seed: u64,
    /// Per-trial timeout in seconds.
    #[arg(long, default_value_t = 60)]
    timeout_secs: u64,
    /// Existing NDJSON trial ledger. Redo archives prior attempts in place unless --ndjson supplies another path.
    #[arg(long)]
    redo: Option<PathBuf>,
    /// Mandatory typed invalidation reason when `--redo` is supplied
    /// (`host_invalidated`, `network_shaper_invalidated`, or `infrastructure_fault`).
    #[arg(long, value_enum)]
    redo_reason: Option<RedoInvalidationReason>,
    /// Optional Layer 2 Collie ablation JSON report (`#2319`) populating
    /// Interception and Egress relay rows in the Collie price table (`#2440`).
    #[arg(long)]
    collie_ablation: Option<PathBuf>,
    /// Optional Proving ground Rung 2 online-challenge configuration file
    /// (`goodfetch-proving-ground serve --copy online --online-config <path>`, `#4675`).
    #[arg(long)]
    online_config: Option<PathBuf>,
    /// Shipped `Base` executable verified via `--build-info-json`. Select one eligible Product.
    /// Strict runs with that Product on Base require Linux musl and mimalloc, with PGO
    /// and symbol ordering off.
    #[arg(long)]
    base_bin: Option<PathBuf>,
    /// Shipped `Peak` executable verified via `--build-info-json`. Select one eligible Product.
    /// Strict runs with that Product on Peak require Linux musl, mimalloc, held-out PGO
    /// and symbol ordering.
    #[arg(long)]
    peak_bin: Option<PathBuf>,
    /// Optional competitor registry directory override.
    #[arg(long)]
    registry: Option<PathBuf>,
    /// Write raw trials. For publication use trials.ndjson alongside report.json.
    /// The claims and profiles files use the ledger stem, or the report stem without a ledger.
    #[arg(long)]
    ndjson: Option<PathBuf>,
    /// Path to write unified competitive report JSON (aligned with `xtask targets report` and `just targets`).
    #[arg(long, default_value = DEFAULT_COMPARE_REPORT)]
    json: PathBuf,
    /// Optional explicit `goodfetch-proving-ground` binary path.
    #[arg(long, hide = true)]
    proving_ground_bin: Option<PathBuf>,
    /// Optional lock file override.
    #[arg(long, hide = true)]
    lock_path: Option<PathBuf>,
}

#[derive(Args)]
struct CertifyHeadroomArgs {
    /// Expected campaign load in requests per second (certified at `>= min_headroom_ratio × target_rps`).
    #[arg(long, default_value_t = 100.0)]
    target_rps: f64,
    /// Minimum required headroom ratio (`achieved_rps / target_rps`, default `3.0`).
    #[arg(long, default_value_t = DEFAULT_MIN_HEADROOM_RATIO)]
    min_headroom_ratio: f64,
    /// Strict upper bound on Proving ground CPU utilization percent (`< 50.0%`).
    #[arg(long, default_value_t = DEFAULT_MAX_PG_CPU_PERCENT)]
    max_pg_cpu_percent: f64,
    /// Minimum required `oha` request success rate in `0.0..=1.0`.
    #[arg(long, default_value_t = DEFAULT_MIN_SUCCESS_RATE)]
    min_success_rate: f64,
    /// Load duration in seconds passed to `oha -z <N>s`.
    #[arg(long, default_value_t = DEFAULT_HEADROOM_DURATION_SECS)]
    duration_secs: u64,
    /// Concurrent connections passed to `oha -c <N>`.
    #[arg(long, default_value_t = DEFAULT_HEADROOM_CONCURRENCY)]
    concurrency: usize,
    /// Deterministic Proving ground seed.
    #[arg(long, default_value_t = DEFAULT_HEADROOM_SEED)]
    seed: u64,
    /// Proving ground `Host` header to exercise.
    #[arg(long, default_value = DEFAULT_HEADROOM_HOST)]
    host: String,
    /// Proving ground HTTP path to exercise.
    #[arg(long, default_value = DEFAULT_HEADROOM_PATH)]
    path: String,
    /// Optional explicit Proving ground Tokio worker cap (`--workers <N>`).
    #[arg(long)]
    pg_workers: Option<NonZeroUsize>,
    /// Network latency profile (`none`, `rtt-0`, `rtt-20`, `rtt-100`, `rtt-300`).
    #[arg(long, value_enum, default_value_t = NetworkLatencyProfile::None)]
    network_profile: NetworkLatencyProfile,
    /// Require Linux kernel `tc netem` shaper when using a shaped profile.
    #[arg(long)]
    netem: bool,
    /// Override external `oha` executable path (defaults to `"oha"` on PATH).
    #[arg(long)]
    oha_bin: Option<PathBuf>,
    /// Optional explicit `goodfetch-proving-ground` executable path.
    #[arg(long, hide = true)]
    proving_ground_bin: Option<PathBuf>,
    /// Opt into `dev-isolated` execution class (`publishable = false`).
    #[arg(long)]
    allow_dev_slot: bool,
    /// Allow `dev-isolated` runs to emit an invalidated host identity on host noise.
    #[arg(long)]
    allow_invalidated_artifact: bool,
    /// Reserved quiet-share core indices for `dev-isolated` runs.
    #[arg(long, value_delimiter = ',')]
    quiet_cores: Vec<u32>,
    /// Optional exclusive host lock file override.
    #[arg(long, hide = true)]
    lock_path: Option<PathBuf>,
    /// Optional path to write the structured JSON headroom certification report.
    #[arg(long)]
    json: Option<PathBuf>,
}

#[derive(Args)]
struct CalibrateAaArgs {
    /// Number of interleaved paired blocks `B` for intra-binary A/A (default: 15).
    #[arg(long, default_value_t = DEFAULT_AA_BLOCKS)]
    blocks: u32,
    /// Two-sided significance level `alpha` (defaults to `calibration.toml`).
    #[arg(long)]
    alpha: Option<f64>,
    /// Deterministic PRNG seed for interleaving and dry-run synthesis.
    #[arg(long, default_value_t = 4178)]
    seed: u64,
    /// Layer 1 brick `<family>/<case>` executed by live A/A probes.
    #[arg(long, default_value = DEFAULT_AA_PROBE_BRICK)]
    probe_brick: String,
    /// Distinct rebuild binary paths compared to isolate `sigma_build` (repeatable).
    #[arg(long = "compare-binary")]
    compare_binaries: Vec<PathBuf>,
    /// Run platform pre-check and calibration pipeline with synthetic A/A samples (no timed workload execution).
    #[arg(long)]
    dry_run: bool,
    /// Opt into `dev-isolated` execution class (`publishable = false`).
    #[arg(long)]
    allow_dev_slot: bool,
    /// Allow `dev-isolated` runs to emit an `invalidated_host` artifact on quiet-host breach.
    #[arg(long)]
    allow_invalidated_artifact: bool,
    /// Explicit comma-separated 4-core quiet share for `dev-isolated` class comparison.
    #[arg(long, value_delimiter = ',')]
    quiet_cores: Vec<u32>,
    /// Optional path to write the derived `calibration.toml`.
    #[arg(long)]
    write_config: Option<PathBuf>,
    /// Optional path to write the JSON `CalibrateAaReport`.
    #[arg(long)]
    json: Option<PathBuf>,
    /// Optional lock file override.
    #[arg(long, hide = true)]
    lock_path: Option<PathBuf>,
}

#[derive(Args)]
struct Baseline0Args {
    /// Candidate version label stamped onto `release-gate` and archive metadata.
    #[arg(long, default_value = env!("CARGO_PKG_VERSION"))]
    candidate_version: String,
    /// Optional git commit SHA override.
    #[arg(long)]
    commit: Option<String>,
    /// Optional explicit `calibration.toml` path (defaults to built-in `calibration.toml`).
    #[arg(long)]
    calibration_config: Option<PathBuf>,
    /// Run full orchestration, self-checks, release-gate, archive, checkpoint, and Innovation Brief with fixture trials (zero timed benchmarks).
    #[arg(long)]
    dry_run: bool,
    /// Opt into `dev-isolated` execution class (`publishable = false`).
    #[arg(long)]
    allow_dev_slot: bool,
    /// Use Proving ground user-space latency proxy instead of requiring Linux kernel `tc netem`.
    #[arg(long)]
    allow_userspace_shaper: bool,
    /// Optional private archive bundle output directory (`goodfetch/local-controlled-reports`).
    #[arg(long)]
    archive_dir: Option<PathBuf>,
    /// Optional append-only local E-Divisive checkpoint JSONL output path.
    #[arg(long)]
    checkpoint_out: Option<PathBuf>,
    /// Optional Baseline 0 Innovation Brief Markdown output path.
    #[arg(long)]
    brief_out: Option<PathBuf>,
    /// Optional full Baseline 0 JSON report output path.
    #[arg(long)]
    json: Option<PathBuf>,
    /// Shipped Foxhound `Base` executable verified via `--build-info-json`.
    /// Live strict runs require all four shipped Linux musl executables.
    #[arg(long)]
    foxhound_base_bin: Option<PathBuf>,
    /// Shipped Foxhound `Peak` executable verified via `--build-info-json`.
    /// Live strict runs require all four shipped Linux musl executables.
    #[arg(long)]
    foxhound_peak_bin: Option<PathBuf>,
    /// Shipped Collie `Base` executable verified via `--build-info-json`.
    /// Live strict runs require all four shipped Linux musl executables.
    #[arg(long)]
    collie_base_bin: Option<PathBuf>,
    /// Shipped Collie `Peak` executable verified via `--build-info-json`.
    /// Live strict runs require all four shipped Linux musl executables.
    #[arg(long)]
    collie_peak_bin: Option<PathBuf>,
    /// Layer 3 lifecycle. Cold allows paired Collie page loads. Warm keeps unmatched jobs descriptive.
    #[arg(long, default_value = Baseline0Request::default().lifecycle.label())]
    lifecycle: String,
    /// Optional lock file override.
    #[arg(long, hide = true)]
    lock_path: Option<PathBuf>,
}

#[derive(Args)]
struct PublishArgs {
    /// Run folder with report.json, trials.ndjson (or trials.json), trials.claims.json,
    /// trials.profiles.json and optional traces/ or callgrind/.
    #[arg(long)]
    run_dir: PathBuf,
    /// Repository root containing `bench/` and `docs/root/` (defaults to workspace root).
    #[arg(long)]
    repo_root: Option<PathBuf>,
    /// Release version (`x.y.0`, including `0.y.0` previews; refuses patch and nightly).
    #[arg(long, conflicts_with = "commit")]
    version: Option<String>,
    /// Owner-requested inter-version commit SHA on public `main`.
    #[arg(long, conflicts_with = "version")]
    commit: Option<String>,
    /// Optional publication date override (`YYYY-MM-DD`; defaults to today UTC).
    #[arg(long)]
    date: Option<String>,
    /// Optional GitHub Release tag for digest-linked release asset URLs.
    #[arg(long)]
    release_tag: Option<String>,
    /// Optional staging directory for redacted release assets.
    #[arg(long)]
    assets_out: Option<PathBuf>,
    /// Optional commit/PR link recorded on a harness-only correction run.
    #[arg(long)]
    correction_link: Option<String>,
    /// Requested minimum paired blocks per comparative cell (at least 5).
    /// Publication uses the largest of this value, calibrated B (at least 12)
    /// and the resolution floor for the predeclared claim family.
    #[arg(long, default_value_t = goodfetch_bench::stats::MIN_EXPLORATORY_BLOCKS)]
    min_blocks: usize,
    /// Optional check against the Proving ground seed recorded in the trial ledger.
    #[arg(long)]
    seed: Option<u64>,
    /// Optional explicit calibrated `calibration.toml` path.
    #[arg(long)]
    calibration_config: Option<PathBuf>,
    /// Optional additional copy of the predeclared plan. It must match trials.claims.json.
    #[arg(long)]
    claims_manifest: Option<PathBuf>,
    /// Optional explicit versioned compute `price-table.toml` path (`#4674`).
    #[arg(long)]
    price_table: Option<PathBuf>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Micro(args) => run_micro_cli(args),
        Command::Extraction(args) => run_extraction_cli(args),
        Command::OpenLoop(args) => run_open_loop_cli(args),
        Command::Ablation(args) => run_ablation_cli(args),
        Command::Validate(args) => run_validate_cli(args),
        Command::ReleaseGate(args) => run_release_gate_cli(&args),
        Command::Compare(args) => run_compare_cli(args),
        Command::CertifyHeadroom(args) => run_certify_headroom_cli(args),
        Command::CalibrateAa(args) => run_calibrate_aa_cli(args),
        Command::Baseline0(args) => run_baseline_0_cli(args),
        Command::Publish(args) => run_publish_cli(args),
        Command::CompetitorFoxhound(args) => {
            match run_foxhound_competitor_cli(args.spec.as_deref(), args.out.as_deref(), args.warm)
            {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::CompetitorCollie(args) => {
            match run_collie_competitor_cli(args.spec.as_deref(), args.out.as_deref(), args.warm) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::Worker(args) => run_worker_cli(&args),
        Command::AblationWorker(args) => run_ablation_worker_cli(&args),
        Command::AblationAttachedEngine(args) => run_ablation_attached_engine_cli(&args),
    }
}

fn run_certify_headroom_cli(args: CertifyHeadroomArgs) -> ExitCode {
    let req = HeadroomRequest {
        target_rps: args.target_rps,
        duration_secs: args.duration_secs,
        concurrency: args.concurrency,
        seed: args.seed,
        host: args.host,
        path: args.path,
        network_profile: args.network_profile,
        netem: args.netem,
        pg_workers: args.pg_workers,
        oha_bin: args.oha_bin,
        proving_ground_bin: args.proving_ground_bin,
        thresholds: HeadroomThresholds {
            min_headroom_ratio: args.min_headroom_ratio,
            max_pg_cpu_percent: args.max_pg_cpu_percent,
            max_listen_overflow_delta: 0,
            min_success_rate: args.min_success_rate,
        },
        allow_dev_slot: args.allow_dev_slot,
        allow_invalidated_artifact: args.allow_invalidated_artifact,
        quiet_cores: args.quiet_cores,
        lock_path: args.lock_path,
        json_out: args.json,
        reproduction_command: std::env::args().collect::<Vec<_>>().join(" "),
    };
    match certify_headroom(&req) {
        Ok(report) => {
            if req.json_out.is_none()
                && let Ok(json) = serde_json::to_string_pretty(&report)
            {
                println!("{json}");
            }
            match report.ensure_certified() {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_baseline_0_cli(args: Baseline0Args) -> ExitCode {
    let lifecycle = match args.lifecycle.as_str() {
        "cold" => LifecycleKind::Cold,
        "warm" => LifecycleKind::Warm,
        other => {
            eprintln!("error: invalid `--lifecycle {other}` (expected `cold` or `warm`)");
            return ExitCode::from(2);
        }
    };
    let req = Baseline0Request {
        candidate_version: args.candidate_version,
        commit: args.commit,
        calibration_config: args.calibration_config,
        dry_run: args.dry_run,
        allow_dev_slot: args.allow_dev_slot,
        allow_userspace_shaper: args.allow_userspace_shaper,
        lock_path: args.lock_path,
        archive_dir: args.archive_dir,
        checkpoint_out: args.checkpoint_out,
        brief_out: args.brief_out,
        json_out: args.json,
        foxhound_base_bin: args.foxhound_base_bin,
        foxhound_peak_bin: args.foxhound_peak_bin,
        collie_base_bin: args.collie_base_bin,
        collie_peak_bin: args.collie_peak_bin,
        registry_dir: None,
        workspace_root: None,
        proving_ground_bin: None,
        lifecycle,
        aa_evidence: None,
        planned_claims: None,
        variance_blocks: None,
        reproduction_command: std::env::args().collect::<Vec<_>>().join(" "),
    };
    match run_baseline_0(&req) {
        Ok(report) => {
            if req.json_out.is_none()
                && let Ok(json) = serde_json::to_string_pretty(&report)
            {
                println!("{json}");
            }
            if report.self_check.passed {
                ExitCode::SUCCESS
            } else {
                eprintln!(
                    "error: baseline-0 self-check failed: {}",
                    report.self_check.failures.join("; ")
                );
                ExitCode::FAILURE
            }
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_calibrate_aa_cli(args: CalibrateAaArgs) -> ExitCode {
    let alpha = args
        .alpha
        .unwrap_or_else(|| load_builtin_calibration().alpha);
    let quiet_cores = if args.quiet_cores.is_empty() {
        DEFAULT_DEV_QUIET_CORES.to_vec()
    } else {
        args.quiet_cores
    };
    let req = CalibrateAaRequest {
        blocks: args.blocks,
        alpha,
        seed: args.seed,
        probe_brick: args.probe_brick,
        compare_binaries: args.compare_binaries,
        dry_run: args.dry_run,
        allow_dev_slot: args.allow_dev_slot,
        allow_invalidated_artifact: args.allow_invalidated_artifact,
        quiet_cores,
        lock_path: args.lock_path,
        write_config: args.write_config,
        json_out: args.json,
        reproduction_command: std::env::args().collect::<Vec<_>>().join(" "),
    };
    match run_calibrate_aa(&req) {
        Ok(report) => {
            if req.json_out.is_none()
                && let Ok(json) = serde_json::to_string_pretty(&report)
            {
                println!("{json}");
            }
            if report.self_check.passed {
                ExitCode::SUCCESS
            } else {
                eprintln!(
                    "error: calibrate-aa self-check failed: {}",
                    report.self_check.failures.join("; ")
                );
                ExitCode::FAILURE
            }
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_compare_cli(args: CompareArgs) -> ExitCode {
    let lifecycle = match args.lifecycle.as_str() {
        "cold" => LifecycleKind::Cold,
        "warm" => LifecycleKind::Warm,
        other => {
            eprintln!("error: invalid `--lifecycle {other}` (expected `cold` or `warm`)");
            return ExitCode::from(2);
        }
    };
    if args.redo.is_some() && args.redo_reason.is_none() {
        eprintln!(
            "error: `--redo` requires `--redo-reason <host_invalidated|network_shaper_invalidated|infrastructure_fault>`"
        );
        return ExitCode::from(2);
    }
    if args.redo.is_none() && args.redo_reason.is_some() {
        eprintln!("error: `--redo-reason` requires `--redo <ledger>`");
        return ExitCode::from(2);
    }
    let blocks = args
        .blocks
        .unwrap_or_else(|| load_builtin_calibration().blocks);
    let req = CompareRequest {
        campaign: args.campaign,
        tier: args.tier,
        competitors: args.competitors,
        exclude_competitors: Vec::new(),
        scenarios: args.scenarios,
        blocks,
        warmup_iterations: args.warmup,
        pages: args.pages,
        concurrency: args.concurrency,
        lifecycle,
        include_base_default: args.include_base_default,
        allow_dev_slot: args.allow_dev_slot,
        quiet_cores: args.quiet_cores,
        allow_invalidated_artifact: args.allow_invalidated_artifact,
        network_profile: args.network_profile,
        netem: args.netem,
        seed: args.seed,
        trial_timeout: std::time::Duration::from_secs(args.timeout_secs),
        redo_ledger: args.redo,
        redo_reason: args.redo_reason,
        collie_ablation: args.collie_ablation,
        online_config: args.online_config,
        base_bin: args.base_bin,
        peak_bin: args.peak_bin,
        registry_dir: args.registry,
        workspace_root: None,
        proving_ground_bin: args.proving_ground_bin,
        lock_path: args.lock_path,
        ndjson_out: args.ndjson,
        json_out: Some(args.json),
        reproduction_command: std::env::args().collect::<Vec<_>>().join(" "),
    };
    match run_competitive_campaign(&req) {
        Ok(report) => {
            if let Some(md) = report.format_collie_markdown() {
                print!("{md}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_release_gate_cli(args: &ReleaseGateArgs) -> ExitCode {
    let decision = evaluate_release_gate_path(&args.input, args.mode);
    match serde_json::to_string_pretty(&decision) {
        Ok(json) => {
            if let Some(out) = &args.json {
                if let Err(err) = std::fs::write(out, &json) {
                    eprintln!("error: writing `{}`: {err}", out.display());
                    return ExitCode::FAILURE;
                }
            } else {
                println!("{json}");
            }
        }
        Err(err) => {
            eprintln!("error: serializing release-gate decision: {err}");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::from(decision.decision.exit_code())
}

fn run_validate_cli(args: ValidateArgs) -> ExitCode {
    let mut req = ValidateRequest::for_target(args.target);
    req.explicit_dir = args.dir;
    req.registry_dir = args.registry;
    req.smoke_pages = args.smoke_pages;
    req.concurrency = args.concurrency;
    req.trial_timeout = std::time::Duration::from_secs(args.timeout_secs);
    req.compile_axis = args.compile_axis;
    req.guarantee_axis = args.guarantee_axis;
    req.scenario_filter = args.scenario;
    req.proving_ground_bin = args.proving_ground_bin;

    match validate_competitor(&req) {
        Ok(report) => {
            if let Some(path) = &args.json {
                match serde_json::to_string_pretty(&report) {
                    Ok(json) => {
                        if let Err(err) = std::fs::write(path, json) {
                            eprintln!("error: writing `{}`: {err}", path.display());
                            return ExitCode::FAILURE;
                        }
                    }
                    Err(err) => {
                        eprintln!("error: serializing validate report: {err}");
                        return ExitCode::FAILURE;
                    }
                }
            } else if let Ok(json) = serde_json::to_string_pretty(&report) {
                println!("{json}");
            }
            if report.passed {
                ExitCode::SUCCESS
            } else {
                for v in &report.violations {
                    eprintln!("violation: {v}");
                }
                for sc in &report.scenarios {
                    for v in &sc.violations {
                        eprintln!(
                            "violation [{}/{}/{}]: {v}",
                            sc.scenario,
                            sc.allocator,
                            sc.lifecycle.label()
                        );
                    }
                }
                ExitCode::FAILURE
            }
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_ablation_cli(args: AblationArgs) -> ExitCode {
    let valgrind_policy = match (args.require_valgrind, args.skip_valgrind) {
        (true, true) => {
            eprintln!("error: `--require-valgrind` cannot be combined with `--skip-valgrind`");
            return ExitCode::from(2);
        }
        (true, false) => ValgrindPolicy::Require,
        (false, true) => ValgrindPolicy::Skip,
        (false, false) => ValgrindPolicy::Auto,
    };
    let goodfetch_home = std::env::var_os("GOODFETCH_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let default_goodfetch_home = resolve_default_goodfetch_home();
    let browsers_path = discover_browsers_path(goodfetch_home.as_deref());
    let reproduction_command = std::env::args().collect::<Vec<_>>().join(" ");
    let request = AblationRequest {
        product: args.product,
        feature: args.feature,
        mode: args.mode,
        dry_run: args.dry_run,
        allow_dev_slot: args.allow_dev_slot,
        allow_invalidated_artifact: args.allow_invalidated_artifact,
        page_cache: args.page_cache.into(),
        valgrind_policy,
        pages: args.pages,
        warmup_iterations: args.warmup,
        seed: args.seed,
        quiet_cores: args.quiet_cores,
        lock_path: args.lock_path,
        proving_ground_bin: args.proving_ground_bin,
        proving_ground_addr: args.proving_ground_addr,
        valgrind_bin: args.valgrind_bin,
        valgrind_container_image: args.valgrind_container_image,
        browsers_path,
        goodfetch_home,
        default_goodfetch_home,
        json_out: args.json,
        reproduction_command,
    };

    match run_ablation(&request) {
        Ok(report) => {
            if request.json_out.is_none() {
                match serde_json::to_string_pretty(&report) {
                    Ok(json) => println!("{json}"),
                    Err(err) => {
                        eprintln!("error: failed to serialize ablation report: {err}");
                        return ExitCode::FAILURE;
                    }
                }
            } else {
                print!("{}", report.format_markdown_table());
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn resolve_default_goodfetch_home() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA")
            .or_else(|| std::env::var_os("LOCALAPPDATA"))
            .filter(|v| !v.is_empty())
            .map(|root| PathBuf::from(root).join("goodfetch"))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|home| {
                PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join("goodfetch")
            })
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(xdg).join("goodfetch"));
        }
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|home| {
                PathBuf::from(home)
                    .join(".local")
                    .join("share")
                    .join("goodfetch")
            })
    }
}

fn run_ablation_worker_cli(args: &AblationWorkerArgs) -> ExitCode {
    let current_exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            eprintln!("error: resolving current exe: {err}");
            return ExitCode::FAILURE;
        }
    };
    let output = match run_ablation_worker(
        args.product,
        &args.row,
        args.page.as_deref(),
        args.proving_ground_addr,
        args.pages,
        args.browsers_root.as_deref(),
        &current_exe,
    ) {
        Ok(out) => out,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(out_path) = args.out.as_deref() {
        match serde_json::to_string(&output) {
            Ok(json) => {
                if let Err(err) = std::fs::write(out_path, json) {
                    eprintln!(
                        "error: writing ablation worker output `{}`: {err}",
                        out_path.display()
                    );
                    return ExitCode::FAILURE;
                }
            }
            Err(err) => {
                eprintln!("error: serializing ablation worker output: {err}");
                return ExitCode::FAILURE;
            }
        }
    }
    ExitCode::SUCCESS
}

fn run_ablation_attached_engine_cli(args: &AblationAttachedEngineArgs) -> ExitCode {
    let res = match args.product {
        AblationProduct::Foxhound => {
            run_foxhound_attached_engine(&args.home, args.telemetry_out.as_deref())
        }
        AblationProduct::Collie => Err(goodfetch_bench::schema::MicroError::InvalidArgument(
            "Collie Attached engine subprocess is not used for ablation".to_owned(),
        )),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_open_loop_cli(args: OpenLoopArgs) -> ExitCode {
    let schedule = match args.schedule {
        CliScheduleKind::ConstantRate => ArrivalSchedule::ConstantRate {
            rate_per_sec: args.rate,
        },
        CliScheduleKind::Poisson => ArrivalSchedule::Poisson {
            rate_per_sec: args.rate,
            seed: args.seed,
        },
    };
    let execution_class = if args.allow_dev_slot {
        ExecutionClass::DevIsolated
    } else {
        ExecutionClass::StrictExclusive
    };
    let build_profile = if cfg!(debug_assertions) {
        "dev".to_owned()
    } else {
        "release".to_owned()
    };
    let reproduction_command = std::env::args().collect::<Vec<_>>().join(" ");
    let request = OpenLoopRequest {
        target: args.target,
        schedule,
        requests_per_trial: args.requests,
        trials: args.trials,
        concurrency: args.concurrency,
        execution_class,
        allow_invalidated_artifact: args.allow_invalidated_artifact,
        quiet_cores: args.quiet_cores,
        lock_path: args.lock_path,
        build_profile,
        reproduction_command,
        json_out: args.json,
    };
    match run_open_loop(&request) {
        Ok(report) => {
            if request.json_out.is_none() {
                match serde_json::to_string_pretty(&report) {
                    Ok(json) => println!("{json}"),
                    Err(err) => {
                        eprintln!("error: failed to serialize open-loop report: {err}");
                        return ExitCode::FAILURE;
                    }
                }
            } else {
                print!("{}", report.format_markdown_table());
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_extraction_cli(args: ExtractionArgs) -> ExitCode {
    let execution_class = if args.allow_dev_slot {
        ExecutionClass::DevIsolated
    } else {
        ExecutionClass::StrictExclusive
    };
    let build_profile = if cfg!(debug_assertions) {
        "dev".to_owned()
    } else {
        "release".to_owned()
    };
    let reproduction_command = std::env::args().collect::<Vec<_>>().join(" ");
    let request = ExtractionRequest {
        seed: args.seed,
        pages_per_template: args.pages,
        local_corpus: args.local_corpus,
        webmainbench: args.webmainbench,
        wcxb_manifest: args.wcxb_manifest,
        include_article_paragraphs: !args.no_article_paragraphs,
        proving_ground_bin: args.proving_ground_bin,
        proving_ground_addr: args.proving_ground_addr,
        include_naive_baseline: args.include_naive_baseline,
        execution_class,
        allow_invalidated_artifact: args.allow_invalidated_artifact,
        quiet_cores: args.quiet_cores,
        lock_path: args.lock_path,
        build_profile,
        reproduction_command,
        json_out: args.json,
    };
    match run_extraction(&request) {
        Ok(report) => {
            if request.json_out.is_none() {
                match serde_json::to_string_pretty(&report) {
                    Ok(json) => println!("{json}"),
                    Err(err) => {
                        eprintln!("error: failed to serialize extraction report: {err}");
                        return ExitCode::FAILURE;
                    }
                }
            } else {
                print!("{}", report.format_markdown_table());
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_micro_cli(args: MicroArgs) -> ExitCode {
    if args.list {
        for brick in all_bricks() {
            println!("{:<34} {}", brick.id(), brick.description);
        }
        return ExitCode::SUCCESS;
    }

    let Some(target) = args.target else {
        eprintln!("error: missing `<family>[/<case>]` target (pass `--list` to inspect targets)");
        return ExitCode::from(2);
    };

    let valgrind_policy = match (args.require_valgrind, args.skip_valgrind) {
        (true, true) => {
            eprintln!("error: `--require-valgrind` cannot be combined with `--skip-valgrind`");
            return ExitCode::from(2);
        }
        (true, false) => ValgrindPolicy::Require,
        (false, true) => ValgrindPolicy::Skip,
        (false, false) => ValgrindPolicy::Auto,
    };

    let worker_rebuild_policy = if args.no_worker_rebuild {
        WorkerRebuildPolicy::FailClosed
    } else {
        WorkerRebuildPolicy::AutoRebuild
    };
    let reproduction_command = std::env::args().collect::<Vec<_>>().join(" ");
    let request = MicroRunRequest {
        target,
        mode: args.mode,
        allow_dev_slot: args.allow_dev_slot,
        allow_invalidated_artifact: args.allow_invalidated_artifact,
        page_cache: args.page_cache.into(),
        valgrind_policy,
        profile: args.profile,
        json_out: args.json,
        scale_override: args.scale,
        quiet_cores: args.quiet_cores,
        lock_path: args.lock_path,
        counted_worker_bin: args.counted_worker_bin,
        dhat_worker_bin: args.dhat_worker_bin,
        worker_rebuild_policy,
        wall_worker_bin: args.wall_worker_bin,
        valgrind_bin: args.valgrind_bin,
        valgrind_container_image: args.valgrind_container_image,
        build_profile: args.build_profile,
        reproduction_command,
    };

    match run_micro(&request) {
        Ok(artifact) => {
            if request.json_out.is_none() {
                match serde_json::to_string_pretty(&artifact) {
                    Ok(json) => println!("{json}"),
                    Err(err) => {
                        eprintln!("error: failed to serialize trial artifact: {err}");
                        return ExitCode::FAILURE;
                    }
                }
            } else {
                println!(
                    "goodfetch-bench micro `{}` ({}, {}, {} trial(s)) -> {}",
                    artifact.target,
                    artifact.mode.label(),
                    artifact.execution_class.label(),
                    artifact.trials.len(),
                    request
                        .json_out
                        .as_deref()
                        .map_or_else(|| "stdout".to_owned(), |p| p.display().to_string())
                );
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_worker_cli(args: &WorkerArgs) -> ExitCode {
    match execute_worker_to_file(
        &args.brick,
        args.mode.into(),
        args.scale,
        &args.out,
        WORKER_ALLOCATOR,
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            if matches!(
                err,
                goodfetch_bench::schema::MicroError::InvalidArgument(_)
                    | goodfetch_bench::schema::MicroError::UnknownTarget { .. }
            ) {
                ExitCode::from(2)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

fn run_publish_cli(args: PublishArgs) -> ExitCode {
    if args.min_blocks < goodfetch_bench::stats::MIN_EXPLORATORY_BLOCKS {
        eprintln!(
            "error: `--min-blocks` ({}) must be at least {} (ADR 0025)",
            args.min_blocks,
            goodfetch_bench::stats::MIN_EXPLORATORY_BLOCKS
        );
        return ExitCode::from(2);
    }
    let publish_date = match args.date.as_deref() {
        Some(raw) => match IsoDate::parse(raw) {
            Ok(d) => Some(d),
            Err(err) => {
                eprintln!("error: {err}");
                return ExitCode::from(2);
            }
        },
        None => None,
    };
    let repo_root = args
        .repo_root
        .unwrap_or_else(goodfetch_bench::competitor::default_workspace_root);
    let request = PublishRequest {
        run_dir: args.run_dir,
        repo_root,
        version: args.version,
        commit: args.commit,
        publish_date,
        release_tag: args.release_tag,
        assets_out_dir: args.assets_out,
        correction_link: args.correction_link,
        min_blocks: args.min_blocks,
        proving_ground_seed: args.seed,
        calibration_config: args.calibration_config,
        claims_manifest: None,
        claims_manifest_path: args.claims_manifest,
        price_table_path: args.price_table,
        pareto_scoring_policy: goodfetch_bench::publish::ParetoScoringPolicy::Pareto6dHypervolume,
    };
    match publish_run(&request) {
        Ok(outcome) => {
            println!(
                "published benchmark results -> {} (compare report: {}, docs: {}, assets: {})",
                outcome.result_dir.display(),
                outcome.compare_dir.join("report.md").display(),
                outcome.benchmarks_doc_path.display(),
                outcome.assets_staging_dir.display()
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_accepts_a_positive_concurrency_for_local_contract_checks() {
        let parse = |value| {
            Cli::try_parse_from([
                "goodfetch-bench",
                "validate",
                "spider",
                "--concurrency",
                value,
            ])
        };
        assert!(parse("1").is_ok());
        assert!(parse("4").is_ok());
        assert!(parse("0").is_err());
    }

    #[test]
    fn compare_json_defaults_to_targets_compare_report_path() {
        let cli = Cli::try_parse_from(["goodfetch-bench", "compare"])
            .expect("default compare args parse");
        let Command::Compare(args) = cli.command else {
            panic!("expected Compare subcommand");
        };
        assert_eq!(args.json, PathBuf::from(DEFAULT_COMPARE_REPORT));
        assert_eq!(args.json, PathBuf::from("target/bench/compare-report.json"));

        let custom =
            Cli::try_parse_from(["goodfetch-bench", "compare", "--json", "custom/report.json"])
                .expect("explicit --json compare args parse");
        let Command::Compare(custom_args) = custom.command else {
            panic!("expected Compare subcommand");
        };
        assert_eq!(custom_args.json, PathBuf::from("custom/report.json"));
    }

    #[test]
    fn compare_cli_parses_explicit_base_bin_and_peak_bin() {
        let cli = Cli::try_parse_from([
            "goodfetch-bench",
            "compare",
            "--base-bin",
            "/tmp/goodfetch-base",
            "--peak-bin",
            "/tmp/goodfetch-peak",
        ])
        .expect("compare --base-bin/--peak-bin must parse");
        let Command::Compare(args) = cli.command else {
            panic!("expected Compare subcommand");
        };
        assert_eq!(args.base_bin, Some(PathBuf::from("/tmp/goodfetch-base")));
        assert_eq!(args.peak_bin, Some(PathBuf::from("/tmp/goodfetch-peak")));
    }

    #[test]
    fn baseline_0_cli_parses_split_foxhound_and_collie_shipped_binaries() {
        let cli = Cli::try_parse_from([
            "goodfetch-bench",
            "baseline-0",
            "--foxhound-base-bin",
            "/tmp/foxhound-base",
            "--foxhound-peak-bin",
            "/tmp/foxhound-peak",
            "--collie-base-bin",
            "/tmp/collie-base",
            "--collie-peak-bin",
            "/tmp/collie-peak",
        ])
        .expect("baseline-0 split per-product shipped binary flags must parse");
        let Command::Baseline0(args) = cli.command else {
            panic!("expected Baseline0 subcommand");
        };
        assert_eq!(args.lifecycle, "cold");
        assert_eq!(
            args.foxhound_base_bin,
            Some(PathBuf::from("/tmp/foxhound-base"))
        );
        assert_eq!(
            args.foxhound_peak_bin,
            Some(PathBuf::from("/tmp/foxhound-peak"))
        );
        assert_eq!(
            args.collie_base_bin,
            Some(PathBuf::from("/tmp/collie-base"))
        );
        assert_eq!(
            args.collie_peak_bin,
            Some(PathBuf::from("/tmp/collie-peak"))
        );
    }

    #[test]
    fn baseline_0_retains_explicit_warm_diagnostics() {
        let cli = Cli::try_parse_from(["goodfetch-bench", "baseline-0", "--lifecycle", "warm"])
            .expect("warm lifecycle");
        let Command::Baseline0(args) = cli.command else {
            panic!("expected Baseline0 subcommand");
        };
        assert_eq!(args.lifecycle, "warm");
    }

    #[test]
    fn certify_headroom_cli_parses_oha_bin_and_bounded_workers() {
        let cli = Cli::try_parse_from([
            "goodfetch-bench",
            "certify-headroom",
            "--target-rps",
            "250",
            "--oha-bin",
            "/tmp/fake-oha",
            "--pg-workers",
            "3",
            "--allow-dev-slot",
            "--quiet-cores",
            "0,2,4",
        ])
        .expect("certify-headroom args must parse");
        let Command::CertifyHeadroom(args) = cli.command else {
            panic!("expected CertifyHeadroom subcommand");
        };
        assert!((args.target_rps - 250.0).abs() < 1e-9);
        assert_eq!(args.oha_bin, Some(PathBuf::from("/tmp/fake-oha")));
        assert_eq!(args.pg_workers, NonZeroUsize::new(3));
        assert_eq!(args.quiet_cores, vec![0, 2, 4]);
    }

    #[test]
    fn publish_cli_parses_explicit_claims_manifest_path() {
        let cli = Cli::try_parse_from([
            "goodfetch-bench",
            "publish",
            "--run-dir",
            "/tmp/run",
            "--version",
            "0.2.0",
            "--claims-manifest",
            "/tmp/claims-manifest.json",
        ])
        .expect("publish --claims-manifest must parse");
        let Command::Publish(args) = cli.command else {
            panic!("expected Publish subcommand");
        };
        assert_eq!(
            args.claims_manifest,
            Some(PathBuf::from("/tmp/claims-manifest.json"))
        );
    }
}
