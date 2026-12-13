//! Hermetic unit + integration tests for Spec #4145 harness code:
//! - Persistent calibration config (`calibration.toml` -> `stats`, `compare`, `release_gate`)
//! - End-to-end network shaping (`tc netem` fail-closed `UnsupportedOnOs` + Proving ground shaper)
//! - `just bench calibrate-aa` (`PlatformPreCheckRecord`, A/A false-positive rate, variance decomposition, class comparison)
//! - `just bench baseline-0` (Layers 1-3 orchestrator, self-checks, `release-gate` `baseline_established`,
//!   private archival bundle, E-Divisive checkpoint JSONL, verbatim reproduction command, Innovation Brief)
#![expect(
    clippy::disallowed_types,
    reason = "synchronous integration tests record mock backend calls under std::sync::Mutex"
)]

use std::path::Path;
use std::sync::Mutex;

use goodfetch_bench::baseline::{
    BASELINE_0_COLLIE_ABLATION_CONTROLS, BASELINE_0_EXTRACTION_TEMPLATES,
    BASELINE_0_FOXHOUND_ABLATION_FEATURES, BASELINE_0_LAYER3_SCENARIOS,
    BASELINE_0_REPORT_SCHEMA_VERSION, BASELINE_0_SMOKE_REPRODUCTION_COMMAND, Baseline0Request,
    EDIVISIVE_CHECKPOINT_SCHEMA_VERSION, EDivisiveCheckpoint, EDivisiveCheckpointKind,
    baseline_0_layer1_families, baseline_0_required_families,
    build_baseline_0_layer3_compare_request, detect_ci_image_digest, emit_edivisive_checkpoint,
    extract_checkpoint_metrics, extract_reproduction_command, parse_smoke_reproduction_command,
    run_baseline_0_self_checks, run_baseline_0_with_backend,
};
use goodfetch_bench::bricks::{all_bricks, resolve_target};
use goodfetch_bench::calibrate::{
    AA_CALIBRATION_REPLICATES, CALIBRATE_REPORT_SCHEMA_VERSION, CalibrateAaRequest,
    DEFAULT_AA_BLOCKS, DEFAULT_AA_PROBE_BRICK, DEFAULT_AA_PROBE_SCALE, ENVP_PADDING_SIZES_BYTES,
    decompose_variance, run_calibrate_aa_with_backend,
};
use goodfetch_bench::calibration::{
    MIN_CALIBRATED_BLOCKS, ROPE_DELTA_CHROMIUM_CONTROL, ROPE_DELTA_COUNTED_WORK,
    ROPE_DELTA_THROUGHPUT_MEMORY_COST, load_builtin_calibration, load_calibration_from_path,
};
use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis, default_workspace_root};
use goodfetch_bench::proving_ground::build_serve_command_args;
use goodfetch_bench::release_gate::ReleaseGateDecisionKind;
use goodfetch_bench::schema::{MicroError, WorkerFileOutput, WorkerOutput};
use goodfetch_bench::session::{HostSessionParams, open_host_session};
use goodfetch_bench::stats::{PairedStatsConfig, StandingVerdict};
use goodfetch_bench::trial_schema::{InvalidationState, parse_ndjson};
use goodfetch_bench::types::{
    CommandSpec, CoreIsolationMode, CpuUsage, ExecutionClass, HostCapabilities, HostError,
    HostFailureStatus, HostProbe, MemorySample, Metric, MissingReason, NetworkLatencyProfile,
    NetworkShaperMode, OptionalCapabilities, OptionalCapabilityState, PageCacheMode,
    ProcessTreeUsage, RunTermination, ThermalState, TransparentHugePagesState, WorkloadRun,
};
use goodfetch_bench::views::{ComputeRateCard, build_views};
use goodfetch_bench::{HostBackend, HostIdentity, HostSystemMetadata, IdentityContext};

#[derive(Clone, Debug)]
enum MockWorkerOutBehavior {
    /// Write a valid `WorkerFileOutput` whose `wall_ns` mirrors `wall_seconds`
    /// (default for existing calibrate/baseline integration tests).
    MirrorOuterWall,
    /// Write a quiet `WorkerFileOutput` (`~25 ms`) while reporting huge noisy
    /// outer `wall_seconds` (`25 ms` vs `150 ms`) to prove `calibrate-aa` uses
    /// in-worker `wall_ns` rather than outer `systemd-run` wall time.
    QuietWorkerWithNoisyOuter,
    /// Write nothing to `--out`.
    OmitFile,
    /// Write a raw string payload to `--out` (e.g. corrupt JSON or legacy JSON).
    RawPayload(String),
    /// Write a valid `WorkerFileOutput` on the first call, then omit `--out` on
    /// the second call so `run_aa_probe` must clear stale files between probes.
    ValidThenOmit,
}

struct MockHostBackend {
    caps: HostCapabilities,
    probe: HostProbe,
    recorded_args: Mutex<Vec<Vec<String>>>,
    termination: RunTermination,
    surviving_children: u32,
    biased_aa: bool,
    worker_out: MockWorkerOutBehavior,
}

impl MockHostBackend {
    fn quiet_linux(can_use_tc_netem: bool) -> Self {
        Self {
            caps: HostCapabilities {
                os: "linux".to_owned(),
                core_isolation: CoreIsolationMode::LinuxCgroupCpuset,
                can_evict_executable_page_cache: true,
                can_use_tc_netem,
                supports_uncached_data_reads: true,
                optional: OptionalCapabilities {
                    perf_event_paranoid: OptionalCapabilityState::Available {
                        detail: "perf_event_paranoid=1".to_owned(),
                    },
                    cgroup_v2: OptionalCapabilityState::Available {
                        detail: "user.slice delegated".to_owned(),
                    },
                    tc_netem: if can_use_tc_netem {
                        OptionalCapabilityState::Available {
                            detail: "tc present with CAP_NET_ADMIN".to_owned(),
                        }
                    } else {
                        OptionalCapabilityState::Unavailable {
                            reason: "tc present without CAP_NET_ADMIN".to_owned(),
                        }
                    },
                    valgrind: OptionalCapabilityState::Available {
                        detail: "valgrind-3.24.0".to_owned(),
                    },
                    samply: OptionalCapabilityState::Available {
                        detail: "samply 0.13.1".to_owned(),
                    },
                },
            },
            probe: HostProbe {
                cpu_idle_percent: Some(96.5),
                cpu_psi_some_avg10: Some(0.1),
                memory_psi_some_avg10: Some(0.0),
                memory_available_percent: Some(78.0),
                memory_pressure_critical: false,
                io_psi_some_avg10: Some(0.0),
                disk_busy_percent: Some(0.5),
                reserved_cores_idle_percent: Some(97.0),
                active_conflicting_processes: Vec::new(),
                thermal_state: ThermalState::Nominal,
                thp_state: TransparentHugePagesState::Madvise,
            },
            recorded_args: Mutex::new(Vec::new()),
            termination: RunTermination::Exited { code: Some(0) },
            surviving_children: 0,
            biased_aa: false,
            worker_out: MockWorkerOutBehavior::MirrorOuterWall,
        }
    }

    fn with_worker_out(mut self, worker_out: MockWorkerOutBehavior) -> Self {
        self.worker_out = worker_out;
        self
    }

    fn with_termination(mut self, termination: RunTermination) -> Self {
        self.termination = termination;
        self
    }

    fn with_surviving_children(mut self, surviving_children: u32) -> Self {
        self.surviving_children = surviving_children;
        self
    }

    fn with_biased_aa(mut self) -> Self {
        self.biased_aa = true;
        self
    }
}

impl HostBackend for MockHostBackend {
    fn capabilities(&self) -> HostCapabilities {
        self.caps.clone()
    }

    fn probe(&self) -> Result<HostProbe, HostError> {
        Ok(self.probe.clone())
    }

    fn build_identity(&self, ctx: &IdentityContext) -> Result<HostIdentity, HostError> {
        Ok(HostIdentity::from_parts(
            HostSystemMetadata {
                hardware: "Hetzner CCX53".to_owned(),
                os: "Ubuntu 24.04".to_owned(),
                kernel: "6.8.0-generic".to_owned(),
                arch: "x86_64".to_owned(),
                cpu_model: "AMD EPYC-Milan".to_owned(),
                cpu_stepping: Some("1".to_owned()),
                cpu_microcode: Some("0xa0011d5".to_owned()),
                logical_cpus: 32,
                physical_memory_bytes: Some(128 * 1024 * 1024 * 1024),
                smt_enabled: Some(false),
                numa_nodes: Some(1),
                cpu_governor: Some("performance".to_owned()),
                turbo_enabled: Some(false),
                hostname: Some("ccx53-test".to_owned()),
                captured_at: Some("2026-12-10T18:00:00Z".to_owned()),
                transient_notes: std::collections::BTreeMap::new(),
            },
            self.caps.clone(),
            self.probe.thp_state,
            ctx.to_build_params(),
        ))
    }

    fn prepare_page_cache(
        &self,
        _executable: &Path,
        _mode: PageCacheMode,
    ) -> Result<(), HostError> {
        Ok(())
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "small test call index fits losslessly in f64"
    )]
    fn run_workload(&self, spec: &CommandSpec) -> Result<WorkloadRun, HostError> {
        let mut guard = self
            .recorded_args
            .lock()
            .expect("invariant: mock lock not poisoned");
        let idx = guard.len();
        guard.push(spec.args.clone());
        let (outer_wall, worker_wall_ns) = if matches!(
            self.worker_out,
            MockWorkerOutBehavior::QuietWorkerWithNoisyOuter
        ) {
            let noisy_outer = if idx.is_multiple_of(2) { 0.025 } else { 0.150 };
            let quiet_ns = if idx.is_multiple_of(2) {
                25_020_000_u64
            } else {
                24_980_000_u64
            };
            (noisy_outer, quiet_ns)
        } else {
            let wall = if self.biased_aa {
                if idx.is_multiple_of(2) { 0.050 } else { 0.090 }
            } else {
                let jitter = if idx.is_multiple_of(2) {
                    0.0005
                } else {
                    -0.0005
                };
                0.050 + jitter + ((idx % 5) as f64) * 0.0001
            };
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "positive mock wall seconds convert cleanly to integer nanoseconds"
            )]
            let wall_ns = (wall * 1_000_000_000.0).round().max(1.0) as u64;
            (wall, wall_ns)
        };
        if spec.args.first().map(String::as_str) == Some("__worker")
            && let Some(out_path) = spec
                .args
                .windows(2)
                .find_map(|pair| (pair[0] == "--out").then(|| Path::new(&pair[1])))
        {
            match &self.worker_out {
                MockWorkerOutBehavior::MirrorOuterWall
                | MockWorkerOutBehavior::QuietWorkerWithNoisyOuter => {
                    write_mock_worker_file(out_path, worker_wall_ns);
                }
                MockWorkerOutBehavior::ValidThenOmit if idx == 0 => {
                    write_mock_worker_file(out_path, worker_wall_ns);
                }
                MockWorkerOutBehavior::OmitFile | MockWorkerOutBehavior::ValidThenOmit => {}
                MockWorkerOutBehavior::RawPayload(raw) => {
                    std::fs::write(out_path, raw).expect("write raw mock worker_out");
                }
            }
        }
        Ok(WorkloadRun {
            termination: self.termination,
            usage: ProcessTreeUsage {
                wall_seconds: outer_wall,
                cpu: Metric::Measured(CpuUsage {
                    user_seconds: outer_wall * 0.8,
                    system_seconds: outer_wall * 0.1,
                }),
                peak_memory_bytes: Metric::Measured(32 * 1024 * 1024),
                ram_gb_seconds: Metric::Measured(0.03 * outer_wall),
                memory_samples: 2,
                memory_sample: MemorySample::not_applicable(),
                processes_observed: 1,
            },
            surviving_children: self.surviving_children,
        })
    }
}

fn mock_worker_output() -> WorkerOutput {
    WorkerOutput {
        family: "parse-extract".to_owned(),
        case: "dom-query-tree".to_owned(),
        units_completed: DEFAULT_AA_PROBE_SCALE,
        unit_label: "pages".to_owned(),
        counted_work: Metric::Measured(std::collections::BTreeMap::new()),
        counting_vfs: Metric::NotApplicable,
        tokio_runtime: None,
        extra: std::collections::BTreeMap::new(),
    }
}

fn write_mock_worker_file(out_path: &Path, wall_ns: u64) {
    let payload = WorkerFileOutput {
        output: mock_worker_output(),
        wall_ns,
    };
    let encoded = serde_json::to_string(&payload).expect("serialize mock WorkerFileOutput");
    std::fs::write(out_path, encoded).expect("write mock worker_out");
}

#[test]
fn builtin_calibration_preserves_safe_pre_baseline_0_defaults() {
    let cfg = load_builtin_calibration();
    assert_eq!(cfg.blocks, 5);
    assert!((cfg.rope_delta - 0.05).abs() < 1e-12);
    assert!((cfg.alpha - 0.05).abs() < 1e-12);
    assert!(!cfg.calibrated);

    let stats_cfg = PairedStatsConfig::confirmatory("foxhound");
    assert!((stats_cfg.rope_delta - cfg.rope_delta).abs() < 1e-12);
    assert!((stats_cfg.alpha - cfg.alpha).abs() < 1e-12);
}

#[test]
fn calibration_loader_rejects_invalid_blocks_below_floor() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("bad-calibration.toml");
    std::fs::write(
        &path,
        "schema_version = 1\ncalibrated = true\nsource = \"test\"\nblocks = 3\nrope_delta = 0.05\nchromium_control_rope_delta = 0.02\ncounted_work_rope_delta = 0.01\nalpha = 0.05\nadblock_callgrind_tolerance_pct = 1.0\n",
    )
    .expect("write bad toml");
    let err = load_calibration_from_path(&path).expect_err("blocks < 5 must fail closed");
    assert!(
        err.to_string().contains("blocks"),
        "unexpected error: {err}"
    );
}

#[test]
fn netem_flag_with_unshaped_network_profile_fails_closed() {
    let err = NetworkLatencyProfile::None
        .resolve_shaper_mode(true)
        .expect_err("--netem with --network-profile none must fail closed");
    assert!(err.contains("--netem"), "unexpected error: {err}");
    assert_eq!(
        NetworkLatencyProfile::Rtt100
            .resolve_shaper_mode(true)
            .expect("rtt-100 with --netem should resolve"),
        NetworkShaperMode::KernelTcNetem
    );
    assert_eq!(
        NetworkLatencyProfile::Rtt20
            .resolve_shaper_mode(false)
            .expect("rtt-20 without --netem should use userspace shaper"),
        NetworkShaperMode::ProvingGroundUserSpace
    );
}

#[test]
fn host_session_fails_closed_when_netem_requested_without_kernel_support() {
    let backend = MockHostBackend::quiet_linux(false);
    let dir = tempfile::tempdir().expect("tempdir");
    let lock_path = dir.path().join("host.lock");
    let Err(err) = open_host_session(
        &HostSessionParams {
            lock_label: "compare-netem-test",
            execution_class: ExecutionClass::StrictExclusive,
            allow_invalidated_artifact: false,
            requires_timed_gate: true,
            lock_already_held: false,
            page_cache: PageCacheMode::Unchanged,
            network_shaper: NetworkShaperMode::KernelTcNetem,
            quiet_cores: &[],
            lock_path: Some(&lock_path),
            build_profile: "release",
            reproduction_command: "goodfetch-bench compare --netem --network-profile rtt-100",
        },
        &backend,
    ) else {
        panic!("missing tc netem must fail closed with UnsupportedOnOs");
    };

    let msg = err.to_string();
    assert!(
        msg.contains(HostFailureStatus::UnsupportedOnOs.code()),
        "expected unsupported_on_os, got: {msg}"
    );
}

#[test]
fn host_session_allows_nested_held_lock_while_rejecting_external_contention() {
    let backend = MockHostBackend::quiet_linux(true);
    let dir = tempfile::tempdir().expect("tempdir");
    let lock_path = dir.path().join("shared.lock");

    let _outer = open_host_session(
        &HostSessionParams {
            lock_label: "baseline-0",
            execution_class: ExecutionClass::StrictExclusive,
            allow_invalidated_artifact: false,
            requires_timed_gate: true,
            lock_already_held: false,
            page_cache: PageCacheMode::Unchanged,
            network_shaper: NetworkShaperMode::KernelTcNetem,
            quiet_cores: &[],
            lock_path: Some(&lock_path),
            build_profile: "release",
            reproduction_command: "just bench baseline-0",
        },
        &backend,
    )
    .expect("outer baseline-0 session should acquire lock");

    let nested = open_host_session(
        &HostSessionParams {
            lock_label: "compare",
            execution_class: ExecutionClass::StrictExclusive,
            allow_invalidated_artifact: false,
            requires_timed_gate: true,
            lock_already_held: true,
            page_cache: PageCacheMode::Unchanged,
            network_shaper: NetworkShaperMode::KernelTcNetem,
            quiet_cores: &[],
            lock_path: Some(&lock_path),
            build_profile: "release",
            reproduction_command: "just bench compare --netem --network-profile rtt-100",
        },
        &backend,
    )
    .expect("nested sub-campaign with lock_already_held=true must not self-contend");
    assert_eq!(
        nested.host_identity.network_shaper_mode,
        NetworkShaperMode::KernelTcNetem
    );

    let Err(contended) = open_host_session(
        &HostSessionParams {
            lock_label: "competing-process",
            execution_class: ExecutionClass::StrictExclusive,
            allow_invalidated_artifact: false,
            requires_timed_gate: true,
            lock_already_held: false,
            page_cache: PageCacheMode::Unchanged,
            network_shaper: NetworkShaperMode::None,
            quiet_cores: &[],
            lock_path: Some(&lock_path),
            build_profile: "release",
            reproduction_command: "just bench compare",
        },
        &backend,
    ) else {
        panic!("external caller without lock_already_held must fail closed with HostLockHeld");
    };
    assert!(
        contended.to_string().contains("lock"),
        "expected lock contention error, got: {contended}"
    );
}

#[test]
fn proving_ground_serve_args_wire_netem_and_userspace_shaper_profiles() {
    let unshaped = build_serve_command_args(
        4144,
        "127.0.0.1:0",
        NetworkLatencyProfile::None,
        NetworkShaperMode::None,
    );
    assert!(
        unshaped
            .windows(2)
            .any(|w| w == ["--network-profile", "none"])
    );
    assert!(!unshaped.iter().any(|a| a == "--shaper"));

    let netem_100 = build_serve_command_args(
        4144,
        "127.0.0.1:0",
        NetworkLatencyProfile::Rtt100,
        NetworkShaperMode::KernelTcNetem,
    );
    assert!(
        netem_100
            .windows(2)
            .any(|w| w == ["--network-profile", "rtt-100"])
    );
    assert!(netem_100.windows(2).any(|w| w == ["--shaper", "netem"]));

    let proxy_300 = build_serve_command_args(
        4144,
        "127.0.0.1:0",
        NetworkLatencyProfile::Rtt300,
        NetworkShaperMode::ProvingGroundUserSpace,
    );
    assert!(
        proxy_300
            .windows(2)
            .any(|w| w == ["--network-profile", "rtt-300"])
    );
    assert!(proxy_300.windows(2).any(|w| w == ["--shaper", "proxy"]));
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end calibrate-aa dry-run test verifies pre-check, 0/299 Standing A/A, variance, fixed D1 ROPE/MDE, self-check, and config round-trip together"
)]
fn calibrate_aa_dry_run_captures_precheck_variance_and_writes_valid_config() {
    let backend = MockHostBackend::quiet_linux(true);
    let dir = tempfile::tempdir().expect("tempdir");
    let lock_path = dir.path().join("cal.lock");
    let cfg_path = dir.path().join("calibration.toml");
    let json_path = dir.path().join("calibrate-aa.json");

    let req = CalibrateAaRequest {
        blocks: DEFAULT_AA_BLOCKS,
        alpha: 0.05,
        seed: 4178,
        probe_brick: DEFAULT_AA_PROBE_BRICK.to_owned(),
        compare_binaries: Vec::new(),
        dry_run: true,
        allow_dev_slot: false,
        allow_invalidated_artifact: false,
        quiet_cores: vec![0, 1, 2, 3],
        lock_path: Some(lock_path),
        write_config: None,
        json_out: Some(json_path.clone()),
        reproduction_command: "just bench calibrate-aa --dry-run".to_owned(),
    };

    let report = run_calibrate_aa_with_backend(&req, &backend).expect("calibrate-aa dry-run");
    assert_eq!(report.schema_version, CALIBRATE_REPORT_SCHEMA_VERSION);
    assert!(report.dry_run);
    assert!(!report.publishable, "dry-run must never be publishable");

    // Platform pre-check completeness.
    assert!(report.precheck.psi_cpu_some_avg10.is_some());
    assert!(report.precheck.psi_memory_some_avg10.is_some());
    assert!(report.precheck.psi_io_some_avg10.is_some());
    assert!(report.precheck.server_cpu_headroom_percent.is_some());
    assert!(matches!(
        report.precheck.cgroup_v2,
        OptionalCapabilityState::Available { .. }
    ));
    assert!(matches!(
        report.precheck.tc_netem,
        OptionalCapabilityState::Available { .. }
    ));
    assert!(matches!(
        report.precheck.valgrind,
        OptionalCapabilityState::Available { .. }
    ));
    assert!(matches!(
        report.precheck.samply,
        OptionalCapabilityState::Available { .. }
    ));
    assert!(matches!(
        report.precheck.perf_event_paranoid,
        OptionalCapabilityState::Available { .. }
    ));
    let cores = report
        .precheck
        .allowed_cpus
        .as_ref()
        .expect("disjoint core assignment should be planned");
    assert_ne!(cores.proving_ground_cores, Vec::<u32>::new());
    assert_ne!(cores.tool_cores, Vec::<u32>::new());
    assert!(
        cores
            .proving_ground_cores
            .iter()
            .all(|c| !cores.tool_cores.contains(c)),
        "proving ground and tool cores must be disjoint"
    );

    // Intra-binary A/A (B = 15, 0/299 calibration target on production Standing pipeline).
    assert_eq!(report.intra_binary_aa.blocks, 15);
    assert_eq!(
        report.intra_binary_aa.replicates_tested,
        AA_CALIBRATION_REPLICATES
    );
    assert!(
        (report.intra_binary_aa.rope_delta - ROPE_DELTA_THROUGHPUT_MEMORY_COST).abs() < 1e-12,
        "A/A Standing evaluator must use fixed ±5% D1 ROPE, got {}",
        report.intra_binary_aa.rope_delta
    );
    assert_eq!(
        report.intra_binary_aa.observed_standing,
        StandingVerdict::Equivalent
    );
    assert_eq!(report.intra_binary_aa.false_positives, 0);
    assert!(
        report.intra_binary_aa.false_positive_rate_within_alpha,
        "empirical false-positive rate {} exceeded alpha {}",
        report.intra_binary_aa.empirical_false_positive_rate, report.intra_binary_aa.alpha
    );
    assert!(report.intra_binary_aa.zero_false_positives_target_met);
    assert_eq!(report.intra_binary_aa.invalidated_host_blocks, 0);

    // Variance decomposition & class comparison.
    assert_eq!(
        report.variance.envp_padding_bytes,
        ENVP_PADDING_SIZES_BYTES.to_vec()
    );
    assert!(report.variance.sigma_exec >= 0.0);
    assert!(matches!(report.variance.sigma_build, Metric::Measured(v) if v >= 0.0));
    assert!(report.variance.sigma_env >= 0.0);
    assert!(report.variance.sigma_total >= report.variance.sigma_exec);
    assert_eq!(
        report.class_comparison.dev_isolated_quiet_cores,
        vec![0, 1, 2, 3]
    );
    assert!(report.class_comparison.dev_to_strict_ratio > 0.0);

    // Fixed D1 ROPE margins & MDE reporting.
    assert!((report.derived_params.rope_delta - ROPE_DELTA_THROUGHPUT_MEMORY_COST).abs() < 1e-12);
    assert!(report.derived_params.minimum_detectable_effect_log > 0.0);
    assert!(report.derived_params.minimum_detectable_effect_pct > 0.0);
    assert!((report.derived_config.rope_delta - ROPE_DELTA_THROUGHPUT_MEMORY_COST).abs() < 1e-12);
    assert!(
        (report.derived_config.chromium_control_rope_delta - ROPE_DELTA_CHROMIUM_CONTROL).abs()
            < 1e-12
    );
    assert!(
        (report.derived_config.counted_work_rope_delta - ROPE_DELTA_COUNTED_WORK).abs() < 1e-12
    );

    // Self-check on dry-run stays uncalibrated (`calibrated = false`); live strict-exclusive
    // with 2 distinct compare binaries persists a valid `calibrated = true` config.
    assert!(
        report.self_check.passed,
        "self-check failures: {:?}",
        report.self_check.failures
    );
    assert!(!report.derived_config.calibrated);
    assert!(report.derived_config.blocks >= MIN_CALIBRATED_BLOCKS);
    assert!(json_path.is_file());

    let bin_a = dir.path().join("cal-bin-a");
    let bin_b = dir.path().join("cal-bin-b");
    std::fs::write(&bin_a, b"a").expect("write cal-bin-a");
    std::fs::write(&bin_b, b"b").expect("write cal-bin-b");
    let live_report = run_calibrate_aa_with_backend(
        &CalibrateAaRequest {
            blocks: DEFAULT_AA_BLOCKS,
            alpha: 0.05,
            seed: 4178,
            probe_brick: DEFAULT_AA_PROBE_BRICK.to_owned(),
            compare_binaries: vec![bin_a, bin_b],
            dry_run: false,
            allow_dev_slot: false,
            allow_invalidated_artifact: false,
            quiet_cores: vec![0, 1, 2, 3],
            lock_path: Some(dir.path().join("cal-live.lock")),
            write_config: Some(cfg_path.clone()),
            json_out: None,
            reproduction_command: "just bench calibrate-aa --write-config calibration.toml"
                .to_owned(),
        },
        &backend,
    )
    .expect("live strict-exclusive calibrate-aa writes valid calibrated config");
    assert!(live_report.self_check.passed);
    assert!(live_report.derived_config.calibrated);
    let reloaded = load_calibration_from_path(&cfg_path).expect("reload written calibration.toml");
    assert_eq!(reloaded, live_report.derived_config);
    assert!(reloaded.calibrated);
}

#[test]
fn calibrate_aa_live_probe_uses_worker_brick_and_standing_pipeline() {
    // Live strict-exclusive calibrate-aa with two distinct compare binaries invokes
    // `__worker --brick <probe_brick>`, measures `sigma_build`, and validates 0/299 on Standing.
    let backend = MockHostBackend::quiet_linux(true);
    let dir = tempfile::tempdir().expect("tempdir");
    let bin_a = dir.path().join("goodfetch-bench-a");
    let bin_b = dir.path().join("goodfetch-bench-b");
    std::fs::write(&bin_a, b"bin-a").expect("write mock bin-a");
    std::fs::write(&bin_b, b"bin-b").expect("write mock bin-b");

    let req = CalibrateAaRequest {
        blocks: 15,
        alpha: 0.05,
        seed: 4178,
        probe_brick: DEFAULT_AA_PROBE_BRICK.to_owned(),
        compare_binaries: vec![bin_a, bin_b],
        dry_run: false,
        lock_path: Some(dir.path().join("live-cal.lock")),
        ..CalibrateAaRequest::default()
    };
    let report = run_calibrate_aa_with_backend(&req, &backend).expect("mock live calibrate-aa");
    assert!(report.publishable);
    assert_eq!(report.variance.builds_compared, 2);
    assert!(matches!(report.variance.sigma_build, Metric::Measured(v) if v >= 0.0));
    assert_eq!(
        report.intra_binary_aa.replicates_tested,
        AA_CALIBRATION_REPLICATES
    );
    assert_eq!(report.intra_binary_aa.false_positives, 0);
    let recorded = backend
        .recorded_args
        .lock()
        .expect("invariant: mock lock not poisoned");
    assert_ne!(*recorded, Vec::<Vec<String>>::new());
    assert!(
        recorded.iter().all(|args| args
            .windows(2)
            .any(|w| w == ["--brick", DEFAULT_AA_PROBE_BRICK])),
        "every live A/A probe must run the real Layer 1 worker brick, got: {recorded:?}"
    );
}

#[test]
fn calibrate_aa_rejects_missing_or_duplicate_compare_binaries_for_publishable_runs() {
    let backend = MockHostBackend::quiet_linux(true);
    let dir = tempfile::tempdir().expect("tempdir");
    let single_bin = dir.path().join("goodfetch-bench-only");
    std::fs::write(&single_bin, b"single").expect("write single mock bin");

    // 0 compare binaries on publishable strict-exclusive run fails closed.
    let err_none = run_calibrate_aa_with_backend(
        &CalibrateAaRequest {
            blocks: 15,
            compare_binaries: Vec::new(),
            dry_run: false,
            lock_path: Some(dir.path().join("none.lock")),
            ..CalibrateAaRequest::default()
        },
        &backend,
    )
    .expect_err("strict-exclusive live calibrate-aa without --compare-binary must fail closed");
    assert!(
        err_none.to_string().contains("--compare-binary"),
        "unexpected error: {err_none}"
    );

    // 2 identical (duplicate) compare binaries also fail closed.
    let err_dup = run_calibrate_aa_with_backend(
        &CalibrateAaRequest {
            blocks: 15,
            compare_binaries: vec![single_bin.clone(), single_bin],
            dry_run: false,
            lock_path: Some(dir.path().join("dup.lock")),
            ..CalibrateAaRequest::default()
        },
        &backend,
    )
    .expect_err("duplicate --compare-binary paths must fail closed");
    assert!(
        err_dup.to_string().contains("--compare-binary"),
        "unexpected error: {err_dup}"
    );

    // Non-publishable dev-isolated single-binary run succeeds with sigma_build = Metric::Missing.
    let dev_report = run_calibrate_aa_with_backend(
        &CalibrateAaRequest {
            blocks: 15,
            compare_binaries: Vec::new(),
            dry_run: false,
            allow_dev_slot: true,
            lock_path: Some(dir.path().join("dev.lock")),
            ..CalibrateAaRequest::default()
        },
        &backend,
    )
    .expect("dev-isolated single-binary calibrate-aa should succeed non-publishably");
    assert!(!dev_report.publishable);
    assert!(!dev_report.derived_config.calibrated);
    assert_eq!(dev_report.variance.builds_compared, 1);
    assert!(
        matches!(
            dev_report.variance.sigma_build,
            Metric::Missing(MissingReason::SourceUnavailable { .. })
        ),
        "single-binary dev run must record sigma_build as Metric::Missing, got {:?}",
        dev_report.variance.sigma_build
    );
}

#[test]
fn variance_decomposition_separates_exec_build_and_env_components() {
    let intra = vec![0.01, -0.01, 0.02, -0.02, 0.005, -0.005];
    let builds = vec![0.0, 0.03, -0.03];
    let envs = vec![0.0, 0.004, -0.004];
    let var = decompose_variance(&intra, &builds, &envs);
    assert!(var.sigma_exec > 0.0);
    let sigma_build = var
        .sigma_build
        .copied_value()
        .expect("3 distinct builds must produce measured sigma_build");
    assert!(sigma_build > var.sigma_env);
    let rss = (var.sigma_exec.powi(2) + sigma_build.powi(2) + var.sigma_env.powi(2)).sqrt();
    assert!((var.sigma_total - rss).abs() < 1e-12);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end Baseline 0 dry-run test verifies plan, self-check, release-gate, archive, checkpoint, reproduction command, and Innovation Brief together"
)]
fn baseline_0_dry_run_orchestrates_layers_release_gate_archive_checkpoint_and_brief() {
    let backend = MockHostBackend::quiet_linux(true);
    let dir = tempfile::tempdir().expect("tempdir");
    let lock_path = dir.path().join("b0.lock");
    let archive_dir = dir.path().join("private-archive");
    let checkpoint_path = dir.path().join("perf-checkpoints.jsonl");
    let brief_path = dir.path().join("innovation-brief.md");
    let json_path = dir.path().join("baseline-0.json");

    let req = Baseline0Request {
        candidate_version: "0.1.0-baseline0".to_owned(),
        commit: None,
        calibration_config: None,
        dry_run: true,
        allow_dev_slot: false,
        allow_userspace_shaper: false,
        lock_path: Some(lock_path),
        archive_dir: Some(archive_dir.clone()),
        checkpoint_out: None,
        brief_out: Some(brief_path.clone()),
        json_out: Some(json_path.clone()),
        reproduction_command: "just bench baseline-0 --dry-run".to_owned(),
        ..Baseline0Request::default()
    };

    let report = run_baseline_0_with_backend(&req, &backend).expect("baseline-0 dry-run");
    assert_eq!(report.schema_version, BASELINE_0_REPORT_SCHEMA_VERSION);
    assert!(report.dry_run);
    assert!(!report.publishable, "dry-run must never be publishable");
    assert_ne!(
        report.commit, "0000000000000000000000000000000000000000",
        "commit: None must resolve HEAD rather than hardcoding zeros"
    );

    // Layers 1-3 plan completeness.
    assert_eq!(report.plan.layer1_families, baseline_0_layer1_families());
    assert_eq!(report.plan.layer1_families.len(), 9);
    assert_eq!(
        report.plan.layer1_brick_count + report.plan.layer1_opt_in_scale_brick_count,
        all_bricks().len()
    );
    assert_eq!(
        report.plan.layer3_scenarios,
        BASELINE_0_LAYER3_SCENARIOS
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        report.plan.layer2_foxhound_features,
        BASELINE_0_FOXHOUND_ABLATION_FEATURES
    );
    assert_eq!(
        report.plan.layer2_collie_controls,
        BASELINE_0_COLLIE_ABLATION_CONTROLS
    );
    assert_eq!(
        report.plan.layer2_collie_pages,
        vec!["/plain".to_owned(), "/ads".to_owned()]
    );
    assert_eq!(
        report.plan.layer2_extraction_templates,
        BASELINE_0_EXTRACTION_TEMPLATES
    );
    assert_eq!(report.plan.layer2_open_loop_targets.len(), 5);
    assert_eq!(report.plan.layer3_axes.len(), 3);
    assert_eq!(
        report.plan.layer3_network_profiles,
        NetworkLatencyProfile::BASELINE_0_PROFILES.to_vec()
    );
    assert_eq!(report.plan.network_shaper, NetworkShaperMode::KernelTcNetem);

    // Self-checks & release-gate baseline_established.
    assert!(
        report.self_check.passed,
        "baseline-0 self-check failures: {:?}",
        report.self_check.failures
    );
    assert_eq!(report.release_gate.decision, ReleaseGateDecisionKind::Pass);
    let established = report
        .release_gate
        .baseline_established
        .as_ref()
        .expect("release-gate must emit non-empty baseline_established");
    assert!(established.verified_cells >= 2);
    assert!(established.products.contains(&"foxhound".to_owned()));
    assert!(established.products.contains(&"collie".to_owned()));

    // #4180 Private archive bundle.
    let archive = report.archive.as_ref().expect("archive bundle written");
    assert!(!archive.public_claims_on_main);
    assert!(archive.trials_ndjson.is_file());
    assert!(archive.calibration_toml.is_file());
    assert!(archive.host_identity_json.is_file());
    assert!(archive.host_identity_md.is_file());
    assert!(archive.report_md.is_file());
    assert!(archive.innovation_brief_md.is_file());
    assert!(archive.manifest_json.is_file());

    // #4180 / #4448: dry-run never emits a milestone checkpoint; test the
    // publishable checkpoint writer & xtask HostFingerprint::detect parity directly.
    assert!(report.checkpoint.is_none());
    let archived_trials_raw =
        std::fs::read_to_string(&archive.trials_ndjson).expect("read archived trials.ndjson");
    let archived_trials = parse_ndjson(&archived_trials_raw).expect("parse archived trials");
    let archived_views =
        build_views(&archived_trials, &ComputeRateCard::default_public()).expect("build views");
    let extracted_metrics =
        extract_checkpoint_metrics(&archived_views).expect("extract scoped checkpoint metrics");
    // 2 products (foxhound, collie) x 4 RTT profiles = 8 distinct metric keys (zero overwrites).
    assert_eq!(extracted_metrics.len(), 8);
    let _ = emit_edivisive_checkpoint(
        &checkpoint_path,
        &report.commit,
        &report.host,
        &default_workspace_root(),
        extracted_metrics,
        true,
    )
    .expect("publishable checkpoint write");
    let ckpt_raw = std::fs::read_to_string(&checkpoint_path).expect("read checkpoint jsonl");
    let lines: Vec<&str> = ckpt_raw.lines().collect();
    assert_eq!(lines.len(), 1);
    let parsed_ckpt: EDivisiveCheckpoint =
        serde_json::from_str(lines[0]).expect("parse E-Divisive checkpoint JSONL");
    assert_eq!(
        parsed_ckpt.schema_version,
        EDIVISIVE_CHECKPOINT_SCHEMA_VERSION
    );
    assert_eq!(parsed_ckpt.commit, report.commit);
    assert_eq!(parsed_ckpt.kind, EDivisiveCheckpointKind::Milestone);
    assert_eq!(parsed_ckpt.metrics.len(), 8);
    assert!(
        parsed_ckpt.fingerprint.rustc_version.starts_with("rustc "),
        "fingerprint rustc_version should match `rustc --version`, got `{}`",
        parsed_ckpt.fingerprint.rustc_version
    );
    let expected_ci_digest = detect_ci_image_digest(&default_workspace_root());
    assert_eq!(parsed_ckpt.fingerprint.ci_image_digest, expected_ci_digest);
    assert!(
        expected_ci_digest == "none" || expected_ci_digest.starts_with("goodfetch-ci:"),
        "unexpected ci_image_digest format: {expected_ci_digest}"
    );

    // #4180 Verbatim reproduction command extraction & smoke validation.
    let extracted_cmd = extract_reproduction_command(&report.report_markdown)
        .expect("reproduction command embedded in report.md");
    assert_eq!(extracted_cmd, report.smoke_reproduction_command);
    let tokens = parse_smoke_reproduction_command(&extracted_cmd)
        .expect("valid Layer 1 smoke reproduction command");
    assert_eq!(tokens[0], "just");
    assert_eq!(tokens[1], "bench");
    assert_eq!(tokens[2], "micro");

    // #4180 Innovation Brief ranking.
    assert!(brief_path.is_file());
    assert!(report.innovation_brief.ranked_bottlenecks.len() >= 2);
    assert_eq!(report.innovation_brief.ranked_bottlenecks[0].rank, 1);
    assert!(report.innovation_brief.markdown.contains("CPU·s"));
    assert!(report.innovation_brief.markdown.contains("RAM·GB·s"));
    assert!(
        report
            .innovation_brief
            .markdown
            .contains("$/1,000 verified")
    );
    assert!(report.innovation_brief.markdown.contains("On-CPU %"));
    assert!(report.innovation_brief.markdown.contains("Off-CPU %"));

    // Self-check must fail closed when a strict-exclusive trial is invalidated or fails oracle.
    let ndjson_raw = std::fs::read_to_string(&archive.trials_ndjson).expect("read trials.ndjson");
    let mut poisoned = parse_ndjson(&ndjson_raw).expect("parse archived ndjson");
    poisoned[0].invalidation = InvalidationState::InvalidatedHost {
        reason: "cpu busy".to_owned(),
    };
    poisoned[0].same_work_ok = false;
    poisoned[0].oracle_ok = false;
    let bad_check = run_baseline_0_self_checks(
        &poisoned,
        &report.release_gate,
        ExecutionClass::StrictExclusive,
    );
    assert!(!bad_check.passed);
    assert!(!bad_check.zero_invalidated_host_blocks);
    assert!(!bad_check.all_same_work_ok);
    assert!(!bad_check.all_oracle_ok);

    assert!(json_path.is_file());
}

#[test]
fn baseline_0_fails_closed_when_tc_netem_unavailable_and_userspace_not_allowed() {
    let backend = MockHostBackend::quiet_linux(false);
    let dir = tempfile::tempdir().expect("tempdir");
    let req = Baseline0Request {
        dry_run: true,
        allow_userspace_shaper: false,
        lock_path: Some(dir.path().join("b0-netem.lock")),
        ..Baseline0Request::default()
    };
    let err = run_baseline_0_with_backend(&req, &backend)
        .expect_err("baseline-0 must fail closed without kernel tc netem");
    assert!(
        err.to_string()
            .contains(HostFailureStatus::UnsupportedOnOs.code()),
        "expected unsupported_on_os, got: {err}"
    );
}

#[test]
fn calibrate_aa_default_brick_resolves_and_unknown_brick_rejected_before_probes() {
    assert_eq!(DEFAULT_AA_PROBE_BRICK, "parse-extract/dom-query-tree");
    let resolved = resolve_target(DEFAULT_AA_PROBE_BRICK)
        .expect("default A/A probe brick must resolve to a registered Layer 1 brick");
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].id(), "parse-extract/dom-query-tree");

    let backend = MockHostBackend::quiet_linux(true);
    let dir = tempfile::tempdir().expect("tempdir");
    let bin_a = dir.path().join("goodfetch-bench-a");
    let bin_b = dir.path().join("goodfetch-bench-b");
    std::fs::write(&bin_a, b"bin-a").expect("write bin-a");
    std::fs::write(&bin_b, b"bin-b").expect("write bin-b");

    // Nonexistent legacy brick must be rejected before launching any worker probes.
    let err_unknown = run_calibrate_aa_with_backend(
        &CalibrateAaRequest {
            blocks: 15,
            probe_brick: "html/dom-parse".to_owned(),
            compare_binaries: vec![bin_a.clone(), bin_b.clone()],
            dry_run: false,
            lock_path: Some(dir.path().join("unknown-brick.lock")),
            ..CalibrateAaRequest::default()
        },
        &backend,
    )
    .expect_err("unknown probe brick must fail closed upfront");
    assert!(
        err_unknown.to_string().contains("html/dom-parse"),
        "unexpected error: {err_unknown}"
    );

    // Whole-family selector matching multiple bricks must also fail upfront.
    let err_family = run_calibrate_aa_with_backend(
        &CalibrateAaRequest {
            blocks: 15,
            probe_brick: "parse-extract".to_owned(),
            compare_binaries: vec![bin_a, bin_b],
            dry_run: false,
            lock_path: Some(dir.path().join("family-brick.lock")),
            ..CalibrateAaRequest::default()
        },
        &backend,
    )
    .expect_err("ambiguous family selector must fail closed upfront");
    assert!(
        err_family.to_string().contains("parse-extract"),
        "unexpected error: {err_family}"
    );

    let recorded = backend
        .recorded_args
        .lock()
        .expect("invariant: mock lock not poisoned");
    assert!(
        recorded.is_empty(),
        "no worker probes may run after upfront brick validation fails, got {recorded:?}"
    );
}

#[test]
fn calibrate_aa_probe_fails_closed_on_nonzero_exit_signal_timeout_or_surviving_children() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin_a = dir.path().join("goodfetch-bench-a");
    let bin_b = dir.path().join("goodfetch-bench-b");
    std::fs::write(&bin_a, b"bin-a").expect("write bin-a");
    std::fs::write(&bin_b, b"bin-b").expect("write bin-b");

    for (label, backend, expected_substr) in [
        (
            "exit_code_2",
            MockHostBackend::quiet_linux(true)
                .with_termination(RunTermination::Exited { code: Some(2) }),
            "2",
        ),
        (
            "signal",
            MockHostBackend::quiet_linux(true)
                .with_termination(RunTermination::Exited { code: None }),
            "signal",
        ),
        (
            "timeout",
            MockHostBackend::quiet_linux(true).with_termination(RunTermination::TimedOut),
            "timed out",
        ),
        (
            "cancelled",
            MockHostBackend::quiet_linux(true).with_termination(RunTermination::Cancelled),
            "cancelled",
        ),
        (
            "surviving_children",
            MockHostBackend::quiet_linux(true).with_surviving_children(2),
            "surviving",
        ),
    ] {
        let err = run_calibrate_aa_with_backend(
            &CalibrateAaRequest {
                blocks: 15,
                probe_brick: DEFAULT_AA_PROBE_BRICK.to_owned(),
                compare_binaries: vec![bin_a.clone(), bin_b.clone()],
                dry_run: false,
                lock_path: Some(dir.path().join(format!("{label}.lock"))),
                ..CalibrateAaRequest::default()
            },
            &backend,
        )
        .expect_err("abnormal worker termination must fail closed");
        assert!(
            err.to_string().contains(expected_substr),
            "case `{label}` expected `{expected_substr}` in error: {err}"
        );
    }
}

#[test]
fn calibrate_aa_refuses_calibrated_true_and_write_config_when_self_checks_fail() {
    let backend = MockHostBackend::quiet_linux(true).with_biased_aa();
    let dir = tempfile::tempdir().expect("tempdir");
    let bin_a = dir.path().join("goodfetch-bench-a");
    let bin_b = dir.path().join("goodfetch-bench-b");
    std::fs::write(&bin_a, b"bin-a").expect("write bin-a");
    std::fs::write(&bin_b, b"bin-b").expect("write bin-b");
    let cfg_path = dir.path().join("should-not-exist.toml");
    let json_path = dir.path().join("failed-report.json");

    // Without --write-config: returns report with self_check.passed = false and calibrated = false.
    let report = run_calibrate_aa_with_backend(
        &CalibrateAaRequest {
            blocks: 15,
            probe_brick: DEFAULT_AA_PROBE_BRICK.to_owned(),
            compare_binaries: vec![bin_a.clone(), bin_b.clone()],
            dry_run: false,
            lock_path: Some(dir.path().join("biased-nowrite.lock")),
            ..CalibrateAaRequest::default()
        },
        &backend,
    )
    .expect("biased run without --write-config returns diagnostic report");
    assert!(!report.self_check.passed);
    assert!(
        !report.derived_config.calibrated,
        "derived_config.calibrated must be false whenever self-checks fail"
    );
    assert!(!report.publishable);

    // With --write-config: fails closed and refuses to persist any calibration.toml.
    let err = run_calibrate_aa_with_backend(
        &CalibrateAaRequest {
            blocks: 15,
            probe_brick: DEFAULT_AA_PROBE_BRICK.to_owned(),
            compare_binaries: vec![bin_a, bin_b],
            dry_run: false,
            lock_path: Some(dir.path().join("biased-write.lock")),
            write_config: Some(cfg_path.clone()),
            json_out: Some(json_path.clone()),
            ..CalibrateAaRequest::default()
        },
        &backend,
    )
    .expect_err("--write-config must fail closed when self-checks fail");
    assert!(
        err.to_string().contains("--write-config"),
        "unexpected error: {err}"
    );
    assert!(
        !cfg_path.exists(),
        "failed self-check must never write calibration.toml"
    );
    assert!(
        json_path.is_file(),
        "diagnostic JSON report should still be written on failed self-check"
    );

    // Dry-run and dev-isolated must also refuse --write-config.
    let quiet_backend = MockHostBackend::quiet_linux(true);
    let dry_cfg = dir.path().join("dry-run.toml");
    let err_dry = run_calibrate_aa_with_backend(
        &CalibrateAaRequest {
            blocks: 15,
            dry_run: true,
            lock_path: Some(dir.path().join("dry-write.lock")),
            write_config: Some(dry_cfg.clone()),
            ..CalibrateAaRequest::default()
        },
        &quiet_backend,
    )
    .expect_err("dry-run must refuse --write-config");
    assert!(err_dry.to_string().contains("--write-config"), "{err_dry}");
    assert!(!dry_cfg.exists());

    let dev_cfg = dir.path().join("dev-slot.toml");
    let err_dev = run_calibrate_aa_with_backend(
        &CalibrateAaRequest {
            blocks: 15,
            allow_dev_slot: true,
            dry_run: false,
            lock_path: Some(dir.path().join("dev-write.lock")),
            write_config: Some(dev_cfg.clone()),
            ..CalibrateAaRequest::default()
        },
        &quiet_backend,
    )
    .expect_err("dev-isolated must refuse --write-config");
    assert!(err_dev.to_string().contains("--write-config"), "{err_dev}");
    assert!(!dev_cfg.exists());
}

#[test]
fn baseline_0_layer1_families_smoke_command_and_innovation_brief_contract() {
    let backend = MockHostBackend::quiet_linux(true);
    let dir = tempfile::tempdir().expect("tempdir");
    let req = Baseline0Request {
        dry_run: true,
        lock_path: Some(dir.path().join("b0-contract.lock")),
        ..Baseline0Request::default()
    };
    let report = run_baseline_0_with_backend(&req, &backend).expect("baseline-0 dry-run");

    // 1. All 9 Layer 1 families resolve cleanly via resolve_target and match scheduled brick count.
    assert_eq!(
        report.plan.layer1_families,
        vec![
            "synthetic",
            "http-fetch",
            "parse-extract",
            "frontier",
            "storage-sqlite",
            "memory",
            "politeness",
            "ipc-runtime",
            "browser-cdp",
        ],
        "Baseline-0 Layer 1 families must derive from all_bricks() in registration order"
    );
    let mut resolved_brick_total = 0usize;
    for family in &report.plan.layer1_families {
        let matched = resolve_target(family)
            .unwrap_or_else(|err| panic!("planned family `{family}` must resolve: {err}"));
        assert!(
            !matched.is_empty(),
            "planned family `{family}` must match at least one non-opt-in brick"
        );
        resolved_brick_total += matched.len();
    }
    assert_eq!(
        report.plan.layer1_brick_count, resolved_brick_total,
        "layer1_brick_count must equal scheduled non-opt-in bricks"
    );
    let expected_opt_in = all_bricks().iter().filter(|b| b.opt_in_scale).count();
    assert!(
        expected_opt_in >= 1,
        "registry includes at least one opt_in_scale brick (frontier/spill-10m)"
    );
    assert_eq!(
        report.plan.layer1_opt_in_scale_brick_count, expected_opt_in,
        "opt_in_scale bricks must be explicitly accounted for"
    );
    assert_eq!(
        report.plan.layer1_brick_count + report.plan.layer1_opt_in_scale_brick_count,
        all_bricks().len()
    );

    // 2. Collie's required "browser" scenario and Foxhound's "raw" scenario are scheduled.
    let required = baseline_0_required_families();
    assert_eq!(
        required.get("collie").map(Vec::as_slice),
        Some(["browser".to_owned()].as_slice())
    );
    let cmp_req = build_baseline_0_layer3_compare_request(
        &req,
        &report.plan,
        NetworkLatencyProfile::Rtt0,
        dir.path().join("layer3-rtt0.ndjson"),
    );
    assert!(
        !cmp_req.scenarios.is_empty(),
        "Baseline-0 Layer 3 compare request must pass explicit scenarios instead of empty default"
    );
    for (product, families) in &required {
        for family in families {
            assert!(
                cmp_req.scenarios.contains(family),
                "required scenario `{family}` for `{product}` must be present in scheduled scenarios {:?}",
                cmp_req.scenarios
            );
        }
    }

    // 3. Unit-mixing roi_score must be absent from Innovation Brief outputs.
    let brief_json =
        serde_json::to_string(&report.innovation_brief).expect("serialize innovation brief");
    assert!(
        !brief_json.contains("roi_score"),
        "Innovation Brief must not emit unit-mixing roi_score: {brief_json}"
    );
    assert!(report.innovation_brief.ranked_bottlenecks.len() >= 2);
    for window in report.innovation_brief.ranked_bottlenecks.windows(2) {
        assert!(
            window[0].compute_density_usd_per_1k >= window[1].compute_density_usd_per_1k,
            "Innovation Brief rows must be ordered honestly by single-unit $/1k verified cost"
        );
    }

    // 4. Embedded smoke_reproduction_command must resolve to parse-extract/dom-query-tree.
    assert_eq!(
        report.smoke_reproduction_command,
        BASELINE_0_SMOKE_REPRODUCTION_COMMAND
    );
    let extracted_cmd = extract_reproduction_command(&report.report_markdown)
        .expect("reproduction command embedded in report.md");
    assert_eq!(extracted_cmd, report.smoke_reproduction_command);
    let tokens =
        parse_smoke_reproduction_command(&extracted_cmd).expect("valid smoke reproduction command");
    assert_eq!(tokens[3], "parse-extract/dom-query-tree");
    let resolved = resolve_target(&tokens[3]).expect("smoke brick must resolve");
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].id(), "parse-extract/dom-query-tree");
}

#[test]
fn baseline_0_refuses_milestone_checkpoint_on_dry_run_and_non_publishable_runs() {
    let backend = MockHostBackend::quiet_linux(true);
    let dir = tempfile::tempdir().expect("tempdir");

    // Dry-run + --checkpoint-out must fail closed and never create a milestone checkpoint.
    let dry_ckpt = dir.path().join("dry-run-checkpoint.jsonl");
    let err_dry = run_baseline_0_with_backend(
        &Baseline0Request {
            dry_run: true,
            allow_dev_slot: false,
            lock_path: Some(dir.path().join("b0-dry-ckpt.lock")),
            checkpoint_out: Some(dry_ckpt.clone()),
            ..Baseline0Request::default()
        },
        &backend,
    )
    .expect_err("dry-run must refuse emitting a milestone checkpoint");
    assert!(
        err_dry.to_string().contains("checkpoint"),
        "expected checkpoint refusal error, got: {err_dry}"
    );
    assert!(
        !dry_ckpt.exists(),
        "dry-run must never write a milestone checkpoint file"
    );

    // Dev-isolated (non-publishable) + --checkpoint-out must also fail closed.
    let dev_ckpt = dir.path().join("dev-slot-checkpoint.jsonl");
    let err_dev = run_baseline_0_with_backend(
        &Baseline0Request {
            dry_run: false,
            allow_dev_slot: true,
            lock_path: Some(dir.path().join("b0-dev-ckpt.lock")),
            checkpoint_out: Some(dev_ckpt.clone()),
            ..Baseline0Request::default()
        },
        &backend,
    )
    .expect_err("dev-isolated must refuse emitting a milestone checkpoint");
    assert!(
        err_dev.to_string().contains("checkpoint"),
        "expected checkpoint refusal error, got: {err_dev}"
    );
    assert!(
        !dev_ckpt.exists(),
        "dev-isolated must never write a milestone checkpoint file"
    );

    // Direct checkpoint writer must also fail closed when publishable == false.
    let dry_report = run_baseline_0_with_backend(
        &Baseline0Request {
            dry_run: true,
            lock_path: Some(dir.path().join("b0-host-sample.lock")),
            ..Baseline0Request::default()
        },
        &backend,
    )
    .expect("dry-run without checkpoint_out succeeds");
    let non_pub_ckpt = dir.path().join("non-publishable.jsonl");
    let err_non_pub = emit_edivisive_checkpoint(
        &non_pub_ckpt,
        &dry_report.commit,
        &dry_report.host,
        &default_workspace_root(),
        std::collections::BTreeMap::new(),
        false,
    )
    .expect_err("emit_edivisive_checkpoint must reject publishable=false");
    assert!(err_non_pub.to_string().contains("non-publishable"));
    assert!(!non_pub_ckpt.exists());
}

fn build_coordinate_variant_views(
    base_view: &goodfetch_bench::views::CellThreePlusOneViews,
) -> Vec<goodfetch_bench::views::CellThreePlusOneViews> {
    let variant =
        |throughput: f64, mutate: fn(&mut goodfetch_bench::views::CellThreePlusOneViews)| {
            let mut view = base_view.clone();
            mutate(&mut view);
            view.view1_raw.throughput_verified_per_sec = throughput;
            view
        };
    vec![
        base_view.clone(),
        variant(101.0, |v| {
            "baseline-0-alt-campaign".clone_into(&mut v.campaign);
        }),
        variant(102.0, |v| {
            "host-hash-distinct-2".clone_into(&mut v.host_hard_hash);
        }),
        variant(103.0, |v| {
            v.compile_axis = if v.compile_axis == CompileAxis::Base {
                CompileAxis::Peak
            } else {
                CompileAxis::Base
            };
        }),
        variant(104.0, |v| {
            v.guarantee_axis = if v.guarantee_axis == GuaranteeAxis::Matched {
                GuaranteeAxis::Default
            } else {
                GuaranteeAxis::Matched
            };
        }),
        variant(105.0, |v| v.concurrency += 4),
        variant(106.0, |v| {
            v.network_profile = if v.network_profile == NetworkLatencyProfile::Rtt0 {
                NetworkLatencyProfile::Rtt100
            } else {
                NetworkLatencyProfile::Rtt0
            };
        }),
        variant(107.0, |v| "alt-product".clone_into(&mut v.product)),
        variant(108.0, |v| "alt-family".clone_into(&mut v.family)),
        variant(109.0, |v| "alt-arm".clone_into(&mut v.arm)),
    ]
}

#[test]
fn checkpoint_metric_extraction_scopes_all_coordinates_and_rejects_duplicates() {
    let backend = MockHostBackend::quiet_linux(true);
    let dir = tempfile::tempdir().expect("tempdir");
    let archive_dir = dir.path().join("archive");
    let _report = run_baseline_0_with_backend(
        &Baseline0Request {
            dry_run: true,
            lock_path: Some(dir.path().join("b0-views.lock")),
            archive_dir: Some(archive_dir.clone()),
            ..Baseline0Request::default()
        },
        &backend,
    )
    .expect("dry-run produces template trials");
    let trials = parse_ndjson(
        &std::fs::read_to_string(archive_dir.join("trials.ndjson")).expect("read trials.ndjson"),
    )
    .expect("parse trials");
    let base_view = build_views(&trials, &ComputeRateCard::default_public())
        .expect("build views")
        .into_iter()
        .next()
        .expect("at least one view");

    let distinct_views = build_coordinate_variant_views(&base_view);
    let extracted =
        extract_checkpoint_metrics(&distinct_views).expect("all 10 distinct coordinate cells");
    assert_eq!(
        extracted.len(),
        distinct_views.len(),
        "every coordinate difference must produce a distinct checkpoint key without overwrite"
    );
    for key in extracted.keys() {
        assert!(key.starts_with("baseline0."), "unexpected key: {key}");
        assert!(key.ends_with(".verified_per_sec"), "unexpected key: {key}");
    }
    let expected_fragments = [
        "baseline-0-alt-campaign".to_owned(),
        "host-hash-distinct-2".to_owned(),
        ".peak.".to_owned(),
        ".default.".to_owned(),
        format!(".c{}.", base_view.concurrency + 4),
        ".rtt-100.".to_owned(),
    ];
    for fragment in &expected_fragments {
        assert!(
            extracted.keys().any(|k| k.contains(fragment)),
            "expected coordinate fragment `{fragment}` in checkpoint keys"
        );
    }

    // Duplicate checkpoint key must fail closed as an invariant error rather than overwriting.
    let mut dup_view = base_view.clone();
    dup_view.view1_raw.throughput_verified_per_sec = 999.0;
    let err_dup = extract_checkpoint_metrics(&[base_view.clone(), dup_view])
        .expect_err("duplicate checkpoint key must return an error");
    assert!(err_dup.to_string().contains("duplicate checkpoint metric"));

    // Empty host_hard_hash must fail closed.
    let mut empty_host = base_view;
    empty_host.host_hard_hash.clear();
    let err_empty_host = extract_checkpoint_metrics(&[empty_host])
        .expect_err("empty host_hard_hash must fail closed");
    assert!(err_empty_host.to_string().contains("host_hard_hash"));
}

mod strict_plan_verification {
    use super::*;
    use goodfetch_bench::baseline::{
        Baseline0PlanError, plan_baseline_0_campaign, verify_baseline_0_campaign_plan,
    };
    use goodfetch_bench::calibrate::{
        CalibrationPlanError, IntraBinaryAaResult, MIN_CONFIRMATORY_CALIBRATION_BLOCKS,
        evaluate_intra_binary_aa, run_calibration_self_checks, verify_strict_calibration_plan,
    };
    use goodfetch_bench::calibration::{
        CalibrationConfig, RopeMarginClass, derive_calibration_params, save_calibration_to_path,
    };

    fn quiet_aa_result() -> IntraBinaryAaResult {
        let clean_pairs = vec![
            0.004, -0.003, 0.002, -0.004, 0.001, -0.002, 0.003, -0.001, 0.002, -0.003, 0.001,
            -0.002, 0.004, -0.001, 0.000,
        ];
        evaluate_intra_binary_aa(&clean_pairs, 0.05, 0.05, 4791, 0)
    }

    fn low_noise_derived() -> goodfetch_bench::calibration::DerivedCalibrationParams {
        derive_calibration_params(
            0.005,
            Some(0.002),
            0.001,
            0.05,
            100,
            RopeMarginClass::ThroughputMemoryCost,
        )
    }

    fn calibrated_cfg(blocks: u32) -> CalibrationConfig {
        crate::common::calibrated_config(blocks)
    }

    #[test]
    fn strict_calibration_plan_accepts_zero_of_299_and_twelve_block_floor() {
        let aa = quiet_aa_result();
        let derived = low_noise_derived();
        let cfg = calibrated_cfg(12);

        let floor = verify_strict_calibration_plan(&aa, &derived, &cfg, 100)
            .expect("valid 0/299 + B=12 plan must pass");
        assert_eq!(aa.replicates_tested, 299);
        assert_eq!(aa.false_positives, 0);
        assert!(aa.zero_false_positives_target_met);
        assert_eq!(floor, MIN_CONFIRMATORY_CALIBRATION_BLOCKS);
    }

    #[test]
    fn strict_calibration_plan_rejects_fewer_than_299_replicates() {
        let mut short_aa = quiet_aa_result();
        short_aa.replicates_tested = 298;
        let derived = low_noise_derived();
        let cfg = calibrated_cfg(12);

        assert!(matches!(
            verify_strict_calibration_plan(&short_aa, &derived, &cfg, 100),
            Err(CalibrationPlanError::InsufficientReplicates {
                tested: 298,
                required: 299
            })
        ));
    }

    #[test]
    fn strict_calibration_plan_rejects_nonzero_false_positives() {
        let mut fp_aa = quiet_aa_result();
        fp_aa.false_positives = 1;
        fp_aa.zero_false_positives_target_met = false;
        let derived = low_noise_derived();
        let cfg = calibrated_cfg(12);

        assert!(matches!(
            verify_strict_calibration_plan(&fp_aa, &derived, &cfg, 100),
            Err(CalibrationPlanError::NonZeroFalsePositives {
                false_positives: 1,
                tested: 299
            })
        ));
    }

    #[test]
    fn strict_calibration_plan_rejects_blocks_below_twelve_even_for_single_claim() {
        let aa = quiet_aa_result();
        let derived_m1 = derive_calibration_params(
            0.005,
            Some(0.002),
            0.001,
            0.05,
            1,
            RopeMarginClass::ThroughputMemoryCost,
        );
        let cfg_11 = calibrated_cfg(11);

        assert!(matches!(
            verify_strict_calibration_plan(&aa, &derived_m1, &cfg_11, 1),
            Err(CalibrationPlanError::InsufficientPairedBlocks {
                planned: 11,
                required: 12,
                ..
            })
        ));
    }

    #[test]
    fn strict_calibration_plan_raises_block_floor_for_planned_claims() {
        let aa = quiet_aa_result();
        let derived = low_noise_derived();
        let cfg_12 = calibrated_cfg(12);
        let cfg_14 = calibrated_cfg(14);

        assert!(matches!(
            verify_strict_calibration_plan(&aa, &derived, &cfg_12, 256),
            Err(CalibrationPlanError::InsufficientPairedBlocks {
                planned: 12,
                required: 14,
                claims_floor: 14,
                ..
            })
        ));
        assert_eq!(
            verify_strict_calibration_plan(&aa, &derived, &cfg_14, 256)
                .expect("B=14 meets m=256 floor"),
            14
        );
    }

    #[test]
    fn strict_calibration_plan_raises_block_floor_for_variance_requirement() {
        let aa = quiet_aa_result();
        let derived_high_var = derive_calibration_params(
            0.06,
            Some(0.025),
            0.015,
            0.05,
            100,
            RopeMarginClass::ThroughputMemoryCost,
        );
        assert!(derived_high_var.blocks > 14);

        let cfg_14 = calibrated_cfg(14);
        assert!(matches!(
            verify_strict_calibration_plan(&aa, &derived_high_var, &cfg_14, 100),
            Err(CalibrationPlanError::InsufficientPairedBlocks {
                planned: 14,
                required,
                variance_blocks,
                ..
            }) if required == derived_high_var.blocks && variance_blocks == derived_high_var.blocks
        ));

        let cfg_ok = calibrated_cfg(derived_high_var.blocks);
        assert_eq!(
            verify_strict_calibration_plan(&aa, &derived_high_var, &cfg_ok, 100)
                .expect("B meeting variance requirement passes"),
            derived_high_var.blocks
        );
    }

    #[test]
    fn calibration_self_check_flags_short_aa_replicates_and_sub_floor_blocks() {
        let mut short_aa = quiet_aa_result();
        short_aa.replicates_tested = 298;
        let derived = low_noise_derived();
        let cfg_11 = calibrated_cfg(11);

        let backend = MockHostBackend::quiet_linux(true);
        let dir = tempfile::tempdir().expect("tempdir");
        let dry_report = run_calibrate_aa_with_backend(
            &CalibrateAaRequest {
                dry_run: true,
                lock_path: Some(dir.path().join("cal.lock")),
                ..CalibrateAaRequest::default()
            },
            &backend,
        )
        .expect("dry calibrate-aa");

        let self_check = run_calibration_self_checks(
            &dry_report.precheck,
            &short_aa,
            &dry_report.variance,
            &derived,
            &cfg_11,
            ExecutionClass::StrictExclusive,
        );
        assert!(!self_check.passed);
        assert!(!self_check.false_positive_rate_ok);
        assert!(!self_check.derived_blocks_ge_floor);
    }

    #[test]
    fn baseline_plan_verifier_enforces_calibration_zero_of_299_and_block_floors() {
        let aa = quiet_aa_result();
        let derived_high_var = derive_calibration_params(
            0.06,
            Some(0.025),
            0.015,
            0.05,
            100,
            RopeMarginClass::ThroughputMemoryCost,
        );
        let cfg = calibrated_cfg(derived_high_var.blocks);
        let req = Baseline0Request::default();
        let plan_ok = plan_baseline_0_campaign(&cfg, &req);

        assert_eq!(
            verify_baseline_0_campaign_plan(
                &plan_ok,
                &cfg,
                Some(&aa),
                100,
                derived_high_var.blocks
            )
            .expect("calibrated plan meeting variance blocks passes"),
            derived_high_var.blocks
        );

        let uncal_cfg = load_builtin_calibration();
        let uncal_plan = plan_baseline_0_campaign(&uncal_cfg, &req);
        assert!(matches!(
            verify_baseline_0_campaign_plan(&uncal_plan, &uncal_cfg, Some(&aa), 100, 12),
            Err(Baseline0PlanError::UncalibratedOrInvalidConfig { .. })
        ));

        let cfg_11 = calibrated_cfg(11);
        let plan_short = plan_baseline_0_campaign(&cfg_11, &req);
        assert!(matches!(
            verify_baseline_0_campaign_plan(&plan_short, &cfg_11, Some(&aa), 100, 12),
            Err(Baseline0PlanError::InsufficientPlanBlocks {
                planned: 11,
                required: 12,
                ..
            })
        ));

        let mut fp_aa = aa;
        fp_aa.false_positives = 1;
        fp_aa.zero_false_positives_target_met = false;
        assert!(matches!(
            verify_baseline_0_campaign_plan(&plan_ok, &cfg, Some(&fp_aa), 100, 12),
            Err(Baseline0PlanError::CalibrationPlan(
                CalibrationPlanError::NonZeroFalsePositives { .. }
            ))
        ));
    }

    #[test]
    fn baseline_0_strict_run_rejects_missing_persisted_zero_of_299_or_insufficient_variance_blocks()
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend = MockHostBackend::quiet_linux(true);

        // Missing persisted 0/299 A/A evidence fails closed when Baseline0Request::aa_evidence is None.
        let mut missing_aa_cfg = calibrated_cfg(12);
        missing_aa_cfg.aa_replicates_tested = None;
        missing_aa_cfg.aa_false_positives = None;
        missing_aa_cfg.aa_zero_false_positives_met = None;
        let missing_aa_path = dir.path().join("missing-aa.toml");
        save_calibration_to_path(&missing_aa_path, &missing_aa_cfg).expect("save missing-aa");

        let err = run_baseline_0_with_backend(
            &Baseline0Request {
                calibration_config: Some(missing_aa_path),
                dry_run: false,
                allow_dev_slot: false,
                lock_path: Some(dir.path().join("b0-1.lock")),
                ..Baseline0Request::default()
            },
            &backend,
        )
        .expect_err("live strict baseline-0 without 0/299 evidence must fail closed");
        assert!(
            err.to_string().contains("299"),
            "expected 0/299 replicate requirement error, got: {err}"
        );

        // Variance block requirement greater than calibrated blocks also fails closed.
        let mut short_var_cfg = calibrated_cfg(12);
        short_var_cfg.variance_blocks = Some(18);
        let short_var_path = dir.path().join("short-var.toml");
        save_calibration_to_path(&short_var_path, &short_var_cfg).expect("save short-var");

        let var_err = run_baseline_0_with_backend(
            &Baseline0Request {
                calibration_config: Some(short_var_path),
                dry_run: false,
                allow_dev_slot: false,
                lock_path: Some(dir.path().join("b0-2.lock")),
                ..Baseline0Request::default()
            },
            &backend,
        )
        .expect_err("live strict baseline-0 below variance_blocks must fail closed");
        assert!(
            var_err.to_string().contains("18"),
            "expected variance_blocks=18 floor error, got: {var_err}"
        );
    }
}

#[test]
fn r2_checkpoint_metric_extraction_separates_multi_allocator_spider_and_lifecycles() {
    let backend = MockHostBackend::quiet_linux(true);
    let dir = tempfile::tempdir().expect("tempdir");
    let archive_dir = dir.path().join("archive");
    let _report = run_baseline_0_with_backend(
        &Baseline0Request {
            dry_run: true,
            lock_path: Some(dir.path().join("b0-r2.lock")),
            archive_dir: Some(archive_dir.clone()),
            ..Baseline0Request::default()
        },
        &backend,
    )
    .expect("dry-run produces template trials");
    let trials = parse_ndjson(
        &std::fs::read_to_string(archive_dir.join("trials.ndjson")).expect("read trials.ndjson"),
    )
    .expect("parse trials");
    let template = build_views(&trials, &ComputeRateCard::default_public())
        .expect("build views")
        .into_iter()
        .next()
        .expect("at least one view");

    let make_spider_view = |allocator: &str, throughput: f64| {
        let mut v = template.clone();
        "foxhound".clone_into(&mut v.product);
        "raw".clone_into(&mut v.family);
        "spider".clone_into(&mut v.arm);
        v.compile_axis = CompileAxis::Peak;
        v.guarantee_axis = GuaranteeAxis::Default;
        v.allocator = Some(allocator.to_owned());
        v.view1_raw.throughput_verified_per_sec = throughput;
        v
    };
    let mut cold_collie = template.clone();
    "collie".clone_into(&mut cold_collie.product);
    "browser".clone_into(&mut cold_collie.family);
    "collie".clone_into(&mut cold_collie.arm);
    cold_collie.lifecycle = goodfetch_bench::competitor::LifecycleKind::Cold;
    cold_collie.view1_raw.throughput_verified_per_sec = 12.5;
    let mut warm_collie = cold_collie.clone();
    warm_collie.lifecycle = goodfetch_bench::competitor::LifecycleKind::Warm;
    warm_collie.view1_raw.throughput_verified_per_sec = 42.5;

    let mut alt_profile = warm_collie.clone();
    alt_profile.settings_profile = Some("custom-profile".to_owned());
    alt_profile.view1_raw.throughput_verified_per_sec = 77.0;

    let mut alt_size = warm_collie.clone();
    alt_size.workload_size = Some(100);
    alt_size.view1_raw.throughput_verified_per_sec = 88.0;

    let views = vec![
        make_spider_view("system", 210.0),
        make_spider_view("jemalloc", 240.0),
        make_spider_view("mimalloc", 260.0),
        cold_collie,
        warm_collie,
        alt_profile,
        alt_size,
    ];
    let metrics = extract_checkpoint_metrics(&views)
        .expect("multi-allocator Spider and Cold/Warm lifecycle views must not collide");
    assert_eq!(metrics.len(), views.len());
    for expected_fragment in [
        ".system.",
        ".jemalloc.",
        ".mimalloc.",
        ".cold.",
        ".warm.",
        ".custom-profile.",
        ".n100.",
    ] {
        assert!(
            metrics.keys().any(|k| k.contains(expected_fragment)),
            "expected checkpoint metric key fragment `{expected_fragment}` in {:?}",
            metrics.keys().collect::<Vec<_>>()
        );
    }

    // Identical duplicate views (including same allocator and lifecycle) must still fail closed.
    let dup_err = extract_checkpoint_metrics(&[
        make_spider_view("jemalloc", 240.0),
        make_spider_view("jemalloc", 241.0),
    ])
    .expect_err("identical duplicate Spider allocator view must still fail closed");
    assert!(dup_err.to_string().contains("duplicate checkpoint metric"));
}

#[test]
fn calibrate_aa_uses_in_worker_wall_ns_ignoring_noisy_outer_wall_seconds() {
    let backend = MockHostBackend::quiet_linux(true)
        .with_worker_out(MockWorkerOutBehavior::QuietWorkerWithNoisyOuter);
    let dir = tempfile::tempdir().expect("tempdir");
    let req = CalibrateAaRequest {
        blocks: 12,
        alpha: 0.05,
        seed: 4178,
        probe_brick: DEFAULT_AA_PROBE_BRICK.to_owned(),
        compare_binaries: Vec::new(),
        dry_run: false,
        allow_dev_slot: true,
        lock_path: Some(dir.path().join("quiet-worker.lock")),
        ..CalibrateAaRequest::default()
    };

    let report = run_calibrate_aa_with_backend(&req, &backend)
        .expect("calibrate-aa succeeds using quiet in-worker wall_ns");

    assert!(
        report.self_check.passed,
        "self-check must pass from quiet in-worker wall_ns despite noisy outer wall_seconds: {:?}",
        report.self_check.failures
    );
    assert_eq!(report.intra_binary_aa.false_positives, 0);
    assert!(
        report.variance.sigma_exec < 0.01,
        "expected tiny sigma_exec from in-worker wall_ns, got {}",
        report.variance.sigma_exec
    );
    let recorded = backend
        .recorded_args
        .lock()
        .expect("invariant: mock lock not poisoned");
    assert!(
        recorded.iter().all(|args| {
            args.windows(2)
                .any(|pair| pair == ["--scale", &DEFAULT_AA_PROBE_SCALE.to_string()])
        }),
        "default probe brick must pass --scale {DEFAULT_AA_PROBE_SCALE}, got {recorded:?}"
    );
}

#[test]
fn calibrate_aa_preserves_default_scale_for_non_default_probe_brick() {
    let backend = MockHostBackend::quiet_linux(true);
    let dir = tempfile::tempdir().expect("tempdir");
    let req = CalibrateAaRequest {
        blocks: 12,
        alpha: 0.05,
        seed: 4178,
        probe_brick: "synthetic/cpu-bound".to_owned(),
        compare_binaries: Vec::new(),
        dry_run: false,
        allow_dev_slot: true,
        lock_path: Some(dir.path().join("custom-brick.lock")),
        ..CalibrateAaRequest::default()
    };

    let _report = run_calibrate_aa_with_backend(&req, &backend)
        .expect("calibrate-aa succeeds with non-default probe brick");

    let recorded = backend
        .recorded_args
        .lock()
        .expect("invariant: mock lock not poisoned");
    assert!(!recorded.is_empty());
    assert!(
        recorded
            .iter()
            .all(|args| !args.iter().any(|arg| arg == "--scale")),
        "non-default probe brick must keep its own default scale, got {recorded:?}"
    );
}

#[rstest::rstest]
#[case::missing_file(MockWorkerOutBehavior::OmitFile)]
#[case::missing_wall_ns(MockWorkerOutBehavior::RawPayload(
    serde_json::to_string(&mock_worker_output()).expect("serialize legacy WorkerOutput")
))]
#[case::corrupt_json(MockWorkerOutBehavior::RawPayload("{not valid json".to_owned()))]
#[case::zero_wall_ns(MockWorkerOutBehavior::RawPayload(
    serde_json::to_string(&WorkerFileOutput {
        output: mock_worker_output(),
        wall_ns: 0,
    })
    .expect("serialize zero wall_ns WorkerFileOutput")
))]
fn calibrate_aa_fails_closed_on_missing_or_invalid_worker_out(
    #[case] behavior: MockWorkerOutBehavior,
) {
    let backend = MockHostBackend::quiet_linux(true).with_worker_out(behavior);
    let dir = tempfile::tempdir().expect("tempdir");
    let req = CalibrateAaRequest {
        blocks: 12,
        alpha: 0.05,
        seed: 4178,
        probe_brick: DEFAULT_AA_PROBE_BRICK.to_owned(),
        compare_binaries: Vec::new(),
        dry_run: false,
        allow_dev_slot: true,
        lock_path: Some(dir.path().join("fail-closed.lock")),
        ..CalibrateAaRequest::default()
    };

    let err = run_calibrate_aa_with_backend(&req, &backend)
        .expect_err("missing or invalid worker_out must fail closed");
    assert!(
        matches!(err, MicroError::WorkerFailed { .. }),
        "expected MicroError::WorkerFailed, got {err:?}"
    );
}

#[test]
fn calibrate_aa_clears_stale_worker_out_between_probes() {
    let backend =
        MockHostBackend::quiet_linux(true).with_worker_out(MockWorkerOutBehavior::ValidThenOmit);
    let dir = tempfile::tempdir().expect("tempdir");
    let req = CalibrateAaRequest {
        blocks: 12,
        alpha: 0.05,
        seed: 4178,
        probe_brick: DEFAULT_AA_PROBE_BRICK.to_owned(),
        compare_binaries: Vec::new(),
        dry_run: false,
        allow_dev_slot: true,
        lock_path: Some(dir.path().join("stale-out.lock")),
        ..CalibrateAaRequest::default()
    };

    let err = run_calibrate_aa_with_backend(&req, &backend)
        .expect_err("second probe omitting worker_out must not reuse stale file from first probe");
    assert!(
        matches!(err, MicroError::WorkerFailed { .. }),
        "expected MicroError::WorkerFailed on stale-clear failure, got {err:?}"
    );
    let recorded = backend
        .recorded_args
        .lock()
        .expect("invariant: mock lock not poisoned");
    assert_eq!(
        recorded.len(),
        2,
        "first probe must succeed and second probe must fail closed before launching more probes"
    );
}
